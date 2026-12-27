mod common;

use apg::graph::{Graph, Location, Node, NodeKind};
use apg::layers::{NodeProperties, properties_from_json, properties_json};
use apg::load;
use apg::schema::SCAN_HEAD;
use apg::splice::*;
use apg::testutil::{fixture_db_config, schema_db_at};
use lbug::{Connection, Database};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// A scratch directory unique to `name` (tests run in parallel threads of
/// one process, so the test name disambiguates).
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("apg-splice-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A scratch git repo whose `apg/.trans/db.lbug` holds the seed fixture DB,
/// plus the candidate binary's live session answering the session-routed seed
/// reads (`recorded_content_key`, `validate_compatible`,
/// `seed_authored_identity`).
struct SeedFixture {
    root: PathBuf,
    apg_root: PathBuf,
    session: Option<SeedSession>,
}

/// The candidate `apg session serve --worktree <root>` child: killed and its
/// stale socket swept when the fixture drops.
struct SeedSession {
    child: std::process::Child,
    main_root: PathBuf,
    project_id: String,
}

impl Drop for SeedSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        apg::session::socket::sweep_stale(&self.main_root, &self.project_id);
    }
}

impl SeedFixture {
    /// A fresh scratch git repo with an empty `<root>/apg/.trans/`; build the
    /// fixture DB at [`db_path`](Self::db_path) before calling
    /// [`start`](Self::start).
    fn new(name: &str) -> SeedFixture {
        let root = scratch(name);
        git2::Repository::init(&root).expect("init scratch seed git repo");
        let apg_root = root.join(apg::specs::LAYOUT);
        std::fs::create_dir_all(apg_root.join(apg::specs::TRANS)).unwrap();
        SeedFixture {
            root,
            apg_root,
            session: None,
        }
    }

    /// The fixture's previous database: `<root>/apg/.trans/db.lbug`.
    fn db_path(&self) -> PathBuf {
        self.apg_root.join(apg::specs::TRANS).join("db.lbug")
    }

    /// Spawns the candidate binary's hidden `apg session serve --worktree
    /// <root>` on the fixture DB and waits until its `/tmp` socket accepts a
    /// connection.
    fn start(&mut self) {
        assert!(
            self.session.is_none(),
            "seed fixture session already started"
        );
        let root = self.root.to_string_lossy().into_owned();
        let mut cmd = common::ApgCommand::new(&["session", "serve", "--worktree", &root]).command();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("spawn session serve for {}: {e}", self.root.display()));
        let identity = apg::git::repo_identity(&self.apg_root)
            .unwrap_or_else(|e| panic!("repo identity for {}: {e:#}", self.root.display()));
        let project_id = apg::session::project_id(&identity)
            .unwrap_or_else(|e| panic!("project id for {}: {e:#}", self.root.display()));
        let main_root = identity.main_root;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if apg::session::socket::discover(&main_root, &project_id).is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the session socket of {}",
                self.root.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.session = Some(SeedSession {
            child,
            main_root,
            project_id,
        });
    }
}

/// A minimal graph exercising several node tables and every code rel table,
/// so a seeded copy has non-trivial rows to preserve.
fn fixture_graph() -> Graph {
    let mut g = Graph::default();
    let node = |kind: NodeKind, loc: Option<Location>, cat: Option<&str>| Node {
        kind,
        location: loc,
        category: cat.map(str::to_string),
        code_type: "src".to_string(),
        ..Node::default()
    };
    g.nodes
        .insert("mod".to_string(), node(NodeKind::Module, None, None));
    g.nodes.insert(
        "/x/a.go".to_string(),
        node(
            NodeKind::File,
            Some(Location {
                path: "/x/a.go".into(),
                start: 0,
                end: 0,
                start_line: 1,
                end_line: 80,
            }),
            None,
        ),
    );
    g.nodes.insert(
        "mod.A".to_string(),
        node(
            NodeKind::Struct,
            Some(Location {
                path: "/x/a.go".into(),
                start: 0,
                end: 50,
                start_line: 1,
                end_line: 50,
            }),
            None,
        ),
    );
    g.nodes.insert(
        "mod.A.f".to_string(),
        node(
            NodeKind::Function,
            Some(Location {
                path: "/x/a.go".into(),
                start: 1,
                end: 49,
                start_line: 2,
                end_line: 49,
            }),
            None,
        ),
    );
    g.nodes.insert(
        "ext.Foo".to_string(),
        node(NodeKind::UnresolvedTarget, None, Some("external")),
    );
    g.contains
        .insert(("mod".to_string(), "/x/a.go".to_string()));
    g.contains
        .insert(("/x/a.go".to_string(), "mod.A".to_string()));
    g.contains
        .insert(("/x/a.go".to_string(), "mod.A.f".to_string()));
    g.contains
        .insert(("mod.A".to_string(), "mod.A.f".to_string()));
    g.calls
        .insert(("mod.A.f".to_string(), "mod.A.f".to_string()));
    g.uses.insert(("mod.A.f".to_string(), "mod.A".to_string()));
    g.unresolved_calls
        .insert(("mod.A.f".to_string(), "ext.Foo".to_string(), String::new()));
    g.unresolved_uses
        .insert(("mod.A.f".to_string(), "ext.Foo".to_string()));
    g
}

/// Builds a real on-disk DB at `path`: the schema half is the process
/// [`schema_db_at`] template copy (not a per-call `create_schema`), and the
/// data half is the same `build_load_files + copy_from` full load the scan
/// path uses, so the seed under test sees a genuine previous database.
fn build_db(path: &Path, graph: &Graph) {
    let ldir = path.parent().unwrap().join("load");
    std::fs::create_dir_all(&ldir).unwrap();
    load::build_load_files(graph, &ldir).unwrap();
    let db = schema_db_at(path);
    let conn = Connection::new(&db).unwrap();
    load::copy_from(&conn, &ldir).unwrap();
    drop(conn);
    drop(db);
}

/// Per-table row counts of an open DB — the data half of the "preserved"
/// proof (the schema half is [`extract_schema`]).
fn row_counts(db: &Database) -> BTreeMap<String, i64> {
    let conn = Connection::new(db).unwrap();
    let (names, rows) = query_rows(&conn, "CALL show_tables() RETURN name, type").unwrap();
    let name_i = column_index(&names, "name").unwrap();
    let type_i = column_index(&names, "type").unwrap();
    let mut out = BTreeMap::new();
    for row in rows {
        let table = cell(&row, name_i);
        let kind = cell(&row, type_i);
        let q = if kind == "REL" {
            format!("MATCH ()-[r:{table}]->() RETURN count(*)")
        } else {
            format!("MATCH (n:{table}) RETURN count(*)")
        };
        let (_, counts) = query_rows(&conn, &q).unwrap();
        let n = counts
            .first()
            .and_then(|r| r.first())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(-1);
        out.insert(table, n);
    }
    out
}

/// The `.seed-…tmp` siblings of `target`, used to prove no temp is leaked on
/// a fallback.
fn seed_temps(target: &Path) -> Vec<PathBuf> {
    let dir = target.parent().unwrap();
    let prefix = format!(".{}.seed-", target.file_name().unwrap().to_string_lossy());
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .collect()
}

/// Every table's row count in a DB file opened read-only — the equivalence
/// oracle's per-label NODE counts AND per-rel-type COUNTS in one map
/// (`row_counts` walks every table `show_tables()` reports, nodes and RELs
/// alike).
fn table_counts(path: &Path) -> BTreeMap<String, i64> {
    let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
    let counts = row_counts(&db);
    drop(db);
    counts
}

/// The `UnresolvedTarget` rows as `(fqn, category)` — the oracle's unresolved
/// set by FQN WITH its category (folded per-category counts come from this).
fn unresolved_rows(path: &Path) -> BTreeSet<(String, String)> {
    let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
    let conn = Connection::new(&db).unwrap();
    let (names, rows) = query_rows(
        &conn,
        "MATCH (n:UnresolvedTarget) RETURN n.fqn AS fqn, n.category AS category",
    )
    .unwrap();
    let f = column_index(&names, "fqn").unwrap();
    let c = column_index(&names, "category").unwrap();
    let out = rows.iter().map(|r| (cell(r, f), cell(r, c))).collect();
    drop(conn);
    drop(db);
    out
}

/// The per-category counts of an unresolved `(fqn, category)` set.
fn category_counts(rows: &BTreeSet<(String, String)>) -> BTreeMap<String, usize> {
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    for (_, category) in rows {
        *out.entry(category.clone()).or_default() += 1;
    }
    out
}

/// The single `Scan` row of a DB file opened read-only, as
/// `(git_sha, git_clean, content_key, scanned_at)`.
fn scan_row_of(path: &Path) -> (String, String, String, String) {
    let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
    let conn = Connection::new(&db).unwrap();
    let (_, rows) = query_rows(
        &conn,
        "MATCH (s:Scan) RETURN s.git_sha AS sha, s.git_clean AS clean, \
         s.content_key AS key, s.scanned_at AS at",
    )
    .unwrap();
    assert_eq!(rows.len(), 1, "exactly one Scan row");
    let out = (
        cell(&rows[0], 0),
        cell(&rows[0], 1),
        cell(&rows[0], 2),
        cell(&rows[0], 3),
    );
    drop(conn);
    drop(db);
    out
}

/// A code node with a location under `path`.
fn located(kind: NodeKind, path: &str, sl: u32, el: u32) -> Node {
    Node {
        kind,
        location: Some(Location {
            path: PathBuf::from(path),
            start: 0,
            end: 1,
            start_line: sl,
            end_line: el,
        }),
        code_type: "src".to_string(),
        ..Node::default()
    }
}

/// A `Scan` node with `(sha, clean, key, at)`.
fn scan_node(sha: &str, key: &str, at: &str) -> Node {
    Node {
        kind: NodeKind::Scan,
        git_sha: Some(sha.to_string()),
        git_clean: Some(true),
        content_key: Some(key.to_string()),
        scanned_at: Some(at.to_string()),
        ..Node::default()
    }
}

/// Inserts one authored/transient node (`Requirement`) plus one authored edge
/// whose source is that node — enough to give a graph a non-trivial
/// authored/transient identity. Shared by both sides of the authored-identity
/// guard test (the seed DB's built graph and the assembled graph) so their
/// digests match.
fn with_authored_row(mut g: Graph) -> Graph {
    let mut req = Node {
        kind: NodeKind::Requirement,
        ..Node::default()
    };
    req.body = Some("the requirement body".into());
    req.feature = Some("the feature".into());
    g.nodes.insert("requirements.requirement.req".into(), req);
    g.nodes.insert(
        "domain.service.task".into(),
        Node {
            kind: NodeKind::Service,
            ..Node::default()
        },
    );
    g.driven_by.insert((
        "domain.service.task".into(),
        "requirements.requirement.req".into(),
    ));
    g
}

/// [`with_authored_row`] plus the `Scan` row the seed guard's content-key check
/// reads — a realistic seed side: one `Requirement` (`req`), its `Service`, and a
/// `DrivenBy` edge, built at content key `oldkey`.
fn seeded_authored_graph(base: Graph) -> Graph {
    let mut g = with_authored_row(base);
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
    );
    g
}

/// A spec-only delta over [`seeded_authored_graph`]: the SAME code, the SAME
/// `Scan` row, but an EXTRA `Requirement` (`req2`) and its `DrivenBy` edge the
/// seed DB does not carry. Its authored/transient identity can therefore never
/// equal a seed built from [`seeded_authored_graph`], while every code row is
/// unchanged.
fn with_authored_delta(base: Graph) -> Graph {
    let mut g = seeded_authored_graph(base);
    let req2 = Node {
        kind: NodeKind::Requirement,
        body: Some("a second requirement".into()),
        ..Node::default()
    };
    g.nodes.insert("requirements.requirement.req2".into(), req2);
    g.driven_by.insert((
        "domain.service.task".into(),
        "requirements.requirement.req2".into(),
    ));
    g
}

/// The previous tree: module `m` with `a.go` (struct `m.A`, fun `m.A.f`) and
/// `b.go` (fun `m.B.g` → `m.A.f`), plus module `m.C` with `c.go` (fun
/// `m.C.q`). `m.A.f` references `ext.Old`.
fn previous_graph(a: &str, b: &str, c: &str) -> Graph {
    let mut g = Graph::default();
    g.nodes.insert(
        "m".into(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.nodes.insert(
        "m.C".into(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.nodes.insert(a.into(), located(NodeKind::File, a, 1, 80));
    g.nodes.insert(b.into(), located(NodeKind::File, b, 1, 40));
    g.nodes.insert(c.into(), located(NodeKind::File, c, 1, 20));
    g.nodes
        .insert("m.A".into(), located(NodeKind::Struct, a, 1, 50));
    g.nodes
        .insert("m.A.f".into(), located(NodeKind::Function, a, 2, 20));
    g.nodes
        .insert("m.B.g".into(), located(NodeKind::Function, b, 2, 30));
    g.nodes
        .insert("m.C.q".into(), located(NodeKind::Function, c, 2, 10));
    g.nodes.insert(
        "ext.Old".into(),
        Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some("external".into()),
            ..Node::default()
        },
    );
    g.contains.insert(("m".into(), a.into()));
    g.contains.insert(("m".into(), b.into()));
    g.contains.insert(("m.C".into(), c.into()));
    g.contains.insert((a.into(), "m.A".into()));
    g.contains.insert((a.into(), "m.A.f".into()));
    g.contains.insert(("m.A".into(), "m.A.f".into()));
    g.contains.insert((b.into(), "m.B.g".into()));
    g.contains.insert((c.into(), "m.C.q".into()));
    g.calls.insert(("m.B.g".into(), "m.A.f".into()));
    g.uses.insert(("m.A.f".into(), "m.A".into()));
    g.unresolved_calls
        .insert(("m.A.f".into(), "ext.Old".into(), String::new()));
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
    );
    g
}

/// The new tree — the assembled graph: `a.go` re-emitted with a new
/// body (same FQNs) plus a new function `m.A.h`, now referencing `ext.New`
/// instead of `ext.Old`; `b.go` is a cached (unchanged) unit; `c.go` (and its
/// module `m.C`) is gone, so `m.C` is not in the graph. The new `Scan` row is
/// carried on the graph as the scanner emits it.
fn assembled_graph(a: &str, b: &str) -> Graph {
    let mut g = Graph::default();
    g.nodes.insert(
        "m".into(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.nodes.insert(a.into(), located(NodeKind::File, a, 1, 90));
    g.nodes.insert(b.into(), located(NodeKind::File, b, 1, 40));
    g.nodes
        .insert("m.A".into(), located(NodeKind::Struct, a, 1, 55));
    g.nodes
        .insert("m.A.f".into(), located(NodeKind::Function, a, 2, 22));
    g.nodes
        .insert("m.A.h".into(), located(NodeKind::Function, a, 24, 40));
    g.nodes
        .insert("m.B.g".into(), located(NodeKind::Function, b, 2, 30));
    g.nodes.insert(
        "ext.New".into(),
        Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some("stdlib".into()),
            ..Node::default()
        },
    );
    g.contains.insert(("m".into(), a.into()));
    g.contains.insert(("m".into(), b.into()));
    g.contains.insert((a.into(), "m.A".into()));
    g.contains.insert((a.into(), "m.A.f".into()));
    g.contains.insert((a.into(), "m.A.h".into()));
    g.contains.insert(("m.A".into(), "m.A.f".into()));
    g.contains.insert((b.into(), "m.B.g".into()));
    g.calls.insert(("m.B.g".into(), "m.A.f".into()));
    g.uses.insert(("m.A.f".into(), "m.A".into()));
    g.unresolved_calls
        .insert(("m.A.f".into(), "ext.New".into(), String::new()));
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
    );
    g
}

/// A wide fixture tree for the batched-DML regression:
/// one module `w`, `n` `/w/f{i}.go` file/struct/function triples, a chain of
/// `Calls` between the functions, a `Uses` per function, and one shared
/// external `UnresolvedTarget` per file. `drop` omits file index `drop` and
/// every edge that names its units — the removed-file half of the delta.
fn wide_tree(n: usize, drop: usize, sha: &str, key: &str) -> Graph {
    let mut g = Graph::default();
    g.nodes.insert(
        "w".into(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    for i in 0..n {
        if i == drop {
            continue;
        }
        let path = format!("/w/f{i}.go");
        let sty = format!("w.C{i}");
        let fun = format!("w.C{i}.m");
        g.nodes
            .insert(path.clone(), located(NodeKind::File, &path, 1, 20));
        g.nodes
            .insert(sty.clone(), located(NodeKind::Struct, &path, 1, 20));
        g.nodes
            .insert(fun.clone(), located(NodeKind::Function, &path, 2, 10));
        g.contains.insert(("w".to_string(), path.clone()));
        g.contains.insert((path.clone(), sty.clone()));
        g.contains.insert((path.clone(), fun.clone()));
        g.contains.insert((sty.clone(), fun.clone()));
        g.uses.insert((fun.clone(), sty.clone()));
        if i + 1 < n && i + 1 != drop {
            g.calls.insert((fun.clone(), format!("w.C{}.m", i + 1)));
        }
        let ext = format!("ext.T{i}");
        g.nodes.insert(
            ext.clone(),
            Node {
                kind: NodeKind::UnresolvedTarget,
                category: Some("external".into()),
                ..Node::default()
            },
        );
        g.unresolved_calls
            .insert((fun.clone(), ext.clone(), String::new()));
        g.unresolved_uses.insert((fun, ext));
    }
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node(sha, key, "2026-01-02T00:00:00Z"),
    );
    g
}

/// The wide-tree body-change delta: `graph` re-emits every surviving unit;
/// `targets` is the previous tree's every file path (so the dropped file's
/// units are in scope and disappear).
fn wide_delta<'a>(
    graph: &'a Graph,
    targets: &'a BTreeSet<String>,
    removed: &'a BTreeSet<String>,
) -> SpliceDelta<'a> {
    SpliceDelta {
        graph,
        targets,
        removed_fqns: removed,
        scan: ScanRow {
            git_sha: Some("newsha".into()),
            git_clean: Some(true),
            content_key: Some("newkey".into()),
            scanned_at: "2026-01-02T00:00:00Z".into(),
        },
    }
}

/// Seeds `prev`, panicking if the seed was not taken (the test fixture is
/// always schema-compatible).
fn seed_or_panic(prev: &Path) -> SeededDb {
    match seed(prev) {
        SeedDecision::Seed(s) => s,
        SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
    }
}

/// One wide-tree splice run's oracle data: the splice
/// report, the spliced DB's code snapshot / per-table counts / unresolved
/// set / Scan row, the full rebuild's counterparts, and whether the abandon
/// path left the previous DB byte-identical.
struct WideOutcome {
    report: SpliceReport,
    spliced_snapshot: BTreeSet<String>,
    expected_snapshot: BTreeSet<String>,
    spliced_counts: BTreeMap<String, i64>,
    expected_counts: BTreeMap<String, i64>,
    spliced_unres: BTreeSet<(String, String)>,
    expected_unres: BTreeSet<(String, String)>,
    spliced_scan: (String, String, String, String),
    expected_scan: (String, String, String, String),
    previous_bytes_preserved: bool,
}

/// Seeds, applies and publishes the wide-tree delta of size `n`, and gathers
/// the full-rebuild comparison. Runs the delta TWICE: once abandoned via
/// `SeededDb::discard` (proving the previous DB is byte-identical and the
/// temp removed) and once published for the oracle.
fn wide_splice(n: usize) -> WideOutcome {
    let mut fixture = SeedFixture::new(&format!("batch-{n}"));
    let dir = fixture.root.clone();
    let prev_path = fixture.db_path();
    // Previous: every file. Assembled: the same tree minus the LAST file
    // (the removed file), every surviving unit re-emitted (a body change).
    let previous = wide_tree(n, n, "oldsha", "oldkey");
    let assembled = wide_tree(n, n - 1, "newsha", "newkey");
    build_db(&prev_path, &previous);
    fixture.start();
    let before = std::fs::read(&prev_path).unwrap();
    let targets: BTreeSet<String> = (0..n).map(|i| format!("/w/f{i}.go")).collect();
    let removed: BTreeSet<String> = BTreeSet::new();

    // Run 1 — apply, then abandon via `discard`.
    let seeded = seed_or_panic(&prev_path);
    let first = seeded
        .apply(&wide_delta(&assembled, &targets, &removed))
        .unwrap();
    let temp = seeded.temp_path.clone();
    seeded.discard().unwrap();
    let previous_bytes_preserved = !temp.exists() && std::fs::read(&prev_path).unwrap() == before;

    // Run 2 — apply + publish, then compare the published DB to a full rebuild.
    let seeded = seed_or_panic(&prev_path);
    let report = seeded
        .apply(&wide_delta(&assembled, &targets, &removed))
        .unwrap();
    assert_eq!(
        report.dml_statements, first.dml_statements,
        "the statement count is deterministic across runs"
    );
    publish(seeded).unwrap();
    let expected_path = dir.join("expected.lbug");
    build_db(&expected_path, &assembled);

    let out = WideOutcome {
        report,
        spliced_snapshot: published_snapshot(&prev_path),
        expected_snapshot: published_snapshot(&expected_path),
        spliced_counts: table_counts(&prev_path),
        expected_counts: table_counts(&expected_path),
        spliced_unres: unresolved_rows(&prev_path),
        expected_unres: unresolved_rows(&expected_path),
        spliced_scan: scan_row_of(&prev_path),
        expected_scan: scan_row_of(&expected_path),
        previous_bytes_preserved,
    };
    drop(fixture);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// The full structural snapshot the equivalence oracle compares: every code
/// node (FQN + label + the UnresolvedTarget category), every code rel (table
/// + endpoints), and the single `Scan` row.
fn code_snapshot(db: &Database) -> BTreeSet<String> {
    let conn = Connection::new(db).unwrap();
    let mut out = BTreeSet::new();
    for label in ["Module", "Struct", "Function", "File", "UnresolvedTarget"] {
        let cat = if label == "UnresolvedTarget" {
            ", n.category AS category"
        } else {
            ""
        };
        let (_, rows) = query_rows(
            &conn,
            &format!("MATCH (n:{label}) RETURN n.fqn AS fqn{cat}"),
        )
        .unwrap();
        for row in rows {
            out.insert(format!("{label}:{}:{}", cell(&row, 0), cell(&row, 1)));
        }
    }
    // `rel_table_pairs` omits the scanned code pairs (see `CODE_REL_PAIRS`),
    // so the oracle must add them back — otherwise it would silently skip
    // every Function→Function `Calls` / Function→Struct `Uses` edge and
    // compare only the tables a full rebuild happens to share with it.
    let mut pairs: Vec<(&str, &str, &str)> = load::rel_table_pairs().to_vec();
    pairs.extend(CODE_REL_PAIRS);
    for (table, from, to) in pairs {
        if !matches!(
            table,
            "Contains" | "Calls" | "Uses" | "UnresolvedCall" | "UnresolvedUse"
        ) {
            continue;
        }
        let (_, rows) = query_rows(
            &conn,
            &format!("MATCH (x:{from})-[r:{table}]->(y:{to}) RETURN x.fqn AS x, y.fqn AS y"),
        )
        .unwrap();
        for row in rows {
            out.insert(format!("{table}:{}->{}", cell(&row, 0), cell(&row, 1)));
        }
    }
    let (_, rows) = query_rows(
        &conn,
        "MATCH (s:Scan) RETURN s.fqn AS fqn, s.git_sha AS sha, s.git_clean AS clean, \
         s.content_key AS key, s.scanned_at AS at",
    )
    .unwrap();
    for row in rows {
        out.insert(format!(
            "Scan:{}|{}|{}|{}|{}",
            cell(&row, 0),
            cell(&row, 1),
            cell(&row, 2),
            cell(&row, 3),
            cell(&row, 4)
        ));
    }
    out
}

/// The previous full graph for the two-language fixture: a changed language
/// (`godemo` -> `godemo/changed`, one file `changed`) and a skipped
/// language whose hierarchy has two pure-intermediate modules
/// (`Apg` -> `Apg.CsharpFrontend` -> `Apg.CsharpFrontend.Tests`) above the
/// leaf module that owns the file `skipped`. Neither `Apg` nor
/// `Apg.CsharpFrontend` has a File child, so a full scan emits them only as
/// `Module -> Module` scaffolding.
fn multi_lang_previous(changed: &str, skipped: &str) -> Graph {
    let module = |_: &str| Node {
        kind: NodeKind::Module,
        ..Node::default()
    };
    let language = |_: &str| Node {
        kind: NodeKind::Language,
        ..Node::default()
    };
    let mut g = Graph::default();
    // PHASE_09: the ingestor roots every module/symbol FQN under its
    // lang_switch id, so this "last full scan" graph is rooted — `go.` for
    // the changed language, `csharp.` for the skipped one — and carries each
    // stream's `Language` root plus its `Language -> Module` edge.
    g.nodes.insert("go".into(), language("go"));
    g.nodes.insert("csharp".into(), language("csharp"));
    // The changed language (it spawns and re-emits its full hierarchy).
    g.nodes.insert("go.godemo".into(), module("go.godemo"));
    g.nodes
        .insert("go.godemo/changed".into(), module("go.godemo/changed"));
    g.nodes
        .insert(changed.into(), located(NodeKind::File, changed, 1, 30));
    g.nodes.insert(
        "go.godemo.changed.S".into(),
        located(NodeKind::Struct, changed, 1, 30),
    );
    g.nodes.insert(
        "go.godemo.changed.S.f".into(),
        located(NodeKind::Function, changed, 2, 10),
    );
    g.contains.insert(("go".into(), "go.godemo".into()));
    g.contains.insert(("go".into(), "go.godemo/changed".into()));
    g.contains
        .insert(("go.godemo".into(), "go.godemo/changed".into()));
    g.contains
        .insert(("go.godemo/changed".into(), changed.into()));
    g.contains
        .insert((changed.into(), "go.godemo.changed.S".into()));
    g.contains
        .insert((changed.into(), "go.godemo.changed.S.f".into()));
    g.contains
        .insert(("go.godemo.changed.S".into(), "go.godemo.changed.S.f".into()));
    // The skipped language: global Module->Module scaffolding with two
    // pure-intermediate modules and a leaf module that owns the file.
    g.nodes.insert("csharp.Apg".into(), module("csharp.Apg"));
    g.nodes.insert(
        "csharp.Apg.CsharpFrontend".into(),
        module("csharp.Apg.CsharpFrontend"),
    );
    g.nodes.insert(
        "csharp.Apg.CsharpFrontend.Tests".into(),
        module("csharp.Apg.CsharpFrontend.Tests"),
    );
    g.nodes
        .insert(skipped.into(), located(NodeKind::File, skipped, 1, 20));
    g.nodes.insert(
        "csharp.Apg.CsharpFrontend.Tests.Program".into(),
        located(NodeKind::Struct, skipped, 1, 20),
    );
    g.nodes.insert(
        "csharp.Apg.CsharpFrontend.Tests.Program.Main".into(),
        located(NodeKind::Function, skipped, 2, 10),
    );
    g.contains.insert(("csharp".into(), "csharp.Apg".into()));
    g.contains
        .insert(("csharp".into(), "csharp.Apg.CsharpFrontend".into()));
    g.contains
        .insert(("csharp".into(), "csharp.Apg.CsharpFrontend.Tests".into()));
    g.contains
        .insert(("csharp.Apg".into(), "csharp.Apg.CsharpFrontend".into()));
    g.contains.insert((
        "csharp.Apg.CsharpFrontend".into(),
        "csharp.Apg.CsharpFrontend.Tests".into(),
    ));
    g.contains
        .insert(("csharp.Apg.CsharpFrontend.Tests".into(), skipped.into()));
    g.contains.insert((
        skipped.into(),
        "csharp.Apg.CsharpFrontend.Tests.Program".into(),
    ));
    g.contains.insert((
        skipped.into(),
        "csharp.Apg.CsharpFrontend.Tests.Program.Main".into(),
    ));
    g.contains.insert((
        "csharp.Apg.CsharpFrontend.Tests.Program".into(),
        "csharp.Apg.CsharpFrontend.Tests.Program.Main".into(),
    ));
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
    );
    g
}

/// The ASSEMBLED graph a partial scan produces when the changed
/// language spawns and the skipped language does not: the changed language's
/// full hierarchy is re-emitted, and the skipped language's cached per-file
/// facts arrive (its leaf module is the reused File's direct parent) but its
/// global scaffolding — the two pure-intermediate modules and every
/// `Module -> Module` hierarchy edge — is MISSING. This is exactly the
/// assembled graph the partial-skip oracle expects.
fn multi_lang_assembled(changed: &str, skipped: &str) -> Graph {
    let module = |_: &str| Node {
        kind: NodeKind::Module,
        ..Node::default()
    };
    let language = |_: &str| Node {
        kind: NodeKind::Language,
        ..Node::default()
    };
    let mut g = Graph::default();
    // PHASE_09: the changed language's re-emitted hierarchy is rooted and
    // carries its `Language` root.
    g.nodes.insert("go".into(), language("go"));
    g.nodes.insert("go.godemo".into(), module("go.godemo"));
    g.nodes
        .insert("go.godemo/changed".into(), module("go.godemo/changed"));
    g.nodes
        .insert(changed.into(), located(NodeKind::File, changed, 1, 40));
    g.nodes.insert(
        "go.godemo.changed.S".into(),
        located(NodeKind::Struct, changed, 1, 40),
    );
    g.nodes.insert(
        "go.godemo.changed.S.f".into(),
        located(NodeKind::Function, changed, 2, 10),
    );
    g.nodes.insert(
        "go.godemo.changed.S.h".into(),
        located(NodeKind::Function, changed, 12, 20),
    );
    g.contains.insert(("go".into(), "go.godemo".into()));
    g.contains.insert(("go".into(), "go.godemo/changed".into()));
    g.contains
        .insert(("go.godemo".into(), "go.godemo/changed".into()));
    g.contains
        .insert(("go.godemo/changed".into(), changed.into()));
    g.contains
        .insert((changed.into(), "go.godemo.changed.S".into()));
    g.contains
        .insert((changed.into(), "go.godemo.changed.S.f".into()));
    g.contains
        .insert((changed.into(), "go.godemo.changed.S.h".into()));
    g.contains
        .insert(("go.godemo.changed.S".into(), "go.godemo.changed.S.f".into()));
    g.contains
        .insert(("go.godemo.changed.S".into(), "go.godemo.changed.S.h".into()));
    // Cached facts for the skipped language: the reused File's direct-parent
    // module only — NO `csharp.Apg`, NO `csharp.Apg.CsharpFrontend`, NO
    // Module->Module edges and NO `csharp` Language root (that scaffolding is
    // replayed from the store only when the language is actually skipped).
    g.nodes.insert(
        "csharp.Apg.CsharpFrontend.Tests".into(),
        module("csharp.Apg.CsharpFrontend.Tests"),
    );
    g.nodes
        .insert(skipped.into(), located(NodeKind::File, skipped, 1, 20));
    g.nodes.insert(
        "csharp.Apg.CsharpFrontend.Tests.Program".into(),
        located(NodeKind::Struct, skipped, 1, 20),
    );
    g.nodes.insert(
        "csharp.Apg.CsharpFrontend.Tests.Program.Main".into(),
        located(NodeKind::Function, skipped, 2, 10),
    );
    g.contains
        .insert(("csharp.Apg.CsharpFrontend.Tests".into(), skipped.into()));
    g.contains.insert((
        skipped.into(),
        "csharp.Apg.CsharpFrontend.Tests.Program".into(),
    ));
    g.contains.insert((
        skipped.into(),
        "csharp.Apg.CsharpFrontend.Tests.Program.Main".into(),
    ));
    g.contains.insert((
        "csharp.Apg.CsharpFrontend.Tests.Program".into(),
        "csharp.Apg.CsharpFrontend.Tests.Program.Main".into(),
    ));
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
    );
    g
}

/// The TRUE new tree of the multi-language fixture — the full-rebuild
/// reference: the changed language re-emitted (with the new `...S.h`), the
/// skipped language untouched.
fn multi_lang_new(changed: &str, skipped: &str) -> Graph {
    let mut g = multi_lang_previous(changed, skipped);
    g.nodes.insert(
        "go.godemo.changed.S.h".into(),
        located(NodeKind::Function, changed, 12, 20),
    );
    g.contains
        .insert((changed.into(), "go.godemo.changed.S.h".into()));
    g.contains
        .insert(("go.godemo.changed.S".into(), "go.godemo.changed.S.h".into()));
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
    );
    g
}

/// The TRUE new tree of the multi-package Java fixture — the full-rebuild
/// reference: `pkg`, `pkg.a` (unchanged), `pkg.b` (changed), `pkg.c`
/// (unchanged), each package's `Module` record and `Module -> Module`
/// hierarchy edge, plus one File/Struct/Function per package. Java emits the
/// package hierarchy for EVERY package it walks, whether or not the package's
/// per-file facts pass the targeted emission filter.
fn java_pkg_tree(a: &str, b: &str, c: &str) -> Graph {
    let module = |_: &str| Node {
        kind: NodeKind::Module,
        ..Node::default()
    };
    let language = |_: &str| Node {
        kind: NodeKind::Language,
        ..Node::default()
    };
    let mut g = Graph::default();
    // PHASE_09: the ingestor roots every module/symbol FQN under the `java`
    // lang_switch id, and the stream carries its `Language` root.
    g.nodes.insert("java".into(), language("java"));
    for p in ["java.pkg", "java.pkg.a", "java.pkg.b", "java.pkg.c"] {
        g.nodes.insert(p.to_string(), module(p));
    }
    g.contains.insert(("java".into(), "java.pkg".into()));
    for p in ["java.pkg.a", "java.pkg.b", "java.pkg.c"] {
        g.contains.insert(("java".into(), p.to_string()));
    }
    for (pkg, file, ty) in [
        ("java.pkg.a", a, "A"),
        ("java.pkg.b", b, "B"),
        ("java.pkg.c", c, "C"),
    ] {
        let st = format!("{pkg}.{ty}");
        let fun = format!("{pkg}.{ty}.f");
        g.nodes
            .insert(file.to_string(), located(NodeKind::File, file, 1, 20));
        g.nodes
            .insert(st.clone(), located(NodeKind::Struct, file, 1, 20));
        g.nodes
            .insert(fun.clone(), located(NodeKind::Function, file, 2, 10));
        // The ingestor derives a `File -> unit` edge for every located
        // Struct AND Function (Pass B3), so the full-rebuild reference must
        // carry both or the oracle compares against a graph no full scan
        // would ever produce.
        g.contains.insert((pkg.to_string(), file.to_string()));
        g.contains.insert((file.to_string(), st.clone()));
        g.contains.insert((file.to_string(), fun.clone()));
        g.contains.insert((st.clone(), fun.clone()));
    }
    for p in ["java.pkg.a", "java.pkg.b", "java.pkg.c"] {
        g.contains.insert(("java.pkg".to_string(), p.to_string()));
    }
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
    );
    g
}

/// The dot-prefixed transient files this module creates (seed copy, publish
/// temp, backup). Ignores unrelated dotfiles such as `.DS_Store`.
fn transient_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| {
            n.starts_with('.')
                && (n.contains(".seed-") || n.contains(".graph-") || n.contains(".prev-"))
        })
        .collect();
    names.sort();
    names
}

/// Seeds `prev_path` and applies the standard delta (a body change to
/// `a.go` and the removal of `c.go`), returning the spliced copy together
/// with the assembled graph the delta was applied from.
fn seed_and_splice(prev_path: &Path, a: &str, b: &str, c: &str) -> (SeededDb, Graph) {
    let seeded = match seed(prev_path) {
        SeedDecision::Seed(s) => s,
        SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
    };
    let assembled = assembled_graph(a, b);
    let targets: BTreeSet<String> = [a.to_string(), c.to_string()].into_iter().collect();
    let removed: BTreeSet<String> = BTreeSet::new();
    seeded
        .apply(&SpliceDelta {
            graph: &assembled,
            targets: &targets,
            removed_fqns: &removed,
            scan: ScanRow {
                git_sha: Some("newsha".into()),
                git_clean: Some(true),
                content_key: Some("newkey".into()),
                scanned_at: "2026-01-02T00:00:00Z".into(),
            },
        })
        .unwrap();
    (seeded, assembled)
}

/// Reads the current `db.lbug` snapshot through the code oracle.
fn published_snapshot(path: &Path) -> BTreeSet<String> {
    let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
    let snap = code_snapshot(&db);
    drop(db);
    snap
}

// ---------------------------------------------------------------------------
// Tier-4 Agent fixture (phase-03 task-17)
// ---------------------------------------------------------------------------

/// The agent stream's rooted module identity.
const AGENT_MODULE: &str = "agent..opencode/agents";

/// Adds one `.opencode/agents` definition to `g`: the claimed definition `File`
/// and its tier-4 `Agent` node (`agent.<stem>`), both located at `file` with the
/// definition's 1-based line span and the md stream's `docs` code_type, plus the
/// agent module's `Module -> File` Contains edge.
fn add_agent_definition(g: &mut Graph, file: &str, stem: &str, sl: u32, el: u32) {
    let definition = |kind: NodeKind| Node {
        kind,
        location: Some(Location {
            path: PathBuf::from(file),
            start: 0,
            end: 0,
            start_line: sl,
            end_line: el,
        }),
        code_type: "docs".to_string(),
        ..Node::default()
    };
    g.nodes.insert(file.to_string(), definition(NodeKind::File));
    g.nodes
        .insert(format!("agent.{stem}"), definition(NodeKind::Agent));
    g.contains
        .insert((AGENT_MODULE.to_string(), file.to_string()));
}

/// The previous tree: the `agent` language root and its module, with the
/// definitions `alpha` (1..10) and `beta` (1..20).
fn agent_previous() -> Graph {
    let mut g = Graph::default();
    g.nodes.insert(
        "agent".into(),
        Node {
            kind: NodeKind::Language,
            ..Node::default()
        },
    );
    g.nodes.insert(
        AGENT_MODULE.into(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.contains.insert(("agent".into(), AGENT_MODULE.into()));
    add_agent_definition(&mut g, ".opencode/agents/alpha.md", "alpha", 1, 10);
    add_agent_definition(&mut g, ".opencode/agents/beta.md", "beta", 1, 20);
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
    );
    g
}

/// The assembled tree of an incremental scan: `alpha` re-emitted with a longer
/// body (1..14), a NEW `gamma` definition (1..8), and `beta` gone.
fn agent_assembled() -> Graph {
    let mut g = Graph::default();
    g.nodes.insert(
        "agent".into(),
        Node {
            kind: NodeKind::Language,
            ..Node::default()
        },
    );
    g.nodes.insert(
        AGENT_MODULE.into(),
        Node {
            kind: NodeKind::Module,
            ..Node::default()
        },
    );
    g.contains.insert(("agent".into(), AGENT_MODULE.into()));
    add_agent_definition(&mut g, ".opencode/agents/alpha.md", "alpha", 1, 14);
    add_agent_definition(&mut g, ".opencode/agents/gamma.md", "gamma", 1, 8);
    g.nodes.insert(
        SCAN_HEAD.into(),
        scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
    );
    g
}

/// The `Agent` rows of a DB file opened read-only, as
/// `(fqn, path, start_line, end_line, code_type)`.
fn agent_rows(path: &Path) -> BTreeSet<(String, String, u64, u64, String)> {
    let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
    let conn = Connection::new(&db).unwrap();
    let (names, rows) = query_rows(
        &conn,
        "MATCH (n:Agent) RETURN n.fqn AS fqn, n.path AS path, \
         n.start_line AS start_line, n.end_line AS end_line, n.code_type AS code_type",
    )
    .unwrap();
    let f = column_index(&names, "fqn").unwrap();
    let p = column_index(&names, "path").unwrap();
    let sl = column_index(&names, "start_line").unwrap();
    let el = column_index(&names, "end_line").unwrap();
    let ct = column_index(&names, "code_type").unwrap();
    let out = rows
        .iter()
        .map(|r| {
            (
                cell(r, f),
                cell(r, p),
                cell(r, sl).parse::<u64>().unwrap(),
                cell(r, el).parse::<u64>().unwrap(),
                cell(r, ct),
            )
        })
        .collect();
    drop(conn);
    drop(db);
    out
}

// ---------------------------------------------------------------------------
// Language ⊃ File fixture (csharp-projects phase-04 task-26)
// ---------------------------------------------------------------------------

const CS_TOP: &str = "cs/Top.cs";
const CS_NAMED: &str = "cs/Named.cs";

/// A synthetic csharp stream over `cs/Top.cs` and `cs/Named.cs`, filtered to
/// `only`. Each file sits in namespace `Some(ns)` or none (`None`: the empty
/// parent of a namespace-less file, emitted declaration-less). A namespaced
/// `Named.cs` declares `<ns>.Svc` with `f` (plus `h` when `named_h`).
fn cs_records(
    top_ns: Option<&str>,
    named_ns: Option<&str>,
    named_h: bool,
    only: &[&str],
    sha: &str,
) -> Vec<apg::schema::Record> {
    use apg::schema::Record;
    let mut out = vec![
        Record::ScanMeta {
            git_sha: Some(sha.into()),
            git_clean: Some(true),
            content_key: Some(format!("{sha}-key")),
            scanned_at: "2026-01-02T00:00:00Z".into(),
        },
        Record::LangSwitch {
            language: "csharp".into(),
        },
    ];
    for (path, ns) in [(CS_TOP, top_ns), (CS_NAMED, named_ns)] {
        if !only.contains(&path) {
            continue;
        }
        if let Some(ns) = ns {
            out.push(Record::Module { fqn: ns.into() });
        }
        out.push(Record::File {
            path: path.into(),
            parent: ns.unwrap_or("").into(),
            start_line: 1,
            end_line: if named_h && path == CS_NAMED { 40 } else { 20 },
        });
        let Some(ns) = ns.filter(|_| path == CS_NAMED) else {
            continue;
        };
        out.push(Record::Struct {
            id: "s1".into(),
            parent: ns.into(),
            name: "Svc".into(),
            path: path.into(),
            start: 0,
            end: 1,
            start_line: 1,
            end_line: 20,
        });
        let funs: &[(&str, &str, u32)] = if named_h {
            &[("f1", "f", 2), ("f2", "h", 12)]
        } else {
            &[("f1", "f", 2)]
        };
        for (id, name, sl) in funs {
            out.push(Record::Function {
                id: (*id).into(),
                parent: format!("{ns}.Svc"),
                name: (*name).into(),
                params: Vec::new(),
                file: path.into(),
                path: path.into(),
                start: 0,
                end: 1,
                start_line: *sl,
                end_line: sl + 5,
            });
            out.push(Record::Contains {
                from: "s1".into(),
                to: (*id).into(),
                properties: NodeProperties::default(),
            });
        }
    }
    out
}

/// Closes the worktree's live session (if any) and waits for its socket to
/// disappear, so a direct read-write DB open in the test can take the file
/// lock the session would otherwise hold.
fn stop_live_session(apg_root: &Path) {
    drop(apg::session::RebuildGuard::acquire(apg_root).unwrap());
}

/// One candidate `apg` invocation in `dir` with an isolated `HOME`; fails
/// loudly on a non-zero exit and returns the output.
fn apg_ok(dir: &Path, home: &str, args: &[&str]) -> std::process::Output {
    let out = apg::testutil::ApgCommand::new(args)
        .cwd(dir)
        .env("HOME", home)
        .output();
    assert!(
        out.status.success(),
        "{args:?} in {}: {}{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Writes the backlog item whose id is the project name into an already-inited
/// local layout (its `apg/backlog/` entry is committed and gitignored), so
/// `apg project start <id>` claims it without a commit that would stale main's
/// scan.
fn seed_start_item(dir: &Path, id: &str) {
    let backlog = dir.join("apg").join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{id}.md")),
        format!("---\nstate: now\nrank: 10\n---\n{id} body\n"),
    )
    .unwrap();
}

/// A scratch HOME beside (outside) `repo`, with the suite's plugin dir
/// pre-created so `apg init` skips `bun install`.
fn sibling_home(repo: &apg::testutil::Repo, tag: &str) -> PathBuf {
    let home = repo
        .root
        .parent()
        .unwrap()
        .join(format!("apg-{tag}-home-{}", std::process::id()));
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    home
}

/// Writes `dir`'s `apg/config.json` `frontends.cobol.copy-path = ["lib"]`,
/// preserving every other key (the layout `version` included): the scan
/// forwards that object to `cobolfrontend` as `APG_CONFIG`, so the copybook
/// search travels through config rather than a CLI flag.
fn cobol_lib_copy_path(dir: &Path) {
    let path = dir.join("apg/config.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["frontends"]["cobol"]["copy-path"] = serde_json::json!(["lib"]);
    let mut out = serde_json::to_string_pretty(&value).unwrap();
    out.push('\n');
    std::fs::write(&path, out).unwrap();
}

/// `cypher`'s `a`/`b`/`p` columns as sorted `"<a> -> <b> <p>"` lines; `p` is
/// the raw JSON value (`"{}"`, `null`, …), never decoded or re-encoded.
fn edge_lines(dir: &Path, home: &str, cypher: &str) -> Vec<String> {
    let out = apg_ok(dir, home, &["query", "--json", cypher]);
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).expect("json rows");
    let mut lines: Vec<String> = rows
        .iter()
        .map(|r| {
            let s = |k: &str| r[k].as_str().unwrap_or_default().to_string();
            format!("{} -> {} {}", s("a"), s("b"), r["p"])
        })
        .collect();
    lines.sort();
    lines
}

/// Every `sql.` Function/Struct → Struct Uses edge with its properties.
fn sql_uses_rows(dir: &Path, home: &str) -> Vec<String> {
    edge_lines(
        dir,
        home,
        "MATCH (a)-[r:Uses]->(b:Struct) WHERE a.fqn STARTS WITH 'sql.' AND (label(a) = 'Function' OR label(a) = 'Struct') RETURN a.fqn AS a, b.fqn AS b, r.properties AS p",
    )
}

/// The whole code graph of `dir`'s scanned `db.lbug`: the code oracle minus
/// its per-scan `Scan` row, plus each Struct/Function/File node's line span.
fn located_code_graph(dir: &Path) -> BTreeSet<String> {
    let db = Database::new(
        dir.join("apg/.trans/db.lbug"),
        fixture_db_config().read_only(true),
    )
    .unwrap();
    let mut out = code_snapshot(&db);
    out.retain(|l| !l.starts_with("Scan:"));
    let conn = Connection::new(&db).unwrap();
    for label in ["Struct", "Function", "File"] {
        let (_, rows) = query_rows(
            &conn,
            &format!("MATCH (n:{label}) RETURN n.fqn, n.start_line, n.end_line"),
        )
        .unwrap();
        for row in rows {
            out.insert(format!(
                "{label}@{}:{}-{}",
                cell(&row, 0),
                cell(&row, 1),
                cell(&row, 2)
            ));
        }
    }
    out
}

/// The code-node labels `graph` (a [`located_code_graph`]) holds at `fqn`.
fn labels_at(graph: &BTreeSet<String>, fqn: &str) -> Vec<&'static str> {
    ["Module", "Struct", "Function", "File"]
        .into_iter()
        .filter(|l| graph.contains(&format!("{l}:{fqn}:")))
        .collect()
}

/// Scratch ps repo (`files`, `apg init` committed, full main scan, project
/// `demo` started); in the worktree, adding+committing `added` moves `fqn`
/// from label `old` to `new`. The ps-only incremental re-scan spawns only the
/// ps frontend (the misc `.gitignore`/`.gitattributes` skipped and reused) and
/// takes the splice path, leaving only `new` at `fqn` and equalling an
/// `apg scan . --force` of the same tree.
fn ps_label_change_splices_like_force(
    tag: &str,
    files: &[(&str, &str)],
    added: (&str, &str),
    fqn: &str,
    old: &str,
    new: &str,
) {
    let repo = apg::testutil::Repo::new(tag);
    let home = sibling_home(&repo, tag);
    let home_s = home.to_str().unwrap();
    for (rel, text) in files {
        repo.write(rel, text);
    }
    repo.commit_all("ps fixture");
    // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
    repo.strip_fixture_config();
    apg_ok(&repo.root, home_s, &["init", "."]);
    repo.commit_all("apg init");
    apg_ok(&repo.root, home_s, &["scan", "."]);
    seed_start_item(&repo.root, "demo");
    apg_ok(&repo.root, home_s, &["project", "start", "demo"]);
    let wt = repo.root.join("apg/.worktrees/demo");
    let stderr = |out: std::process::Output| String::from_utf8_lossy(&out.stderr).into_owned();
    // The splice success line, never a fallback's `[load] splice:` line.
    let spliced = |log: &str| {
        log.lines()
            .any(|l| l.contains("[load]") && l.trim_end().ends_with("full load skipped"))
    };

    let before = located_code_graph(&wt);
    assert_eq!(
        labels_at(&before, fqn),
        [old],
        "precondition: {fqn} is a {old} before the change"
    );

    let path = wt.join(added.0);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, added.1).unwrap();
    apg::testutil::wt_commit(&wt, &[added.0], "label-changing add");
    let incremental = stderr(apg_ok(&wt, home_s, &["scan", "."]));
    let spawns: Vec<&str> = incremental
        .lines()
        .filter_map(|l| {
            l.strip_prefix("[scan] running ")
                .and_then(|r| r.strip_suffix(" frontend..."))
        })
        .collect();
    assert!(
        !spawns.is_empty() && spawns.iter().all(|l| *l == "ps"),
        "the ps-only edit must spawn only the ps frontend; misc is skipped and reused: \
         {incremental}"
    );
    assert!(
        spliced(&incremental) && incremental.contains("[load] splice:"),
        "the ps-only incremental re-scan must take the splice path: {incremental}"
    );
    assert!(
        !incremental.contains("[load] full-load fallback")
            && !incremental.contains("[load] writing parquet load files"),
        "the ps-only incremental re-scan must splice, never full-load: {incremental}"
    );
    let after = located_code_graph(&wt);
    assert_eq!(
        labels_at(&after, fqn),
        [new],
        "after the splice {fqn} is one {new} node, no stale {old}"
    );

    assert!(
        !spliced(&stderr(apg_ok(&wt, home_s, &["scan", ".", "--force"]))),
        "--force must full-rebuild"
    );
    let full = located_code_graph(&wt);
    assert_eq!(
        after.difference(&full).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "splice-only rows (a --force rebuild lacks them)"
    );
    assert_eq!(after, full, "the spliced code graph equals --force");

    let _ = std::fs::remove_dir_all(&repo.root);
    let _ = std::fs::remove_dir_all(&home);
}

/// The authored/transient rows of a DB file in the row identity the authored
/// digest folds: one `N:<table>:<cells>` line per non-code node row (its
/// `properties`/`updated` columns excluded — exactly the columns
/// `seed_authored_identity` projects) and one `E:<table>:<from>-><to>` line per
/// rel row whose SOURCE FQN is an authored node. The digest functions yield only
/// the folded value, so this recovers the individual rows the fallback oracle
/// prints when a published DB diverges from a `--force` rebuild.
fn authored_snapshot(path: &Path) -> BTreeSet<String> {
    /// The code / engine-bookkeeping node labels — never authored rows.
    const CODE_LABELS: &[&str] = &[
        "Module",
        "File",
        "Struct",
        "Function",
        "UnresolvedTarget",
        "Language",
        "Agent",
        "Scan",
        "PendingRemoval",
    ];
    /// The code-only rel tables: no authored source can appear in them.
    const CODE_RELS: &[&str] = &["UnresolvedCall", "UnresolvedUse"];

    let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
    let conn = Connection::new(&db).unwrap();
    let (names, tables) = query_rows(&conn, "CALL show_tables() RETURN name, type").unwrap();
    let name_i = column_index(&names, "name").unwrap();
    let type_i = column_index(&names, "type").unwrap();
    let mut authored: BTreeSet<String> = BTreeSet::new();
    let mut rows: BTreeSet<String> = BTreeSet::new();
    let mut rels: Vec<String> = Vec::new();
    for table_row in &tables {
        let table = cell(table_row, name_i);
        if cell(table_row, type_i) == "REL" {
            if !CODE_RELS.contains(&table.as_str()) {
                rels.push(table);
            }
            continue;
        }
        if CODE_LABELS.contains(&table.as_str()) {
            continue;
        }
        let (col_names, col_rows) =
            query_rows(&conn, &format!("CALL table_info('{table}') RETURN *")).unwrap();
        let col_i = column_index(&col_names, "name").unwrap();
        let projected: Vec<String> = col_rows
            .iter()
            .map(|r| cell(r, col_i))
            .filter(|c| c != "properties" && c != "updated")
            .collect();
        let fqn_i = projected
            .iter()
            .position(|c| c == "fqn")
            .expect("an authored node table is keyed on fqn");
        let selection = projected
            .iter()
            .map(|c| format!("n.`{c}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let (_, node_rows) =
            query_rows(&conn, &format!("MATCH (n:{table}) RETURN {selection}")).unwrap();
        for node in node_rows {
            authored.insert(cell(&node, fqn_i));
            let cells: Vec<String> = (0..projected.len()).map(|i| cell(&node, i)).collect();
            rows.insert(format!("N:{table}:{}", cells.join("|")));
        }
    }
    for table in rels {
        let (_, edge_rows) = query_rows(
            &conn,
            &format!("MATCH (a)-[:{table}]->(b) RETURN a.fqn, b.fqn"),
        )
        .unwrap();
        for edge in edge_rows {
            let from = cell(&edge, 0);
            if authored.contains(&from) {
                rows.insert(format!("E:{table}:{from}->{}", cell(&edge, 1)));
            }
        }
    }
    drop(conn);
    drop(db);
    rows
}

/// The symmetric difference of two row snapshots as bounded `only in …` lines
/// (multiplicity-insensitive is enough for the oracle: a changed value shows up
/// once per side).
fn row_diff(
    left: &BTreeSet<String>,
    right: &BTreeSet<String>,
    left_name: &str,
    right_name: &str,
) -> Vec<String> {
    let mut out: Vec<String> = left
        .symmetric_difference(right)
        .map(|row| {
            if left.contains(row) {
                format!("only {left_name}: {row}")
            } else {
                format!("only {right_name}: {row}")
            }
        })
        .collect();
    out.sort();
    out.truncate(40);
    out
}

/// Reclaims the shared fact store's per-file units for the worktree at `wt`
/// while leaving the store's per-worktree manifest and scan rows intact — the
/// store's own **documented cache-miss path**: a registered root that is no
/// longer a live checkout makes every unit unreachable to the collector, and
/// the next scan re-derives them. A full reclaim leaves every unit-less file
/// unchanged and `prepare_impl` promotes them all into the target set, so the
/// scan spawns every installed present-file language and the whole-base scope
/// gate takes the full-load fallback before any seed refusal. Returns the
/// number of units reclaimed.
fn reclaim_cached_units(apg_root: &Path, wt: &Path) -> usize {
    let store = apg::cache::FactStore::resolve(apg_root).expect("resolve the shared fact store");
    let id = apg::cache::worktree_id(wt);
    store
        .register_worktree(id, "/nonexistent/apg-fact-cache-miss")
        .expect("park the worktree root so its units are collectable");
    store.save_index().expect("commit the parked root");
    apg::cache::gc::collect(&store.root, apg::cache::gc::unix_now(), 0)
        .expect("collect the unreachable units")
        .units
        .len()
}

/// e2e tier -- real I/O: every test here builds/copies real `db.lbug` files
/// and writes node files under the temp dir. Each is
/// `#[ignore]`d, so a plain `cargo test` never runs one; the only entry
/// point is the named guard `cargo test-e2e`
/// (= `cargo test e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// (a) A seed copy preserves every table / every row of the previous DB.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn seed_copy_preserves_every_table_and_row() {
        let mut fixture = SeedFixture::new("preserve");
        let dir = fixture.root.clone();
        let prev = fixture.db_path();
        build_db(&prev, &fixture_graph());
        fixture.start();

        let before_schema = {
            let db = Database::new(&prev, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            extract_schema(&conn).unwrap()
        };
        let before_counts = {
            let db = Database::new(&prev, fixture_db_config().read_only(true)).unwrap();
            row_counts(&db)
        };

        let seeded = match seed(&prev) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => {
                panic!(
                    "expected a seed from a valid previous DB, got: {}",
                    f.describe()
                )
            }
        };

        // Same-directory temp sibling (task-3's rename stays on one filesystem),
        // distinct from the target, and the previous file is untouched.
        assert_eq!(seeded.temp_path.parent(), prev.parent());
        assert_ne!(seeded.temp_path, prev);
        assert!(seeded.temp_path.exists());
        assert!(prev.exists());

        // The whole file is preserved — byte-for-byte.
        assert_eq!(
            std::fs::read(&prev).unwrap(),
            std::fs::read(&seeded.temp_path).unwrap(),
            "the seed must be a whole-file copy"
        );

        // The opened copy answers the same schema and the same row counts.
        let conn = seeded.conn().unwrap();
        let after_schema = extract_schema(&conn).unwrap();
        assert_eq!(before_schema, after_schema, "schema preserved by the seed");
        drop(conn);
        let after_counts = row_counts(&seeded.db);
        assert_eq!(
            before_counts, after_counts,
            "every table/row preserved by the seed"
        );
        assert!(
            after_counts.get("UnresolvedTarget") == Some(&1),
            "the fixture's unresolved target row must survive: {after_counts:?}"
        );
        assert!(
            after_counts.get("Function") == Some(&1),
            "the fixture's function row must survive: {after_counts:?}"
        );

        let temp = seeded.temp_path.clone();
        drop(seeded);
        std::fs::remove_file(&temp).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (b) A missing previous DB invalidates the seed (fallback), and no temp is
    /// created.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn missing_previous_db_falls_back_to_full_load() {
        let fixture = SeedFixture::new("missing");
        let dir = fixture.root.clone();
        let prev = fixture.db_path();
        assert!(!prev.exists());

        match seed(&prev) {
            SeedDecision::FullLoad(SeedFallback::MissingPrevious) => {}
            SeedDecision::FullLoad(other) => {
                panic!("expected MissingPrevious, got: {}", other.describe())
            }
            SeedDecision::Seed(_) => panic!("a missing previous DB must never seed"),
        }
        assert!(seed_temps(&prev).is_empty(), "no temp on the missing path");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (c) An incompatible schema invalidates the seed (fallback): the previous
    /// DB opens but its tables differ from this binary's `create_schema`.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn incompatible_schema_falls_back_to_full_load() {
        let mut fixture = SeedFixture::new("schema");
        let dir = fixture.root.clone();
        let prev = fixture.db_path();
        {
            let db = Database::new(&prev, fixture_db_config()).unwrap();
            let conn = Connection::new(&db).unwrap();
            // Deliberately wrong: one table, none of the expected ones.
            conn.query("CREATE NODE TABLE Widget(fqn STRING PRIMARY KEY, extra INT64)")
                .unwrap();
            drop(conn);
            drop(db);
        }
        fixture.start();

        match seed(&prev) {
            SeedDecision::FullLoad(SeedFallback::IncompatibleSchema(_)) => {}
            SeedDecision::FullLoad(other) => {
                panic!("expected IncompatibleSchema, got: {}", other.describe())
            }
            SeedDecision::Seed(_) => panic!("a schema mismatch must never seed"),
        }
        assert!(seed_temps(&prev).is_empty(), "no temp on the schema path");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (c) A storage-format / version mismatch (a file that is not a database)
    /// invalidates the seed (fallback), and no temp is left behind.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn unreadable_previous_db_falls_back_to_full_load() {
        let fixture = SeedFixture::new("format");
        let dir = fixture.root.clone();
        let prev = fixture.db_path();
        std::fs::write(&prev, b"this is definitely not a db").unwrap();

        match seed(&prev) {
            SeedDecision::FullLoad(SeedFallback::Unreadable(_)) => {}
            SeedDecision::FullLoad(other) => {
                panic!("expected Unreadable, got: {}", other.describe())
            }
            SeedDecision::Seed(_) => panic!("a non-database file must never seed"),
        }
        assert!(seed_temps(&prev).is_empty(), "no temp on the format path");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Delta application (phase-03 task-2)
    // -----------------------------------------------------------------------

    /// The equivalence proof (`domain.constraint.db-splice-equivalence`): a
    /// spliced DB's code node/edge/UnresolvedTarget/Scan sets equal a full
    /// rebuild's, while covering persist / disappear / unresolved-GC / Scan
    /// refresh in one delta.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn delta_application_matches_a_full_rebuild() {
        let mut fixture = SeedFixture::new("delta");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();
        let c = "/x/c.go".to_string();

        let previous = previous_graph(&a, &b, &c);
        build_db(&prev_path, &previous);
        fixture.start();

        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };

        let assembled = assembled_graph(&a, &b);
        // The delete scope for a body-only change to a.go plus the removal of
        // c.go: the changed file and the removed file. b.go is cut off (its
        // caller edge must survive the splice untouched).
        let targets: BTreeSet<String> = [a.clone(), c.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        let delta = SpliceDelta {
            graph: &assembled,
            targets: &targets,
            removed_fqns: &removed,
            scan: ScanRow {
                git_sha: Some("newsha".into()),
                git_clean: Some(true),
                content_key: Some("newkey".into()),
                scanned_at: "2026-01-02T00:00:00Z".into(),
            },
        };

        let report = seeded.apply(&delta).unwrap();
        // The delta's persisting and newly-emitted units are upserted: the
        // changed a.go File, its m.A/m.A.f/m.A.h and the newly referenced
        // ext.New. Module `m` is NOT re-decided — it also owns the unchanged
        // b.go outside the target set, so only a WHOLLY-targeted module is
        // re-decided and this one keeps its seed row and Contains rels.
        assert_eq!(
            report.nodes_upserted, 5,
            "a.go's units + ext.New upserted, partially-targeted m kept: {report:?}"
        );
        assert_eq!(
            report.nodes_deleted, 3,
            "c.go, m.C.q, m.C disappear: {report:?}"
        );
        // Module `m` is only partially targeted (b.go is unchanged), so its
        // seed Contains rels (m→a.go, m→b.go) are neither replaced nor
        // re-merged — one fewer delete/merge than the wholly-targeted case.
        assert_eq!(
            report.edges_deleted, 7,
            "authored rels replaced: {report:?}"
        );
        assert_eq!(report.edges_merged, 7, "delta rels re-merged: {report:?}");
        assert_eq!(
            report.unresolved_gc, 1,
            "ext.Old is now unreferenced: {report:?}"
        );
        assert!(report.scan_refreshed);

        // The full-rebuild reference: the same assembled graph loaded whole.
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &assembled);

        let spliced = code_snapshot(&seeded.db);
        let expected = {
            let db = Database::new(&expected_path, fixture_db_config().read_only(true)).unwrap();
            let snap = code_snapshot(&db);
            drop(db);
            snap
        };
        assert_eq!(
            spliced, expected,
            "a spliced DB must answer identically to a full rebuild"
        );

        // Spot-check the three cases that motivate the scheme.
        assert!(
            spliced.contains("Calls:m.B.g->m.A.f"),
            "a caller OUTSIDE the delta must keep its edge to a persisting FQN"
        );
        assert!(
            !spliced.contains("Function:m.C.q:") && !spliced.contains("Module:m.C:"),
            "the removed file's unit and its orphaned module must be gone"
        );
        assert!(
            spliced.contains("UnresolvedTarget:ext.New:stdlib")
                && !spliced
                    .iter()
                    .any(|s| s.starts_with("UnresolvedTarget:ext.Old")),
            "the shared UnresolvedTarget rows must be insert-then-GC'd"
        );
        assert!(
            spliced.contains("Scan:scan/HEAD|newsha|true|newkey|2026-01-02T00:00:00Z"),
            "the seeded Scan row must be refreshed, not preserved"
        );

        let temp = seeded.temp_path.clone();
        drop(seeded);
        std::fs::remove_file(&temp).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The splice seeds the LOCAL `db.lbug` while the
    /// manifest/delta live in the shared redb store
    /// (`<git-common-dir>/apg/facts.db`), scoped to this worktree's id. When
    /// another worktree scans in between, this worktree's store scan row
    /// advances past this worktree's DB; the empty-target case then upserts no
    /// code unit and the stale seeded rows survive — the published DB is NOT a
    /// full rebuild, and the next freshness fast-path reuses it. The
    /// equivalence-guarded seed must refuse such a DB and hand the caller to the
    /// full load.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn stale_local_seed_is_refused_when_another_worktree_advanced_the_store() {
        use apg::cache::{CacheKey, Manifest, ScanConfigKey};
        use apg::delta::ScanRecord;

        let mut fixture = SeedFixture::new("stale-seed");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();
        let c = "/x/c.go".to_string();

        // This worktree's LOCAL DB: built by its last scan at content "oldkey".
        // It carries an authored/transient row (a requirement + its edge) so the
        // authored-identity guard has something to agree on.
        build_db(&prev_path, &with_authored_row(previous_graph(&a, &b, &c)));
        fixture.start();

        // The ASSEMBLED graph for this worktree's CURRENT tree, and its full
        // rebuild (the same graph loaded whole) — the correctness reference.
        // The assembled graph carries the SAME authored/transient rows as the
        // seed, so the content-key / cross-worktree staleness is the only
        // divergence this test exercises.
        let assembled = with_authored_row(assembled_graph(&a, &b));
        let assembled_authored = assembled_authored_identity(&assembled);
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &assembled);
        let expected = published_snapshot(&expected_path);

        // Another worktree (B) scanned in between. B's tree content equals this
        // worktree's current tree, so the SHARED scan record carries the current
        // key ("newkey") and the shared-manifest diff against the current tree
        // is EMPTY — the feedback's empty-target case.
        let store = dir.join("facts");
        std::fs::create_dir_all(&store).unwrap();
        let key = CacheKey::compute(&ScanConfigKey::default());
        ScanRecord {
            sha: "newsha".into(),
            cache_key: key,
            manifest: Manifest {
                root: dir.to_string_lossy().into_owned(),
                entries: Default::default(),
            },
            content_key: Some("newkey".into()),
        }
        .save(&store)
        .unwrap();
        let recorded = ScanRecord::load(&store, &dir).unwrap();

        // The unguarded splice — the pre-fix behaviour — applies the
        // empty-target delta: no code unit is upserted, so the stale seeded
        // rows survive and the DB carries the seed's older tree. The DB
        // therefore DIVERGES from a full rebuild: exactly the bug this guard
        // prevents.
        {
            let seeded = match seed(&prev_path) {
                SeedDecision::Seed(s) => s,
                SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
            };
            let targets: BTreeSet<String> = BTreeSet::new();
            let removed: BTreeSet<String> = BTreeSet::new();
            seeded
                .apply(&SpliceDelta {
                    graph: &assembled,
                    targets: &targets,
                    removed_fqns: &removed,
                    scan: ScanRow {
                        git_sha: Some("newsha".into()),
                        git_clean: Some(true),
                        content_key: Some("newkey".into()),
                        scanned_at: "2026-01-02T00:00:00Z".into(),
                    },
                })
                .unwrap();
            assert_ne!(
                code_snapshot(&seeded.db),
                expected,
                "an empty-target splice of a stale seed must diverge from a full rebuild"
            );
            let temp = seeded.temp_path.clone();
            drop(seeded);
            std::fs::remove_file(&temp).ok();
        }

        // The fix: the shared recorded key ("newkey") does not match the local
        // seed's own key ("oldkey"), so the splice is REFUSED — the caller runs
        // the full load, which is the correctness reference. The assembled
        // authored identity MATCHES the seed, so the refusal is unambiguously
        // the content-key staleness, not the authored guard.
        match seed_checked(
            &prev_path,
            recorded.content_key.as_deref(),
            &assembled_authored,
        ) {
            SeedDecision::FullLoad(SeedFallback::StaleSeed { seed, recorded }) => {
                assert_eq!(seed, "oldkey");
                assert_eq!(recorded, "newkey");
            }
            SeedDecision::FullLoad(other) => {
                panic!("expected StaleSeed, got: {}", other.describe())
            }
            SeedDecision::Seed(_) => panic!("a stale local seed must never seed"),
        }

        // The common single-worktree case still seeds: the shared recorded key
        // IS the local DB's own key AND the seed represents the assembled
        // authored/transient rows.
        match seed_checked(&prev_path, Some("oldkey"), &assembled_authored) {
            SeedDecision::Seed(s) => s.discard().unwrap(),
            SeedDecision::FullLoad(f) => {
                panic!("a current local seed must still splice: {}", f.describe())
            }
        }

        // A missing key on either side is ineligible — equivalence cannot be
        // verified.
        assert!(matches!(
            seed_checked(&prev_path, None, &assembled_authored),
            SeedDecision::FullLoad(SeedFallback::StaleSeed { .. })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A spec-only change-set: the assembled graph carries the SAME code as the
    /// seed DB but DIFFERENT authored/transient rows (an extra `Requirement`).
    /// The splice writes no authored row, so seeding this DB would publish a
    /// `db.lbug` that diverges from the assembled authored rows the full load
    /// projects. The authored-identity guard must refuse the seed and hand the
    /// caller to the full load, which
    /// projects exactly the assembled authored/transient tables — so a spec-only
    /// splice can never diverge from a full rebuild.
    ///
    /// The guard keys on the assembled authored identity: a matching content
    /// key alone does not return `Seed`, so the step-3 assertion below (an
    /// `UnrepresentedAuthored` fallback) holds.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn spec_only_delta_cannot_diverge_from_full_rebuild() {
        let mut fixture = SeedFixture::new("spec-only-splice");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();

        // The seed DB: fixture code + authored rows (`req`) + `Scan` row, built
        // through the same full load the scan path uses.
        let seed_graph = seeded_authored_graph(fixture_graph());
        build_db(&prev_path, &seed_graph);
        fixture.start();
        let seed_authored = seed_authored_identity(&prev_path).unwrap();

        // The assembled graph: the same code, one EXTRA authored requirement —
        // a spec-only delta whose authored rows the seed does not represent.
        let assembled = with_authored_delta(fixture_graph());
        let assembled_authored = assembled_authored_identity(&assembled);
        assert_ne!(
            seed_authored, assembled_authored,
            "the fixture must genuinely diverge in authored rows"
        );

        // (1) The guard refuses: the content key matches ("oldkey"), but the
        // seed does not represent the assembled authored rows, so the caller runs
        // the full load instead of publishing a diverged DB.
        match seed_checked(&prev_path, Some("oldkey"), &assembled_authored) {
            SeedDecision::FullLoad(SeedFallback::UnrepresentedAuthored {
                assembled: a,
                seed: s,
            }) => {
                assert_eq!(a, assembled_authored);
                assert_eq!(s, seed_authored);
            }
            SeedDecision::FullLoad(other) => {
                panic!("expected UnrepresentedAuthored, got: {}", other.describe())
            }
            SeedDecision::Seed(_) => panic!(
                "a spec-only delta must never seed: the spliced DB would diverge from the recorded authored rows"
            ),
        }

        // (2) Positive control: when the assembled authored rows DO match the
        // seed's, the guard is not over-broad — it still seeds.
        let represented = seeded_authored_graph(fixture_graph());
        let represented_authored = assembled_authored_identity(&represented);
        assert_eq!(represented_authored, seed_authored);
        match seed_checked(&prev_path, Some("oldkey"), &represented_authored) {
            SeedDecision::Seed(s) => s.discard().unwrap(),
            SeedDecision::FullLoad(f) => {
                panic!(
                    "the guard must not refuse a represented seed: {}",
                    f.describe()
                )
            }
        }

        // (3) The full-load reference: the guard's fallback loads the assembled
        // graph whole, so the resulting DB carries exactly the assembled
        // authored/transient rows — no divergence is possible.
        let mut full_fixture = SeedFixture::new("spec-only-splice-full");
        let full_path = full_fixture.db_path();
        build_db(&full_path, &assembled);
        full_fixture.start();
        assert_eq!(
            seed_authored_identity(&full_path).unwrap(),
            assembled_authored,
            "the full load must project exactly the assembled authored rows"
        );
        let full_counts = {
            let db = Database::new(&full_path, fixture_db_config().read_only(true)).unwrap();
            row_counts(&db)
        };
        assert_eq!(full_counts.get("Requirement"), Some(&2));
        assert_eq!(full_counts.get("Service"), Some(&1));
        assert_eq!(full_counts.get("DrivenBy"), Some(&2));

        let full_root = full_fixture.root.clone();
        drop(full_fixture);
        let _ = std::fs::remove_dir_all(&full_root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The recovery proof for
    /// `requirements.requirement.freshness-fast-path-cannot-mask-divergence`: a
    /// re-anchored, agreeing `Scan`-row pair cannot declare a DB that dropped an
    /// authored row fresh.
    ///
    /// 1. A scratch project worktree carries an authored `Requirement` under
    ///    `apg/layers/**`; a hermetic scan builds `db.lbug` in sync with it.
    /// 2. A `--durable` write returns only after its durable step — the live
    ///    session writes the node file, makes exactly one commit and refreshes
    ///    the DB's own `Scan` row — re-anchoring that row to the current state:
    ///    the trap the guard must catch.
    /// 3. Re-anchoring done, the authored row is dropped from `db.lbug` ONLY
    ///    (the tree still carries it), producing a DB the tree contradicts while
    ///    the re-anchored Scan row still names the current git state. The drop must
    ///    FOLLOW that write: each write re-projects the whole effective node set,
    ///    so an earlier drop would be healed.
    /// 4. `is_fresh(apg_root)` is FALSE — the DB's ACTUAL authored digest is
    ///    compared to the on-disk tree, never to the refreshed Scan row — so the
    ///    next scan does NOT fast-path: it rebuilds and restores the row.
    ///
    /// Without the authored/transient reconciliation, step 4's `!is_fresh`
    /// assertion fails: the re-anchored, agreeing Scan-row pair would make the
    /// diverged DB look fresh and it would be reused.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/db.lbug/git); run via cargo test-e2e"]
    fn diverged_authored_rows_are_not_fast_pathed() {
        use apg::artifacts::ArtifactDb;
        use apg::testutil::{self, Repo};

        let repo = Repo::new("splice-diverged-authored");
        let wt = repo.start_project("foo");
        let apg_root = wt.join(apg::specs::LAYOUT);
        // The raw git2 worktree fixture skips `apg project start`, whose
        // registry rows every named-project store resolution
        // (`project_apg_root`) reads. The handle is scoped so it releases the
        // registry DB before the first store write reopens it.
        {
            let registry =
                apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
            let mut main =
                apg::registry::RegistryEntry::new("main", repo.root.canonicalize().unwrap());
            main.branch = Some("main".to_string());
            registry.put(&main).unwrap();
            let mut entry =
                apg::registry::RegistryEntry::new("foo", repo.project_worktree_dir("foo"));
            entry.branch = Some("foo".to_string());
            registry.put(&entry).unwrap();
        }

        // 1. The checkout carries an authored Requirement threaded through the
        //    minimal whole-model-valid spine (SPEC §8.1): a Stakeholder
        //    `requires` it, a leaf Group's Service is `driven-by` it and is
        //    `realises`'d by a Component that `is-role`s a Role. Commit it so the
        //    worktree is clean, then scan: `db.lbug` carries the authored rows
        //    and its `Scan` row records the clean HEAD.
        let mut owner = testutil::node("requirements", "stakeholder", "owner");
        owner.body = "the owner".to_string();
        owner.out = vec![testutil::out_edge(
            "requires",
            "requirements.requirement.req",
        )];

        let mut req = testutil::node("requirements", "requirement", "req");
        req.body = "the authored row the divergence will drop".to_string();
        req.in_edges = vec![
            testutil::in_edge("requires", "requirements.stakeholder.owner"),
            testutil::in_edge("driven-by", "domain.service.svc"),
        ];

        let mut grp = testutil::node("domain", "group", "g");
        grp.out = vec![testutil::out_edge("contains", "domain.service.svc")];

        let mut svc = testutil::node("domain", "service", "svc");
        svc.out = vec![testutil::out_edge(
            "driven-by",
            "requirements.requirement.req",
        )];
        svc.in_edges = vec![
            testutil::in_edge("contains", "domain.group.g"),
            testutil::in_edge("realises", "solution.component.cmp"),
        ];

        let mut cmp = testutil::node("solution", "component", "cmp");
        cmp.out = vec![
            testutil::out_edge("realises", "domain.service.svc"),
            testutil::out_edge("is-role", "solution.role.r"),
        ];

        let mut role = testutil::node("solution", "role", "r");
        role.properties
            .insert("applies-to".to_string(), "component".to_string());
        role.in_edges = vec![testutil::in_edge("is-role", "solution.component.cmp")];

        let req_path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Requirements,
            "requirement",
            "req",
        );
        for node in [owner, req, grp, svc, cmp, role] {
            apg::layers::write_node(&apg_root, &node).unwrap();
        }
        testutil::wt_commit_paths(
            &wt,
            &[
                "apg/layers/requirements/requirement/req.json",
                "apg/layers/requirements/stakeholder/owner.json",
                "apg/layers/domain/group/g.json",
                "apg/layers/domain/service/svc.json",
                "apg/layers/solution/component/cmp.json",
                "apg/layers/solution/role/r.json",
            ],
            "author requirement",
        );
        testutil::scan_checkout(&wt).unwrap();
        {
            let db = ArtifactDb::open(&apg_root).unwrap();
            assert!(
                db.has_node("requirements.requirement.req"),
                "the scan must project the authored row"
            );
        }
        assert!(
            apg::git::is_fresh(&apg_root),
            "a scan carrying an authored row must be fresh"
        );

        // 2. A durable write returns only after its own durable step: the live
        //    session applies the change to its held DB at once and queues the
        //    durable step (write the node file, make exactly one commit, refresh
        //    the Scan row) — `--durable` waits for that step — re-anchoring the
        //    DB's own `Scan` row to the current (post-commit) state.
        //
        //    The branch's base carries no parseable `apg/layers/**`, so
        //    `global_delta_touched` is fail-safe true and this requirements write
        //    needs a current `review:global`.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let add = testutil::ApgCommand::new(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "req2",
            "--durable",
        ])
        .cwd(&wt)
        .output();
        assert!(
            add.status.success(),
            "node add: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        // Root `req2` under `req` (via `contains` decomposition) and drive it
        // from the seeded Service, keeping the committed model whole-model-valid
        // at every write (SPEC §8.1/§3.4).
        let contains = testutil::ApgCommand::new(&[
            "edge",
            "add",
            "contains",
            "requirements.requirement.req",
            "requirements.requirement.req2",
            "--durable",
        ])
        .cwd(&wt)
        .output();
        assert!(
            contains.status.success(),
            "edge add contains: {}",
            String::from_utf8_lossy(&contains.stderr)
        );
        // The `req2` add and this `contains` edge stale `review:requirements`,
        // which the domain-touching `driven-by` edge needs.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        let driven_by = testutil::ApgCommand::new(&[
            "edge",
            "add",
            "driven-by",
            "domain.service.svc",
            "requirements.requirement.req2",
            "--durable",
        ])
        .cwd(&wt)
        .output();
        assert!(
            driven_by.status.success(),
            "edge add driven-by: {}",
            String::from_utf8_lossy(&driven_by.stderr)
        );

        // The re-anchor landed: the DB's own Scan row names the post-commit
        // state — the pre-fix trap's fresh-looking recorded state.
        let db_scan = apg::git::db_recorded_scan(&apg_root).expect("DB Scan row");
        let state = apg::git::git_state(&apg_root);
        assert_eq!(
            (
                Some(db_scan.sha.clone()),
                db_scan.clean,
                db_scan.content_key.clone()
            ),
            (state.sha.clone(), state.clean, state.content_key.clone()),
            "the durability write must leave the DB Scan row re-anchored to the current state"
        );

        // The direct `detach_node` open below needs the `--durable` writes'
        // live session closed under session.lock; the guard drops immediately.
        stop_live_session(&apg_root);

        // 3. Drop the authored `req` row from `db.lbug` ONLY — the tree still
        //    carries it. The re-anchored, agreeing Scan-row pair now hides the
        //    divergence from the pre-fix fast path.
        let deleted = testutil::detach_node(&apg_root, "requirements.requirement.req");
        assert_eq!(deleted, 1, "exactly one authored row must be dropped");
        {
            let db = ArtifactDb::open(&apg_root).unwrap();
            assert!(
                !db.has_node("requirements.requirement.req"),
                "the authored row must be gone from the DB"
            );
            assert!(
                db.has_node("requirements.requirement.req2"),
                "the durability write's row must survive the drop"
            );
        }
        assert!(req_path.exists(), "the tree must still carry the row");

        // 4. The recovery safety net: the re-anchored Scan row cannot mask the
        //    dropped row — the DB's actual authored digest differs from the
        //    tree's, so the fast path is NOT fresh and the DB is not reused.
        assert!(
            !apg::git::is_fresh(&apg_root),
            "a diverged authored row must make the DB unfresh even with an agreeing, re-anchored Scan row"
        );

        // The next scan therefore does not fast-path; it rebuilds from the tree
        // and restores the dropped authored row in `db.lbug`.
        testutil::scan_checkout(&wt).unwrap();
        {
            let db = ArtifactDb::open(&apg_root).unwrap();
            assert!(
                db.has_node("requirements.requirement.req"),
                "the rebuilding scan must restore the dropped authored row"
            );
            assert!(db.has_node("requirements.requirement.req2"));
        }

        testutil::remove(&repo);
    }

    /// The spawn skip must not delete a skipped language's global module
    /// scaffolding. The assembled graph is MISSING the skipped language's
    /// pure-intermediate modules and every `Module -> Module` hierarchy edge —
    /// exactly what a partial scan that skips that language produces — yet the
    /// spliced DB must equal a full rebuild of the TRUE tree (same node set
    /// incl. modules, per-rel-type Contains counts, the UnresolvedTarget set,
    /// and the Scan row). Treating every seeded module as in scope would
    /// `DETACH DELETE` the scaffolding the assembled graph could not vouch for;
    /// the splice must keep it.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn module_scaffolding_survives_a_partial_scan_that_skips_a_language() {
        let mut fixture = SeedFixture::new("skipped-lang");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let changed = "/x/go/changed.go".to_string();
        let skipped = "/x/csharp/Tests.cs".to_string();

        build_db(&prev_path, &multi_lang_previous(&changed, &skipped));
        fixture.start();
        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };

        // The win-B assembled graph: the changed language re-emitted, the
        // skipped language's cached file facts only (no global scaffolding).
        let assembled = multi_lang_assembled(&changed, &skipped);
        // The delete scope is exactly the changed language's file.
        let targets: BTreeSet<String> = [changed.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        let report = seeded
            .apply(&SpliceDelta {
                graph: &assembled,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();

        // The skipped language is untouched, so nothing disappears.
        assert_eq!(
            report.nodes_deleted, 0,
            "an untouched skipped language has no disappearing units: {report:?}"
        );
        let spliced = code_snapshot(&seeded.db);
        for row in [
            "Module:csharp.Apg:",
            "Module:csharp.Apg.CsharpFrontend:",
            "Module:csharp.Apg.CsharpFrontend.Tests:",
            "Contains:csharp.Apg->csharp.Apg.CsharpFrontend",
            "Contains:csharp.Apg.CsharpFrontend->csharp.Apg.CsharpFrontend.Tests",
        ] {
            assert!(
                spliced.contains(row),
                "the skipped language's scaffolding must survive: {row}\n{spliced:?}"
            );
        }

        // The full-rebuild reference: the TRUE new tree, loaded whole — NOT the
        // same assembled graph (which would make the oracle miss the bug).
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &multi_lang_new(&changed, &skipped));
        let expected = {
            let db = Database::new(&expected_path, fixture_db_config().read_only(true)).unwrap();
            let snap = code_snapshot(&db);
            drop(db);
            snap
        };
        assert_eq!(
            spliced, expected,
            "a spliced DB must answer identically to a full rebuild"
        );

        let temp = seeded.temp_path.clone();
        drop(seeded);
        std::fs::remove_file(&temp).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The DATABASE half of the partial-skip oracle: the assembly a partial scan
    /// produces — one language spawned, another skipped — must carry the
    /// skipped language's global scaffolding — pure-intermediate modules and
    /// every `Module -> Module` edge, which no per-file fact unit carries — so a
    /// database built from it has the same tables and rows as a full rebuild of
    /// the TRUE tree. The scaffolding must be replayed from the store into that
    /// assembly; without the replay the assembled graph cannot carry it and the
    /// database diverges.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn partial_scan_export_matches_a_full_rebuild() {
        use apg::cache::{CacheKey, FactStore, FileFragment, ModuleScaffolding, ScanConfigKey};
        use apg::ingest::{IngestOptions, Reuse, ingest_with_reuse};
        use apg::schema::Record;

        let dir = scratch("export-equiv");
        let changed = "go/changed.go".to_string();
        let skipped = "csharp/Tests.cs".to_string();
        let cache_key = CacheKey::compute(&ScanConfigKey::default());

        // The last FULL scan's graph: both languages' complete scaffolding.
        let previous = multi_lang_previous(&changed, &skipped);
        let mut store = FactStore::at(dir.join("facts"));
        let frag = FileFragment::from_graph(
            &previous,
            &skipped,
            "csharp/Tests.cs",
            "oid-skipped",
            "csharp",
        );
        store.put(&frag, "/x", &cache_key).unwrap();
        let scaffolding = ModuleScaffolding::extract(&previous, Path::new("/x"));
        // The record is addressed by the digest of the file set this scan
        // observed for each language. The skipped language's observed set is
        // exactly its reused file; the spawned language's is its re-emitted one.
        let observed: std::collections::BTreeMap<String, String> = [
            ("csharp/Tests.cs".to_string(), "oid-skipped".to_string()),
            ("go/changed.go".to_string(), "oid-changed".to_string()),
        ]
        .into_iter()
        .collect();
        let digests: std::collections::BTreeMap<String, String> = scaffolding
            .keys()
            .map(|lang| {
                (
                    lang.clone(),
                    ModuleScaffolding::inputs_digest(lang, &observed),
                )
            })
            .collect();
        for (lang, record) in &scaffolding {
            store
                .put_scaffolding(lang, record, &cache_key, &digests[lang])
                .unwrap();
        }
        // Commit the write round: the facade's reads see committed state only.
        store.save_index().unwrap();

        // The win-B assembly: only the changed language re-emits facts; the
        // skipped file comes from the cache and its scaffolding from the store.
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: vec![(
                "csharp/Tests.cs".to_string(),
                "csharp".to_string(),
                "oid-skipped".to_string(),
            )],
            reader_root: "/x".to_string(),
            skipped_langs: ["csharp".to_string()].into_iter().collect(),
        };
        let records = vec![
            Record::ScanMeta {
                git_sha: Some("newsha".into()),
                git_clean: Some(true),
                content_key: Some("newkey".into()),
                scanned_at: "2026-01-02T00:00:00Z".into(),
            },
            Record::LangSwitch {
                language: "go".into(),
            },
            Record::Module {
                fqn: "godemo".into(),
            },
            Record::Module {
                fqn: "godemo/changed".into(),
            },
            Record::File {
                path: changed.clone(),
                parent: "godemo/changed".into(),
                start_line: 1,
                end_line: 30,
            },
            Record::Struct {
                id: "s1".into(),
                parent: "godemo.changed".into(),
                name: "S".into(),
                path: changed.clone(),
                start: 0,
                end: 1,
                start_line: 1,
                end_line: 30,
            },
            Record::Function {
                id: "f1".into(),
                parent: "godemo.changed.S".into(),
                name: "f".into(),
                params: Vec::new(),
                file: changed.clone(),
                path: changed.clone(),
                start: 0,
                end: 1,
                start_line: 2,
                end_line: 10,
            },
            Record::Function {
                id: "f2".into(),
                parent: "godemo.changed.S".into(),
                name: "h".into(),
                params: Vec::new(),
                file: changed.clone(),
                path: changed.clone(),
                start: 0,
                end: 1,
                start_line: 12,
                end_line: 20,
            },
            Record::Contains {
                from: "godemo".into(),
                to: "godemo/changed".into(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: "s1".into(),
                to: "f1".into(),
                properties: NodeProperties::default(),
            },
            Record::Contains {
                from: "s1".into(),
                to: "f2".into(),
                properties: NodeProperties::default(),
            },
        ];
        let (assembled, _) = ingest_with_reuse(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            Some(&reuse),
            None,
        );

        // The TRUE new tree, loaded whole — the full-rebuild database reference.
        let reference = multi_lang_new(&changed, &skipped);
        let assembled_path = dir.join("assembled.lbug");
        let reference_path = dir.join("reference.lbug");
        build_db(&assembled_path, &assembled);
        build_db(&reference_path, &reference);
        let assembled_snap = published_snapshot(&assembled_path);
        let reference_snap = published_snapshot(&reference_path);
        assert_eq!(
            assembled_snap, reference_snap,
            "a partial scan that skips a language must build a full rebuild's database"
        );
        assert_eq!(
            table_counts(&assembled_path),
            table_counts(&reference_path),
            "every table's row count must equal a full rebuild"
        );
        // The skipped language's scaffolding is present in the database itself.
        for row in [
            "Module:csharp.Apg:",
            "Module:csharp.Apg.CsharpFrontend:",
            "Contains:csharp.Apg->csharp.Apg.CsharpFrontend",
        ] {
            assert!(
                assembled_snap.contains(row),
                "the database must carry the skipped language's scaffolding: {row}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A **spawned** language's global `Module -> Module`
    /// scaffolding must reach the DATABASE even when its per-file facts are
    /// filtered to a target set. `partial_scan_export_matches_a_full_rebuild`
    /// covers the SKIPPED language (its scaffolding is replayed from the store);
    /// this covers the SPAWNED one, where `Reuse.skipped_langs` is EMPTY so pass
    /// 2b replays nothing — the scaffolding can only come from the scanned
    /// stream. The condition is Java's: a multi-package tree (`pkg`, `pkg.a`
    /// unchanged, `pkg.b` changed, `pkg.c` unchanged) where the targeted scan
    /// re-emits only `pkg.b`'s per-file facts, yet the walk covers every package.
    /// The scanner emits the global package hierarchy for every walked package;
    /// emitting only the target package's would leave the assembled graph
    /// without `pkg -> pkg.a` while Java is not in `skipped_langs`, and the
    /// database would diverge from a full rebuild.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn java_targeted_scan_scaffolding_reaches_the_export() {
        use apg::cache::{CacheKey, FactStore, FileFragment, ScanConfigKey};
        use apg::ingest::{IngestOptions, Reuse, ingest_with_reuse};
        use apg::schema::Record;

        let dir = scratch("java-targeted-export");
        let a = "java/pkg/a/A.java".to_string();
        let b = "java/pkg/b/B.java".to_string();
        let c = "java/pkg/c/C.java".to_string();
        let cache_key = CacheKey::compute(&ScanConfigKey::default());

        // The TRUE new tree: the full-rebuild reference AND the source of the
        // unchanged files' cached per-file units.
        let reference = java_pkg_tree(&a, &b, &c);
        let mut store = FactStore::at(dir.join("facts"));
        for (abs, rel, oid) in [
            (a.as_str(), "java/pkg/a/A.java", "oid-a"),
            (c.as_str(), "java/pkg/c/C.java", "oid-c"),
        ] {
            let frag = FileFragment::from_graph(&reference, abs, rel, oid, "java");
            store.put(&frag, "/x", &cache_key).unwrap();
        }
        store.save_index().unwrap();
        // Deliberately NO stored scaffolding: pass 2b only replays for a SKIPPED
        // language, and `skipped_langs` below is empty.

        // The stream the FIXED Java frontend emits for a targeted scan of
        // `pkg/b/B.java` ONLY: the global package hierarchy for every walked
        // package, then the target file's per-file facts.
        let scaffolding = || {
            vec![
                Record::Module { fqn: "pkg".into() },
                Record::Module {
                    fqn: "pkg.a".into(),
                },
                Record::Module {
                    fqn: "pkg.b".into(),
                },
                Record::Module {
                    fqn: "pkg.c".into(),
                },
                Record::Contains {
                    from: "pkg".into(),
                    to: "pkg.a".into(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: "pkg".into(),
                    to: "pkg.b".into(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: "pkg".into(),
                    to: "pkg.c".into(),
                    properties: NodeProperties::default(),
                },
            ]
        };
        let target_facts = || {
            vec![
                Record::LangSwitch {
                    language: "java".into(),
                },
                Record::File {
                    path: b.clone(),
                    parent: "pkg.b".into(),
                    start_line: 1,
                    end_line: 20,
                },
                Record::Struct {
                    id: "sb".into(),
                    parent: "pkg.b".into(),
                    name: "B".into(),
                    path: b.clone(),
                    start: 0,
                    end: 1,
                    start_line: 1,
                    end_line: 20,
                },
                Record::Function {
                    id: "fb".into(),
                    parent: "pkg.b.B".into(),
                    name: "f".into(),
                    params: Vec::new(),
                    file: b.clone(),
                    path: b.clone(),
                    start: 0,
                    end: 1,
                    start_line: 2,
                    end_line: 10,
                },
                Record::Contains {
                    from: "sb".into(),
                    to: "fb".into(),
                    properties: NodeProperties::default(),
                },
            ]
        };
        let scan_meta = || Record::ScanMeta {
            git_sha: Some("newsha".into()),
            git_clean: Some(true),
            content_key: Some("newkey".into()),
            scanned_at: "2026-01-02T00:00:00Z".into(),
        };

        // The spawned-language reuse: the unchanged Java FILES are spliced from
        // the cache, but Java is NOT in `skipped_langs` (it was spawned), so the
        // store's scaffolding is never replayed.
        let reuse = Reuse {
            store: &store,
            cache_key: &cache_key,
            files: vec![
                (
                    "java/pkg/a/A.java".to_string(),
                    "java".to_string(),
                    "oid-a".to_string(),
                ),
                (
                    "java/pkg/c/C.java".to_string(),
                    "java".to_string(),
                    "oid-c".to_string(),
                ),
            ],
            reader_root: "/x".to_string(),
            skipped_langs: BTreeSet::new(),
        };
        assert!(
            reuse.skipped_langs.is_empty(),
            "Java is spawned, not skipped: pass 2b must replay nothing"
        );

        let opts = IngestOptions {
            blacklist: &[],
            language: "java",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let mut fixed: Vec<Record> = vec![scan_meta()];
        fixed.extend(scaffolding());
        fixed.extend(target_facts());
        let (assembled, _) = ingest_with_reuse(fixed, &opts, Some(&reuse), None);

        let assembled_path = dir.join("assembled.lbug");
        let reference_path = dir.join("reference.lbug");
        build_db(&assembled_path, &assembled);
        build_db(&reference_path, &reference);
        let assembled_snap = published_snapshot(&assembled_path);
        let reference_snap = published_snapshot(&reference_path);

        // The scaffolding is in the database itself...
        assert!(
            assembled_snap.contains("Module:java.pkg.a:"),
            "the database must carry the unchanged package's module row"
        );
        assert!(
            assembled_snap.contains("Contains:java.pkg->java.pkg.a"),
            "the database must carry the spawned stream's java.pkg -> java.pkg.a scaffolding:\n{assembled_snap:?}"
        );
        // ...and the whole database equals a full rebuild's.
        assert_eq!(
            assembled_snap, reference_snap,
            "a spawned targeted Java scan must build a full rebuild's database"
        );
        assert_eq!(
            table_counts(&assembled_path),
            table_counts(&reference_path),
            "every table's row count must equal a full rebuild"
        );

        // Sensitivity / non-blindness: re-assemble the stream the PRE-FIX
        // scanner emitted — the target package's hierarchy only. `skipped_langs`
        // is STILL empty (Java is spawned), so nothing can recover the missing
        // hierarchy: the database lacks the `pkg -> pkg.a` edge even though
        // `pkg.a` itself survives as the reused file's cached direct-parent
        // module, and it diverges from the full rebuild. The hierarchy EDGE —
        // not the module row — is the discriminating assertion above.
        let mut pre_fix: Vec<Record> = vec![scan_meta()];
        pre_fix.push(Record::Module { fqn: "pkg".into() });
        pre_fix.push(Record::Module {
            fqn: "pkg.b".into(),
        });
        pre_fix.push(Record::Contains {
            from: "pkg".into(),
            to: "pkg.b".into(),
            properties: NodeProperties::default(),
        });
        pre_fix.extend(target_facts());
        let (before_fix, _) = ingest_with_reuse(pre_fix, &opts, Some(&reuse), None);
        let before_path = dir.join("before-fix.lbug");
        build_db(&before_path, &before_fix);
        let before_snap = published_snapshot(&before_path);
        assert!(
            before_snap.contains("Module:java.pkg.a:"),
            "the reused file's cached direct-parent module survives even pre-fix"
        );
        assert!(
            !before_snap.contains("Contains:java.pkg->java.pkg.a"),
            "the pre-fix stream cannot carry java.pkg -> java.pkg.a:\n{before_snap:?}"
        );
        assert_ne!(
            before_snap, reference_snap,
            "the pre-fix stream's database must diverge from a full rebuild"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A removed file named only by `removed_fqns` (not by a target path) is
    /// still detached — the subtraction half of the full-universe seam.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn removed_fqns_are_detached_even_outside_the_target_paths() {
        let mut fixture = SeedFixture::new("removed-fqns");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();
        let c = "/x/c.go".to_string();
        build_db(&prev_path, &previous_graph(&a, &b, &c));
        fixture.start();

        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };
        let assembled = assembled_graph(&a, &b);
        let targets: BTreeSet<String> = [a.clone()].into_iter().collect();
        let removed: BTreeSet<String> = ["m.C.q".to_string()].into_iter().collect();
        seeded
            .apply(&SpliceDelta {
                graph: &assembled,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: None,
                    git_clean: None,
                    content_key: None,
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();

        let snap = code_snapshot(&seeded.db);
        assert!(
            !snap.contains("Function:m.C.q:"),
            "an FQN named by removed_fqns must be detached: {snap:?}"
        );
        // An empty git state writes empty strings, exactly as the full load does.
        assert!(
            snap.contains("Scan:scan/HEAD||||2026-01-02T00:00:00Z"),
            "a non-git scan's Scan row is all-empty but scanned_at: {snap:?}"
        );
        let temp = seeded.temp_path.clone();
        drop(seeded);
        std::fs::remove_file(&temp).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Atomic publish (phase-03 task-3)
    // -----------------------------------------------------------------------

    /// The publish contract is the database swap alone: the happy path flips
    /// `db.lbug` to the spliced graph, answers the spliced snapshot, and leaves
    /// no temp/backup/WAL debris. The early-failure and rollback arms retired
    /// with the export; only the database swap is asserted.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn publish_swaps_the_database_and_leaves_no_debris() {
        let mut fixture = SeedFixture::new("publish-ok");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();
        let c = "/x/c.go".to_string();
        build_db(&prev_path, &previous_graph(&a, &b, &c));
        fixture.start();

        // The happy path: the database flips to the spliced graph.
        let (seeded, _) = seed_and_splice(&prev_path, &a, &b, &c);
        publish(seeded).unwrap();

        let snap = published_snapshot(&prev_path);
        assert!(
            snap.contains("Function:m.A.h:"),
            "the added unit is present: {snap:?}"
        );
        assert!(
            snap.contains("Function:m.A.f:"),
            "the changed unit persists: {snap:?}"
        );
        assert!(
            !snap.contains("Function:m.C.q:"),
            "the removed unit is gone: {snap:?}"
        );

        let db_dir = prev_path.parent().unwrap();
        assert!(
            transient_entries(db_dir).is_empty(),
            "no temp/backup debris: {:?}",
            transient_entries(db_dir)
        );
        assert!(
            !db_dir.join("db.lbug.wal").exists() && !db_dir.join("db.lbug.shm").exists(),
            "the closed DB must have no WAL/shm sidecar"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Enumerated equivalence oracle (phase-03 task-8)
    // -----------------------------------------------------------------------

    /// `domain.constraint.db-splice-equivalence`, enumerated, with the authored
    /// and transient tiers populated: the seed's authored identity is read from
    /// the DATABASE (`PreviousScan`'s capture), the previous DB and the
    /// assembled graph carry the SAME Stakeholder/Requirement/PlanPhase/Task/
    /// Note rows and the `Requires`/`Contains`/`Details` edges they
    /// author, and the spliced DB's reused tables agree with a full rebuild of
    /// the same assembled graph on EVERY authored, transient and code table —
    /// so the seed path's database read leaves no table behind.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn spliced_and_full_rebuild_agree_on_every_table_count() {
        let mut fixture = SeedFixture::new("counts");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();
        let c = "/x/c.go".to_string();

        // The same authored/transient rows on both sides: a Stakeholder and a
        // Requirement joined by `requires`, a PlanPhase ⊃ Task `Contains`
        // chain, and a Note whose `details` edge names real code.
        let authored_rows = |g: &mut Graph| {
            g.nodes.insert(
                "requirements.stakeholder.alice".into(),
                Node {
                    kind: NodeKind::Stakeholder,
                    name: Some("Alice".into()),
                    body: Some("the stakeholder".into()),
                    ..Node::default()
                },
            );
            g.nodes.insert(
                "requirements.requirement.req".into(),
                Node {
                    kind: NodeKind::Requirement,
                    title: Some("the requirement".into()),
                    body: Some("the requirement body".into()),
                    feature: Some("the feature".into()),
                    ..Node::default()
                },
            );
            g.requires.insert((
                "requirements.stakeholder.alice".into(),
                "requirements.requirement.req".into(),
            ));

            g.nodes.insert(
                "plans.plan.demo.phase-01".into(),
                Node {
                    kind: NodeKind::PlanPhase,
                    number: Some(1),
                    title: Some("Phase one".into()),
                    deliverable: Some("the deliverable".into()),
                    status: Some("pending".into()),
                    ..Node::default()
                },
            );
            g.nodes.insert(
                "plans.plan.demo.phase-01.task-1".into(),
                Node {
                    kind: NodeKind::Task,
                    title: Some("Task one".into()),
                    status: Some("pending".into()),
                    ..Node::default()
                },
            );
            g.contains.insert((
                "plans.plan.demo.phase-01".into(),
                "plans.plan.demo.phase-01.task-1".into(),
            ));

            g.nodes.insert(
                "implementation.note.n1".into(),
                Node {
                    kind: NodeKind::Note,
                    body: Some("the note body".into()),
                    sub_kind: Some("design".into()),
                    ..Node::default()
                },
            );
            g.details
                .insert(("implementation.note.n1".into(), "m.A.f".into()));
        };

        let mut prev = previous_graph(&a, &b, &c);
        let mut assembled = assembled_graph(&a, &b);
        authored_rows(&mut prev);
        authored_rows(&mut assembled);

        build_db(&prev_path, &prev);
        fixture.start();

        // The seed's own account of its authored rows is READ FROM THE DATABASE
        // and must equal the assembled graph's authored/transient identity —
        // otherwise `seed` would be ineligible (full load) by construction.
        let seed_authored = seed_authored_identity(&prev_path).unwrap();
        let assembled_authored = assembled_authored_identity(&assembled);
        assert_eq!(
            seed_authored, assembled_authored,
            "the seed DB's authored identity must equal the assembled graph's"
        );

        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };
        let targets: BTreeSet<String> = [a.clone(), c.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        seeded
            .apply(&SpliceDelta {
                graph: &assembled,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();
        publish(seeded).unwrap();

        // The full-rebuild reference: the same assembled graph, loaded whole.
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &assembled);

        let spliced_counts = table_counts(&prev_path);
        let expected_counts = table_counts(&expected_path);
        assert_eq!(
            spliced_counts, expected_counts,
            "every table's row count must equal a full rebuild"
        );
        // Prove the authored/transient half is NON-VACUOUS: the seed path must
        // reuse these populated tables, or the whole-map equality above says
        // nothing about them.
        for label in ["Stakeholder", "Requirement", "PlanPhase", "Task", "Note"] {
            assert!(
                spliced_counts.get(label).is_some_and(|&n| n > 0),
                "the oracle must enumerate the populated {label} node table: {spliced_counts:?}"
            );
        }
        for table in ["Requires", "Contains", "Details"] {
            assert!(
                spliced_counts.get(table).is_some_and(|&n| n > 0),
                "the oracle must enumerate the populated {table} rel table: {spliced_counts:?}"
            );
        }
        // Prove the enumeration is COMPLETE: every code label and every code
        // rel table the oracle compares is actually in the map (a missing
        // table would otherwise make the equality above vacuous).
        for label in ["Module", "File", "Struct", "Function", "UnresolvedTarget"] {
            assert!(
                spliced_counts.contains_key(label),
                "the oracle must enumerate the {label} node table: {spliced_counts:?}"
            );
        }
        for table in [
            "Contains",
            "Calls",
            "Uses",
            "UnresolvedCall",
            "UnresolvedUse",
        ] {
            assert!(
                spliced_counts.contains_key(table),
                "the oracle must enumerate the {table} rel table: {spliced_counts:?}"
            );
            assert_eq!(
                spliced_counts.get(table),
                expected_counts.get(table),
                "{table} row count must equal a full rebuild"
            );
        }

        // UnresolvedTarget by FQN WITH category, and the folded per-category
        // counts.
        let spliced_unres = unresolved_rows(&prev_path);
        let expected_unres = unresolved_rows(&expected_path);
        assert_eq!(
            spliced_unres, expected_unres,
            "the unresolved set by (fqn, category) must equal a full rebuild"
        );
        assert_eq!(
            category_counts(&spliced_unres),
            category_counts(&expected_unres),
            "the per-category unresolved counts must equal a full rebuild"
        );

        // And the Scan row.
        assert_eq!(
            scan_row_of(&prev_path),
            scan_row_of(&expected_path),
            "the Scan row must equal a full rebuild's"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The splice applies its delta in a BOUNDED number of DML statements that
    /// does NOT grow with the delta's node/edge count, while equivalence to a
    /// full rebuild is NOT weakened. A per-row implementation would issue one
    /// statement per node and per edge (~82 298 on the jgrapht scenario), so it
    /// fails the bound; the batched implementation reports a small constant, and
    /// the enumerated splice equivalence + rollback oracles stay green beside it.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn batched_dml_statement_count_is_bounded_and_size_independent() {
        // A small delta and a 4x-larger delta of the SAME shape: the batched
        // statement count is a function of the label/rel-pair set, not of the
        // row count.
        const BOUND: u64 = 64;
        let small = wide_splice(400);
        let large = wide_splice(1600);

        // (a) the falsifiable batching claim.
        for out in [&small, &large] {
            assert!(
                out.report.dml_statements <= BOUND,
                "the batched DML must stay within {BOUND} statements: {:?}",
                out.report
            );
            assert!(
                out.report.nodes_upserted + out.report.edges_merged >= 400,
                "the fixture must really exercise a wide delta: {:?}",
                out.report
            );
        }
        assert_eq!(
            small.report.dml_statements, large.report.dml_statements,
            "the statement count must not grow with the delta's row count: small={:?} large={:?}",
            small.report, large.report
        );
        assert!(
            large.report.nodes_upserted > small.report.nodes_upserted
                && large.report.edges_merged > small.report.edges_merged,
            "the large delta must actually carry more rows — otherwise the \
             equality above is vacuous: small={:?} large={:?}",
            small.report,
            large.report
        );

        // (b) equivalence is NOT weakened: the enumerated oracle runs beside
        // the count assertion — per-label/per-rel-type counts, the
        // UnresolvedTarget set by FQN WITH category, the refreshed Scan row,
        // and the published DB's full code snapshot (every node/rel) all
        // equal a full rebuild of the same assembled graph.
        for out in [&small, &large] {
            assert_eq!(
                out.spliced_counts, out.expected_counts,
                "every table's row count must equal a full rebuild"
            );
            assert_eq!(
                out.spliced_unres, out.expected_unres,
                "the unresolved set by (fqn, category) must equal a full rebuild"
            );
            assert_eq!(
                out.spliced_scan, out.expected_scan,
                "the refreshed Scan row must equal a full rebuild's"
            );
            assert_eq!(
                out.spliced_snapshot, out.expected_snapshot,
                "the full code snapshot (nodes + rels + Scan) must equal a full rebuild"
            );
            assert!(
                out.report.nodes_deleted > 0
                    && out.report.edges_deleted > 0
                    && out.report.unresolved_gc > 0,
                "the delta must exercise the delete + UnresolvedTarget-GC paths: {:?}",
                out.report
            );
        }

        // (c) the seed stays abandonable: `discard` removed the temp copy and
        // left the previous `db.lbug` byte-identical (the full-load fallback
        // path of task-4/task-1).
        assert!(
            small.previous_bytes_preserved && large.previous_bytes_preserved,
            "discard must leave the previous db.lbug byte-identical"
        );
    }

    /// The incoming-edge invariant. A body-only change to a
    /// widely-referenced unit whose CALLERS ARE NOT re-emitted must keep every
    /// incoming Calls/Uses edge from those callers (the persisting FQN is
    /// UPSERTed, never DETACH DELETEd); a removed FQN disappears and leaves no
    /// dangling edge; and the per-rel-type counts still equal a full rebuild,
    /// so nothing a rebuild keeps was lost.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn persisting_fqn_is_upserted_and_incoming_edges_survive() {
        let mut fixture = SeedFixture::new("incoming");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();
        let c = "/x/c.go".to_string();
        build_db(&prev_path, &previous_graph(&a, &b, &c));
        fixture.start();

        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };
        // `assembled_graph(a, b)` is the body-only change to `a.go` (plus a new
        // `m.A.h`); `b.go`'s caller `m.B.g` is a cached, NON-re-emitted unit and
        // `c.go` is removed. The delete scope is exactly the changed + removed
        // files.
        let assembled = assembled_graph(&a, &b);
        let targets: BTreeSet<String> = [a.clone(), c.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        let report = seeded
            .apply(&SpliceDelta {
                graph: &assembled,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();

        let conn = seeded.conn().unwrap();
        let (names, rows) = query_rows(
            &conn,
            "MATCH (x:Function)-[:Calls]->(y:Function) RETURN x.fqn AS x, y.fqn AS y",
        )
        .unwrap();
        let xi = column_index(&names, "x").unwrap();
        let yi = column_index(&names, "y").unwrap();
        let calls: BTreeSet<String> = rows
            .iter()
            .map(|r| format!("{}->{}", cell(r, xi), cell(r, yi)))
            .collect();
        let (names, rows) = query_rows(
            &conn,
            "MATCH (x:Function)-[:Uses]->(y:Struct) RETURN x.fqn AS x, y.fqn AS y",
        )
        .unwrap();
        let xi = column_index(&names, "x").unwrap();
        let yi = column_index(&names, "y").unwrap();
        let uses: BTreeSet<String> = rows
            .iter()
            .map(|r| format!("{}->{}", cell(r, xi), cell(r, yi)))
            .collect();
        drop(conn);

        assert!(
            calls.contains("m.B.g->m.A.f"),
            "a caller OUTSIDE the delete scope must keep its incoming edge to the \
             upserted FQN: {calls:?}"
        );
        assert!(
            uses.contains("m.A.f->m.A"),
            "the re-emitted unit's own Uses edge must survive: {uses:?}"
        );
        // The persisting `m.A.f` was UPSERTed in place, never detached: exactly
        // one row remains.
        let snap = code_snapshot(&seeded.db);
        assert_eq!(
            snap.iter()
                .filter(|s| s.starts_with("Function:m.A.f:"))
                .count(),
            1,
            "the persisting FQN must be a single upserted row: {snap:?}"
        );
        // The removed FQN disappeared: no node row and no rel naming it (the
        // graph stays a closure — no dangling edge).
        assert!(
            !snap.iter().any(|s| s.contains("m.C")),
            "the removed unit/module and every rel naming them must be gone: {snap:?}"
        );
        assert_eq!(
            report.nodes_deleted, 3,
            "exactly the removed file's nodes are deleted: {report:?}"
        );

        // Per-rel-type counts (and every other table) still equal a full
        // rebuild — the surviving incoming edge is part of that equality.
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &assembled);
        assert_eq!(
            table_counts(&seeded.temp_path),
            table_counts(&expected_path),
            "counts must equal a full rebuild after the upsert+delete"
        );

        let temp = seeded.temp_path.clone();
        drop(seeded);
        std::fs::remove_file(&temp).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The UnresolvedTarget SHARED lifecycle: a target still referenced by an
    /// unchanged, NON-re-emitted unit survives a re-emitted unit's edge
    /// deletion; a target whose only referrer changed (and dropped the
    /// reference) is GC'd; and a delta-first-referenced target is inserted with
    /// its category exactly once (dedup by FQN). The per-category counts equal a
    /// full rebuild.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn unresolved_target_lifecycle_survives_gc_and_dedup() {
        let mut fixture = SeedFixture::new("unresolved-life");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();

        let module = || Node {
            kind: NodeKind::Module,
            ..Node::default()
        };
        let target = |cat: &str| Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some(cat.to_string()),
            ..Node::default()
        };

        // prev: a.go's `m.A.f` references `ext.Gone`; b.go's `m.B.g`
        // references `ext.Keep`.
        let mut prev = Graph::default();
        prev.nodes.insert("m".into(), module());
        prev.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 80));
        prev.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        prev.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 20));
        prev.nodes
            .insert("m.B.g".into(), located(NodeKind::Function, &b, 2, 30));
        prev.nodes.insert("ext.Gone".into(), target("external"));
        prev.nodes.insert("ext.Keep".into(), target("stdlib"));
        prev.contains.insert(("m".into(), a.clone()));
        prev.contains.insert(("m".into(), b.clone()));
        prev.contains.insert((a.clone(), "m.A.f".into()));
        prev.contains.insert((b.clone(), "m.B.g".into()));
        prev.unresolved_calls
            .insert(("m.A.f".into(), "ext.Gone".into(), String::new()));
        prev.unresolved_calls
            .insert(("m.B.g".into(), "ext.Keep".into(), String::new()));
        prev.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
        );
        build_db(&prev_path, &prev);
        fixture.start();

        // assembled: only a.go is re-emitted (targets = {a}); `m.A.f` now
        // references the delta-first `ext.Brand`; b.go is a cached unit, so
        // `m.B.g` keeps `ext.Keep`.
        let mut new = Graph::default();
        new.nodes.insert("m".into(), module());
        new.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 90));
        new.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        new.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 22));
        new.nodes
            .insert("m.B.g".into(), located(NodeKind::Function, &b, 2, 30));
        new.nodes.insert("ext.Brand".into(), target("stdlib"));
        new.nodes.insert("ext.Keep".into(), target("stdlib"));
        new.contains.insert(("m".into(), a.clone()));
        new.contains.insert(("m".into(), b.clone()));
        new.contains.insert((a.clone(), "m.A.f".into()));
        new.contains.insert((b.clone(), "m.B.g".into()));
        new.unresolved_calls
            .insert(("m.A.f".into(), "ext.Brand".into(), String::new()));
        new.unresolved_calls
            .insert(("m.B.g".into(), "ext.Keep".into(), String::new()));
        new.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };
        let targets: BTreeSet<String> = [a.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        let report = seeded
            .apply(&SpliceDelta {
                graph: &new,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();

        let rows = unresolved_rows(&seeded.temp_path);
        // (1) The target of the non-re-emitted unit SURVIVES.
        assert!(
            rows.contains(&("ext.Keep".to_string(), "stdlib".to_string())),
            "a target of an unchanged, non-re-emitted unit must survive: {rows:?}"
        );
        // (2) The target whose only referrer was re-emitted and dropped the
        // reference is GC'd.
        assert!(
            !rows.iter().any(|(f, _)| f == "ext.Gone"),
            "a target whose only referrer changed must be GC'd: {rows:?}"
        );
        assert_eq!(
            report.unresolved_gc, 1,
            "exactly one target GC'd: {report:?}"
        );
        // (3) The delta-first target is inserted exactly ONCE, carrying its
        // category (dedup by FQN).
        let brand: Vec<&(String, String)> = rows.iter().filter(|(f, _)| f == "ext.Brand").collect();
        assert_eq!(
            brand.len(),
            1,
            "a delta-first-referenced target must be exactly one row: {rows:?}"
        );
        assert_eq!(
            brand[0].1, "stdlib",
            "the inserted UnresolvedTarget row keeps its category"
        );

        // Per-category counts equal a full rebuild.
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &new);
        assert_eq!(
            category_counts(&rows),
            category_counts(&unresolved_rows(&expected_path)),
            "per-category unresolved counts must equal a full rebuild"
        );

        let temp = seeded.temp_path.clone();
        drop(seeded);
        std::fs::remove_file(&temp).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The DATABASE leg: the published `db.lbug` equals a full rebuild's (both
    /// are the same assembled graph loaded whole), and its single `Scan` row
    /// records the delta's `ScanRow`.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn published_database_equals_a_full_rebuild() {
        let mut fixture = SeedFixture::new("export-roundtrip");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();
        let c = "/x/c.go".to_string();
        build_db(&prev_path, &previous_graph(&a, &b, &c));
        fixture.start();

        let (seeded, assembled) = seed_and_splice(&prev_path, &a, &b, &c);
        publish(seeded).unwrap();

        // The full-rebuild reference: the same assembled graph, loaded whole.
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &assembled);
        assert_eq!(
            table_counts(&prev_path),
            table_counts(&expected_path),
            "the published database must equal a full rebuild's table counts"
        );
        let published = published_snapshot(&prev_path);
        assert_eq!(
            published,
            published_snapshot(&expected_path),
            "the published database must equal a full rebuild's rows"
        );

        // The single Scan row records the delta's ScanRow.
        assert!(
            published.contains("Scan:scan/HEAD|newsha|true|newkey|2026-01-02T00:00:00Z"),
            "the published DB's Scan row must record the delta's ScanRow: {published:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An ADD is the mirror of a removal. A scan that adds a NEW FILE to an
    /// existing package AND a NEW PACKAGE (a Module absent from the seed) must
    /// land exactly what a full rebuild lands. Gating the module re-decide on
    /// the SEED subtree (`reached`) would leave a module absent from the seed
    /// uninserted and silently skip the `Contains` edges a SEEDED module authors
    /// to the added children (`Module -> File`, `Module -> Module`) — the
    /// spliced DB would then miss a `Module` row and `Contains` rels a full
    /// rebuild keeps (`domain.constraint.db-splice-equivalence`).
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn added_file_and_new_package_land_like_a_full_rebuild() {
        let mut fixture = SeedFixture::new("add-file-module");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let d = "/x/d.go".to_string();
        let e = "/x/n/e.go".to_string();

        let module = || Node {
            kind: NodeKind::Module,
            ..Node::default()
        };

        // prev: module `m` owning `a.go` (struct `m.A`, func `m.A.f`).
        let mut prev = Graph::default();
        prev.nodes.insert("m".into(), module());
        prev.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 20));
        prev.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 20));
        prev.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 10));
        prev.contains.insert(("m".into(), a.clone()));
        prev.contains.insert((a.clone(), "m.A".into()));
        prev.contains.insert((a.clone(), "m.A.f".into()));
        prev.contains.insert(("m.A".into(), "m.A.f".into()));
        prev.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
        );
        build_db(&prev_path, &prev);
        fixture.start();

        // assembled: the WHOLE new tree — `m` gains `d.go`, plus a NEW package
        // `m.N` holding `n/e.go`.
        let mut new = Graph::default();
        new.nodes.insert("m".into(), module());
        new.nodes.insert("m.N".into(), module());
        new.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 20));
        new.nodes
            .insert(d.clone(), located(NodeKind::File, &d, 1, 20));
        new.nodes
            .insert(e.clone(), located(NodeKind::File, &e, 1, 20));
        new.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 20));
        new.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 10));
        new.nodes
            .insert("m.D".into(), located(NodeKind::Struct, &d, 1, 20));
        new.nodes
            .insert("m.D.d".into(), located(NodeKind::Function, &d, 2, 10));
        new.nodes
            .insert("m.N.E".into(), located(NodeKind::Struct, &e, 1, 20));
        new.nodes
            .insert("m.N.E.e".into(), located(NodeKind::Function, &e, 2, 10));
        new.contains.insert(("m".into(), a.clone()));
        new.contains.insert(("m".into(), d.clone()));
        new.contains.insert(("m".into(), "m.N".into()));
        new.contains.insert(("m.N".into(), e.clone()));
        new.contains.insert((a.clone(), "m.A".into()));
        new.contains.insert((a.clone(), "m.A.f".into()));
        new.contains.insert(("m.A".into(), "m.A.f".into()));
        new.contains.insert((d.clone(), "m.D".into()));
        new.contains.insert((d.clone(), "m.D.d".into()));
        new.contains.insert(("m.D".into(), "m.D.d".into()));
        new.contains.insert((e.clone(), "m.N.E".into()));
        new.contains.insert((e.clone(), "m.N.E.e".into()));
        new.contains.insert(("m.N.E".into(), "m.N.E.e".into()));
        new.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };
        // The delta's re-emission target set: exactly the TWO added files.
        let targets: BTreeSet<String> = [d.clone(), e.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        seeded
            .apply(&SpliceDelta {
                graph: &new,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();

        // The full-rebuild reference: the same assembled graph, loaded whole.
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &new);

        // Per-table counts: per-label NODE counts AND per-rel-type COUNTS,
        // with the Module node table and the Contains rel table named.
        let spliced_counts = table_counts(&seeded.temp_path);
        let expected_counts = table_counts(&expected_path);
        assert_eq!(
            spliced_counts, expected_counts,
            "every table's count must equal a full rebuild"
        );
        assert_eq!(
            spliced_counts.get("Module"),
            expected_counts.get("Module"),
            "the Module node count must equal a full rebuild's"
        );
        assert_eq!(
            spliced_counts.get("Module"),
            Some(&2),
            "both packages (the seeded `m` and the NEW `m.N`) must be present"
        );
        assert_eq!(
            spliced_counts.get("Contains"),
            expected_counts.get("Contains"),
            "the Contains rel count must equal a full rebuild's"
        );

        // The full structural set oracle (the Module set included).
        let spliced = code_snapshot(&seeded.db);
        let expected = {
            let db = Database::new(&expected_path, fixture_db_config().read_only(true)).unwrap();
            let snap = code_snapshot(&db);
            drop(db);
            snap
        };
        assert_eq!(
            spliced, expected,
            "a spliced DB must answer a full rebuild's node/edge/Scan sets"
        );
        for needle in [
            "Module:m.N:",
            "Contains:m->/x/d.go",
            "Contains:m->m.N",
            "Contains:m.N->/x/n/e.go",
        ] {
            assert!(
                spliced.contains(needle),
                "the added file/package must land: `{needle}` missing from {spliced:?}"
            );
        }

        let temp = seeded.temp_path.clone();
        drop(seeded);
        std::fs::remove_file(&temp).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A spliced incremental scan carries
    /// exactly the tier-4 `Agent` row set a full rebuild produces — a persisting
    /// definition re-emitted with a changed span, a removed definition gone, and
    /// a new definition added — in the database's `Agent` table.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn spliced_scan_carries_the_agent_node_set_of_a_full_rebuild() {
        let mut fixture = SeedFixture::new("agent-set");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let alpha = ".opencode/agents/alpha.md".to_string();
        let beta = ".opencode/agents/beta.md".to_string();
        let gamma = ".opencode/agents/gamma.md".to_string();

        build_db(&prev_path, &agent_previous());
        fixture.start();
        let seeded = seed_or_panic(&prev_path);
        let assembled = agent_assembled();
        // The tree's exact Agent set: alpha carries its re-emitted span, gamma
        // is the new definition, beta is gone.
        let expected_agents: BTreeSet<(String, String, u64, u64, String)> = BTreeSet::from([
            ("agent.alpha".into(), alpha.clone(), 1, 14, "docs".into()),
            ("agent.gamma".into(), gamma.clone(), 1, 8, "docs".into()),
        ]);

        // The incremental scan's target set: the changed definition, the
        // removed one, and the added one.
        let targets: BTreeSet<String> = [alpha, beta, gamma].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        let report = seeded
            .apply(&SpliceDelta {
                graph: &assembled,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();
        publish(seeded).unwrap();

        // The full-rebuild reference: the same assembled graph loaded whole.
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &assembled);

        // DB half: the removed definition's File and Agent rows disappear, and
        // the spliced `Agent` rows are exactly a full rebuild's set.
        assert_eq!(
            report.nodes_deleted, 2,
            "beta.md and agent.beta disappear: {report:?}"
        );
        let spliced_agents = agent_rows(&prev_path);
        assert_eq!(
            spliced_agents, expected_agents,
            "the spliced DB's Agent rows must be exactly the tree's"
        );
        assert_eq!(
            spliced_agents,
            agent_rows(&expected_path),
            "a spliced DB must carry a full rebuild's Agent rows"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The realization matrix
    /// for a ROOT crate and a NESTED non-root cargo package. A planned `File`,
    /// `Struct` and `Function` each declared at its own FQN must be REALIZED by
    /// the next incremental scan — the
    /// seeded placeholder replaced by the scanned declaration: `status` cleared,
    /// the location filled, and the FQN kept. The location-less planned `Module`
    /// (SPEC §4) realizes through the seed-row heal: the assembled graph holds
    /// the real declaration and the heal upserts the seed row, so it too clears
    /// its status — while a
    /// planned Module with NO code keeps its row and `planned` status verbatim
    /// under the exclusion gate
    /// (`requirements.requirement.still-planned-node-keeps-node-and-edges`).
    ///
    /// The nested package sits at `src/agentlib` with cargo PACKAGE name
    /// `agentfrontend`, so its Module/Struct/Function FQNs are
    /// `rust.agentfrontend…` (package name over directory) and its File keeps
    /// the repo-relative `src/agentlib/src/lib.rs` — all four realize beside
    /// the root crate's four rows, which stay at their root-crate FQNs.
    ///
    /// The branch DB is seeded with all eight `status: planned` placeholders
    /// first: authoring a plan against the branch's live DB projects its
    /// `Record::PlannedNode` declarations into the DB as `planned` code rows
    /// (`artifacts::write_jsonl_and_reingest`, read-your-writes), which is the
    /// seed state the scan must realize. Landing the declarations then drives
    /// a changed-tree incremental scan: the Rust-only edit spawns only the rust
    /// frontend (the toml manifests and misc `.gitignore`/`.gitattributes`
    /// streams skipped and reused) and the re-emitted rust scope no longer
    /// covers the whole base, so the CLI delta takes the splice path instead of
    /// the whole-base full-load fallback (`[load] splice:` / `full load
    /// skipped` on stderr, never the fallback line) — the delta
    /// selection/realization seam this matrix evidence-gates.
    ///
    /// Scratch /tmp repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); a real rust-frontend build +
    /// scan is real I/O, so this is `#[ignore]`d e2e
    /// (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust frontend/db.lbug); run via cargo test-e2e"]
    fn planned_node_realizes_on_the_splice_for_every_kind() {
        use apg::testutil::{ApgCommand, Repo, wt_commit};

        const MODULE_FQN: &str = "rust.planned-splice.widget";
        const FILE_FQN: &str = "src/widget.rs";
        const STRUCT_FQN: &str = "rust.planned-splice.widget.Widget";
        const FUNCTION_FQN: &str = "rust.planned-splice.widget.compute";
        // The nested NON-ROOT package: its identity is the cargo PACKAGE name
        // (`agentfrontend`), never its directory (`agentlib`); its File keeps
        // the repo-relative path inside that package.
        const NESTED_MODULE_FQN: &str = "rust.agentfrontend";
        const NESTED_FILE_FQN: &str = "src/agentlib/src/lib.rs";
        const NESTED_STRUCT_FQN: &str = "rust.agentfrontend.Widget";
        const NESTED_FUNCTION_FQN: &str = "rust.agentfrontend.collect_definitions";

        /// One row of `fqn`'s own label in the DB, as the label's
        /// `(status, …location)` columns: `(status)` for Module,
        /// `(status, start_line, end_line)` for File, `(status, path,
        /// start_line, end_line)` for Struct/Function. `None` when the FQN is
        /// absent from that table.
        fn db_row(db_path: &Path, label: &str, fqn: &str) -> Option<Vec<String>> {
            let query = match label {
                "Module" => format!("MATCH (n:Module {{fqn: '{fqn}'}}) RETURN n.status AS status"),
                "File" => format!(
                    "MATCH (n:File {{fqn: '{fqn}'}}) RETURN n.status AS status, \
                     n.start_line AS sl, n.end_line AS el"
                ),
                _ => format!(
                    "MATCH (n:{label} {{fqn: '{fqn}'}}) RETURN n.status AS status, \
                     n.path AS path, n.start_line AS sl, n.end_line AS el"
                ),
            };
            let db = Database::new(db_path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (_, rows) = query_rows(&conn, &query).unwrap();
            let row = rows.into_iter().next();
            drop(conn);
            drop(db);
            row
        }

        let repo = Repo::new("p1-splice-planned");
        // The isolated HOME lives outside the scanned repo (cargo's caches).
        let home = repo
            .root
            .parent()
            .unwrap()
            .join(format!("apg-p1-splice-planned-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A ROOT cargo crate. `Cargo.lock`/`target` stay ignored so the tree
        // remains clean for `project start`'s clean-default gate.
        repo.write(
            ".gitignore",
            "Cargo.lock\n/target\n**/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        );
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"planned-splice\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.write("src/lib.rs", "pub fn placeholder() -> i32 { 0 }\n");
        // A nested NON-ROOT package. Its `lib.rs` is ABSENT until the
        // declarations land, so its Module, File, Struct and Function are all
        // planned deltas realized by the same splice.
        repo.write(
            "src/agentlib/Cargo.toml",
            "[package]\nname = \"agentfrontend\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.commit_all("init source");

        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = ApgCommand::new(args).cwd(dir).env("HOME", &home_s).output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
        repo.strip_fixture_config();
        run(&repo.root, &["init", "."]);
        repo.commit_all("apg init");
        // Main's full scan: the branch DB is seeded from it on `project start`.
        let main_scan = run(&repo.root, &["scan", "."]);
        assert!(
            String::from_utf8_lossy(&main_scan.stderr)
                .contains("[load] writing parquet load files"),
            "main's cold scan must full-load"
        );
        seed_start_item(&repo.root, "demo");
        run(&repo.root, &["project", "start", "demo"]);
        let wt = repo.root.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");

        // The eight planned nodes are absent from the scanned graph, so a plan
        // of the delta may declare them; authoring projects them into the
        // branch DB as `planned` code rows (the seed state the splice must
        // realize).
        for (kind, fqn, name) in [
            ("module", MODULE_FQN, "widget"),
            ("file", FILE_FQN, "widget.rs"),
            ("struct", STRUCT_FQN, "Widget"),
            ("function", FUNCTION_FQN, "compute"),
            ("module", NESTED_MODULE_FQN, "agentfrontend"),
            ("file", NESTED_FILE_FQN, "lib.rs"),
            ("struct", NESTED_STRUCT_FQN, "Widget"),
            ("function", NESTED_FUNCTION_FQN, "collect_definitions"),
        ] {
            run(
                &wt,
                &["plan", "planned", "add", "demo", kind, fqn, "--name", name],
            );
        }

        let db_path = wt.join("apg").join(".trans").join("db.lbug");
        let mut evidence = Vec::new();
        let mut failures = Vec::new();

        // Pre-scan: every kind is a `planned`, location-less placeholder in the
        // seeded DB — the state the scan must realize.
        for (kind, fqn) in [
            ("Module", MODULE_FQN),
            ("File", FILE_FQN),
            ("Struct", STRUCT_FQN),
            ("Function", FUNCTION_FQN),
            ("Module", NESTED_MODULE_FQN),
            ("File", NESTED_FILE_FQN),
            ("Struct", NESTED_STRUCT_FQN),
            ("Function", NESTED_FUNCTION_FQN),
        ] {
            let row = db_row(&db_path, kind, fqn);
            let status = row.as_ref().map(|r| cell(r, 0)).unwrap_or_default();
            evidence.push(format!("{kind} `{fqn}` pre-scan: status={status:?}"));
            match row {
                None => failures.push(format!(
                    "{kind} `{fqn}`: absent from the seeded DB — no planned placeholder to realize"
                )),
                Some(_) if status != "planned" => failures.push(format!(
                    "{kind} `{fqn}`: seeded status {status:?}, want `planned`"
                )),
                Some(_) => {}
            }
        }
        assert!(
            failures.is_empty(),
            "the seeded DB must carry every planned placeholder:\n{}\nfailures:\n{}",
            evidence.join("\n"),
            failures.join("\n")
        );

        // The real declarations land at the planned FQNs in a new module/file.
        std::fs::write(
            wt.join("src/lib.rs"),
            "pub mod widget;\n\npub fn placeholder() -> i32 { 0 }\n",
        )
        .unwrap();
        std::fs::write(
            wt.join("src/widget.rs"),
            "pub struct Widget {\n    pub value: i32,\n}\n\npub fn compute(value: i32) -> i32 {\n    value + 1\n}\n",
        )
        .unwrap();
        // The nested package's declarations: its `src/agentlib/src/lib.rs` is
        // the planned File, and the Module/Struct/Function recorded from it
        // carry the cargo PACKAGE name (`agentfrontend`).
        std::fs::create_dir_all(wt.join("src/agentlib/src")).unwrap();
        std::fs::write(
            wt.join(NESTED_FILE_FQN),
            "//! A nested non-root cargo package.\n\npub struct Widget {\n    pub value: i32,\n}\n\npub fn collect_definitions() -> usize {\n    0\n}\n",
        )
        .unwrap();
        wt_commit(
            &wt,
            &["src/lib.rs", "src/widget.rs", NESTED_FILE_FQN],
            "implement the planned nodes",
        );

        // The Rust-only re-scan spawns only the rust frontend (the toml
        // manifests and misc `.gitignore`/`.gitattributes` skipped and reused)
        // and the re-emitted rust scope no longer covers the whole base, so the
        // delta splices against the seeded DB.
        let rescan = run(&wt, &["scan", "."]);
        let rescan_err = String::from_utf8_lossy(&rescan.stderr).into_owned();
        assert!(
            rescan_err.contains("[scan] incremental:"),
            "the realization scan must take the incremental delta dispatch: {rescan_err}"
        );
        assert!(
            rescan_err.contains("[scan] running rust frontend")
                && !rescan_err.contains("[scan] running toml frontend")
                && !rescan_err.contains("[scan] running misc frontend"),
            "the Rust-only edit must spawn only the rust frontend; toml and misc are \
             skipped and reused: {rescan_err}"
        );
        assert!(
            rescan_err.contains("[load] splice:") && rescan_err.contains("full load skipped"),
            "the re-emitted rust scope no longer covers the whole base, so the delta must \
             splice: {rescan_err}"
        );
        assert!(
            !rescan_err.contains("[load] full-load fallback")
                && !rescan_err.contains("[load] writing parquet load files"),
            "the spliced delta must never take a full load: {rescan_err}"
        );

        // Post-splice: the DB row itself is realized — status cleared, location
        // filled, FQN kept at its own label. `want_path` is the row's own path
        // identity per kind: the repo-relative File FQN for a File, the owning
        // file for a Struct/Function, and empty for the location-less Module.
        for (kind, fqn, located, want_path) in [
            ("Module", MODULE_FQN, false, ""),
            ("File", FILE_FQN, true, FILE_FQN),
            ("Struct", STRUCT_FQN, true, FILE_FQN),
            ("Function", FUNCTION_FQN, true, FILE_FQN),
            ("Module", NESTED_MODULE_FQN, false, ""),
            ("File", NESTED_FILE_FQN, true, NESTED_FILE_FQN),
            ("Struct", NESTED_STRUCT_FQN, true, NESTED_FILE_FQN),
            ("Function", NESTED_FUNCTION_FQN, true, NESTED_FILE_FQN),
        ] {
            let Some(row) = db_row(&db_path, kind, fqn) else {
                failures.push(format!(
                    "{kind} `{fqn}`: FQN not kept — absent from the post-splice DB"
                ));
                continue;
            };
            let status = cell(&row, 0);
            let (path, sl, el) = match kind {
                "Module" => (String::new(), 0, 0),
                "File" => (
                    want_path.to_string(),
                    cell(&row, 1).parse().unwrap_or(0),
                    cell(&row, 2).parse().unwrap_or(0),
                ),
                _ => (
                    cell(&row, 1),
                    cell(&row, 2).parse().unwrap_or(0),
                    cell(&row, 3).parse().unwrap_or(0),
                ),
            };
            evidence.push(format!(
                "{kind} `{fqn}` post-splice: status={status:?} path={path:?} lines={sl}..{el}"
            ));
            // Every kind's seeded placeholder is cleared by the spliced
            // assembly: the located kinds through the path-based selection, the
            // Module through the Phase-7 seed-row heal once the assembled graph
            // holds the real declaration.
            if !status.is_empty() {
                failures.push(format!(
                    "{kind} `{fqn}`: status {status:?}, want \"\" — the spliced assembly \
                     must clear the planned placeholder"
                ));
            }
            if located {
                if sl == 0 || el < sl {
                    failures.push(format!(
                        "{kind} `{fqn}`: location not filled (start_line={sl}, end_line={el})"
                    ));
                }
                if path != want_path {
                    failures.push(format!(
                        "{kind} `{fqn}`: wrong path `{path}` (want `{want_path}`)"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "spliced planned-node realization matrix (pre-fix evidence):\n{}\nfailures:\n{}",
            evidence.join("\n"),
            failures.join("\n")
        );
        println!(
            "spliced planned-node realization matrix:\n{}",
            evidence.join("\n")
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The INCIDENT-EDGE realization matrix. Every
    /// FQN-keyed edge family incident to a planned Implementation node must
    /// still resolve at that FQN after the scan:
    ///
    /// * the per-kind task operation edge (`module_create` … `function_create`),
    /// * a renames/moves destination (the task `Target` edge),
    /// * a Component's `implemented-by` (`SpecImplementedBy`),
    /// * a Note's `details` (`Details`),
    /// * the parent `Contains` edge.
    ///
    /// One planned `Module`, `File`, `Struct` and `Function` is declared, every
    /// family is projected onto each placeholder, the declaration is landed,
    /// and the changed-tree incremental scan spawns only the rust frontend (the
    /// toml manifests, misc `.gitignore`/`.gitattributes` and the unchanged
    /// agent definition skipped and reused) and the re-emitted rust scope no
    /// longer covers the whole base, so the CLI delta takes the splice path
    /// instead of the whole-base full-load fallback (`[load] splice:` / `full
    /// load skipped` on stderr, never the fallback line). Each
    /// family is queried BOTH before the scan (the edge really was keyed on the
    /// planned FQN — so a post-splice miss is a DROP, never a fixture that
    /// never authored it) and after: every kind's node is realized (`status:
    /// planned` cleared) — the located kinds through the path-based selection,
    /// the location-less Module through the seed-row heal once the assembled
    /// graph holds the real declaration — so each family must resolve to the
    /// REAL node, never to a leftover placeholder.
    /// The kept-vs-dropped verdict is printed per family per kind; a dropping
    /// family fails with the whole matrix in the panic message, so the
    /// filter_task_ops / finalize_graph seam decides what to fix from evidence
    /// rather than suspicion.
    ///
    /// The transient plan rows are authored through the candidate binary's
    /// `apg plan phase|task|planned add` surface (which projects them into the
    /// branch DB exactly as
    /// an agent authoring the plan would); the durable Component/Note rows are
    /// written under `apg/layers/` and projected through the same
    /// `artifacts::reingest_layers` seam the write-through path uses — this
    /// fixture applies the whole model directly rather than through a node
    /// invocation, and the fixture's
    /// authored rows are byte-identical to the scan's own `ingest_tree`
    /// records.
    ///
    /// Scratch /tmp repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); a real rust-frontend build +
    /// scan is real I/O, so this is `#[ignore]`d e2e
    /// (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust+agent frontends/db.lbug); run via cargo test-e2e"]
    fn realization_keeps_every_incident_edge_on_the_real_node() {
        use apg::artifacts;
        use apg::testutil::{ApgCommand, Repo, issue_plan_stamps, wt_commit};
        use std::collections::BTreeSet;

        const MODULE_FQN: &str = "rust.planned-splice.widget";
        const FILE_FQN: &str = "src/widget.rs";
        const STRUCT_FQN: &str = "rust.planned-splice.widget.Widget";
        const FUNCTION_FQN: &str = "rust.planned-splice.widget.compute";
        // The live code each renames/moves source names, so the plan-authoring
        // validation resolves it against the branch graph.
        const LIVE_MODULE: &str = "rust.planned-splice";
        const LIVE_FILE: &str = "src/lib.rs";
        const LIVE_STRUCT: &str = "rust.planned-splice.Placeholder";
        const LIVE_FUNCTION: &str = "rust.planned-splice.placeholder";
        const COMPONENT_FQN: &str = "solution.component.incident-edges";
        const NOTE_FQN: &str = "implementation.note.incident-edges";

        /// `count(*)` over `query` on the DB at `db_path`, read-only.
        fn count_rows(db_path: &Path, query: &str) -> i64 {
            let db = Database::new(db_path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (_, rows) = query_rows(&conn, query).unwrap();
            let n = rows
                .first()
                .and_then(|r| r.first())
                .and_then(|c| c.trim().parse::<i64>().ok())
                .unwrap_or(0);
            drop(conn);
            drop(db);
            n
        }
        fn edge_present(db_path: &Path, matched: &str) -> bool {
            count_rows(db_path, &format!("{matched} RETURN count(*) AS n")) > 0
        }

        let repo = Repo::new("p3-incident-edges");
        // The isolated HOME lives outside the scanned repo (cargo's caches).
        let home = repo
            .root
            .parent()
            .unwrap()
            .join(format!("apg-p3-incident-edges-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A ROOT cargo crate whose initial code carries one live identity of
        // each kind — the renames/moves SOURCES the plan's operations name.
        // `Cargo.lock`/`target` stay ignored so the tree remains clean.
        repo.write(
            ".gitignore",
            "Cargo.lock\n/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        );
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"planned-splice\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.write(
            "src/lib.rs",
            "pub struct Placeholder;\n\npub fn placeholder() -> i32 { 0 }\n",
        );
        // The agent frontend's sole claim: `agent.implementer` is the roster
        // identity a plan task must assign (the authoring surface requires
        // exactly one).
        repo.write(
            ".opencode/agents/implementer.md",
            "---\nname: implementer\n---\nTest implementer.\n",
        );
        repo.commit_all("init source");

        // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
        repo.strip_fixture_config();

        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = ApgCommand::new(args).cwd(dir).env("HOME", &home_s).output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run(&repo.root, &["init", "."]);
        repo.commit_all("apg init");
        // The tasks' mandatory `implements` Component: a real solution-layer
        // node committed before the main scan, so the branch graph and the
        // worktree layer tree carry it from the start (the authoring core reads
        // `read_existing_nodes`). Its `implemented-by` edges are added after the
        // tasks, once the planned FQNs exist to carry them.
        repo.write(
            "apg/layers/solution/component/incident-edges.json",
            &serde_json::to_string_pretty(&apg::layers::NodeFile {
                layer: "solution".into(),
                node_type: "component".into(),
                name: "incident-edges".into(),
                body: String::new(),
                properties: Default::default(),
                out: Vec::new(),
                in_edges: Vec::new(),
            })
            .unwrap(),
        );
        repo.commit_all("author the implements Component");
        // Main's full scan includes the `agent` stream so the branch graph
        // carries the Agent roster a task assignment resolves against.
        let main_scan = run(&repo.root, &["scan", "."]);
        assert!(
            String::from_utf8_lossy(&main_scan.stderr)
                .contains("[load] writing parquet load files"),
            "main's cold scan must full-load"
        );
        seed_start_item(&repo.root, "demo");
        run(&repo.root, &["project", "start", "demo"]);
        let wt = repo.root.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");
        let apg_root = wt.join("apg");
        let db_path = apg_root.join(".trans").join("db.lbug");

        // --- Author the plan: the four planned nodes, then one task per kind
        // carrying BOTH a `creates` on the planned FQN and a renames/moves
        // operation whose `--target` destination is that same FQN. Authoring
        // projects the transient rows into the branch DB (read-your-writes), so
        // the placeholder + family edges are the seed state the splice sees.
        //
        // The phase-add boundary reads the branch's tier chain, and the skeleton
        // name only exists once the phase definition is on disk, so the seam is
        // issued before the phase add and again before the first task add.
        issue_plan_stamps(&apg_root, "demo").unwrap();
        run(
            &wt,
            &[
                "plan",
                "phase",
                "add",
                "demo",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
        );
        for (kind, fqn, name, parent) in [
            ("module", MODULE_FQN, "widget", "rust"),
            ("file", FILE_FQN, "widget.rs", MODULE_FQN),
            ("struct", STRUCT_FQN, "Widget", FILE_FQN),
            ("function", FUNCTION_FQN, "compute", FILE_FQN),
        ] {
            run(
                &wt,
                &[
                    "plan", "planned", "add", "demo", kind, fqn, "--name", name, "--parent", parent,
                ],
            );
        }
        issue_plan_stamps(&apg_root, "demo").unwrap();
        for (i, (kind, fqn, live)) in [
            ("module", MODULE_FQN, LIVE_MODULE),
            ("file", FILE_FQN, LIVE_FILE),
            ("struct", STRUCT_FQN, LIVE_STRUCT),
            ("function", FUNCTION_FQN, LIVE_FUNCTION),
        ]
        .into_iter()
        .enumerate()
        {
            let create = format!("--{kind}-create");
            let rename = format!("--{kind}-rename");
            let k = (i + 1).to_string();
            let args: Vec<String> = vec![
                "plan".into(),
                "task".into(),
                "add".into(),
                "demo".into(),
                "1".into(),
                k,
                "--title".into(),
                format!("{kind} incident edge"),
                "--assigned-to".into(),
                "agent.implementer".into(),
                "--implements".into(),
                COMPONENT_FQN.into(),
                create,
                fqn.into(),
                rename,
                live.into(),
                "--target".into(),
                fqn.into(),
            ];
            run(&wt, &args.iter().map(String::as_str).collect::<Vec<_>>());
        }

        // --- Author the durable incident families against the same planned
        // FQNs: the committed Component gains an `implemented-by` edge to each
        // kind, and a Note carries `details` to each kind; both are projected
        // through the same reingest seam the write-through path uses.
        let solution = apg::layers::NodeFile {
            layer: "solution".into(),
            node_type: "component".into(),
            name: "incident-edges".into(),
            body: String::new(),
            properties: Default::default(),
            out: [MODULE_FQN, FILE_FQN, STRUCT_FQN, FUNCTION_FQN]
                .iter()
                .map(|t| apg::layers::OutEdge {
                    kind: "implemented-by".into(),
                    target: (*t).to_string(),
                    properties: Default::default(),
                })
                .collect(),
            in_edges: Vec::new(),
        };
        let solution_path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Solution,
            &solution.node_type,
            &solution.name,
        );
        std::fs::write(
            &solution_path,
            serde_json::to_string_pretty(&solution).unwrap(),
        )
        .unwrap();
        let mut layer_files = vec![
            solution_path
                .strip_prefix(&wt)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ];
        let note = apg::layers::NodeFile {
            layer: "implementation".into(),
            node_type: "note".into(),
            name: "incident-edges".into(),
            body: "Incident-edge realization matrix.".into(),
            properties: Default::default(),
            out: [MODULE_FQN, FILE_FQN, STRUCT_FQN, FUNCTION_FQN]
                .iter()
                .map(|t| apg::layers::OutEdge {
                    kind: "details".into(),
                    target: (*t).to_string(),
                    properties: Default::default(),
                })
                .collect(),
            in_edges: Vec::new(),
        };
        let note_path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Implementation,
            &note.node_type,
            &note.name,
        );
        std::fs::create_dir_all(note_path.parent().unwrap()).unwrap();
        std::fs::write(&note_path, serde_json::to_string_pretty(&note).unwrap()).unwrap();
        layer_files.push(
            note_path
                .strip_prefix(&wt)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
        let planned: BTreeSet<String> = [MODULE_FQN, FILE_FQN, STRUCT_FQN, FUNCTION_FQN]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let layer_records =
            apg::layers::ingest_tree(&apg_root, &BTreeSet::new(), &planned).unwrap();
        {
            // The direct `reingest_layers` open needs the live session closed
            // under session.lock; the guard is dropped before the next
            // session-routed call.
            let _rebuild_guard = apg::session::RebuildGuard::acquire(&apg_root).unwrap();
            artifacts::reingest_layers(&apg_root, &BTreeSet::new(), &layer_records).unwrap();
        }
        let layer_paths: Vec<&str> = layer_files.iter().map(String::as_str).collect();
        wt_commit(&wt, &layer_paths, "author the incident-edge spec rows");

        // --- One row per kind: (kind flag, label, planned FQN, create table,
        // contains parent label, contains parent FQN, task k).
        let kinds = [
            (
                "module",
                "Module",
                MODULE_FQN,
                "ModuleCreate",
                "Language",
                "rust",
                1u32,
            ),
            (
                "file",
                "File",
                FILE_FQN,
                "FileCreate",
                "Module",
                MODULE_FQN,
                2,
            ),
            (
                "struct",
                "Struct",
                STRUCT_FQN,
                "StructCreate",
                "File",
                FILE_FQN,
                3,
            ),
            (
                "function",
                "Function",
                FUNCTION_FQN,
                "FunctionCreate",
                "File",
                FILE_FQN,
                4,
            ),
        ];
        let families = |label: &str,
                        fqn: &str,
                        create: &str,
                        parent_label: &str,
                        parent_fqn: &str,
                        task: &str|
         -> [(&'static str, String); 5] {
            [
                (
                    "task operation (creates)",
                    format!(
                        "MATCH (t:Task {{fqn: '{task}'}})-[:{create}]->(n:{label}) \
                         WHERE n.fqn = '{fqn}'"
                    ),
                ),
                (
                    "renames/moves destination (Target)",
                    format!(
                        "MATCH (t:Task {{fqn: '{task}'}})-[:Target]->(n:{label}) \
                         WHERE n.fqn = '{fqn}'"
                    ),
                ),
                (
                    "implemented-by (SpecImplementedBy)",
                    format!(
                        "MATCH (c:Component {{fqn: '{COMPONENT_FQN}'}})-[:SpecImplementedBy]->\
                         (n:{label}) WHERE n.fqn = '{fqn}'"
                    ),
                ),
                (
                    "details (Details)",
                    format!(
                        "MATCH (x:Note {{fqn: '{NOTE_FQN}'}})-[:Details]->(n:{label}) \
                         WHERE n.fqn = '{fqn}'"
                    ),
                ),
                (
                    "contains (parent)",
                    format!(
                        "MATCH (p:{parent_label} {{fqn: '{parent_fqn}'}})-[:Contains]->\
                         (n:{label}) WHERE n.fqn = '{fqn}'"
                    ),
                ),
            ]
        };

        let mut evidence = Vec::new();
        let mut failures = Vec::new();
        let mut pre: BTreeMap<(String, &'static str), bool> = BTreeMap::new();

        // Pre-scan: every family is keyed on the planned placeholder.
        for (_, label, fqn, create, parent_label, parent_fqn, k) in kinds {
            let task = format!("demo/plan.phase-01.task-{k}");
            for (family, matched) in families(label, fqn, create, parent_label, parent_fqn, &task) {
                let hit = edge_present(&db_path, &matched);
                evidence.push(format!(
                    "{label:<8} {family:<38} pre-scan keyed on `{fqn}`: {hit}"
                ));
                if !hit {
                    failures.push(format!(
                        "{label} `{fqn}`: the {family} edge was never projected onto the \
                         planned placeholder — the fixture is wrong, not the splice"
                    ));
                }
                pre.insert((fqn.to_string(), family), hit);
            }
        }
        assert!(
            failures.is_empty(),
            "every incident edge family must be keyed on the planned placeholder before the \
             scan:\n{}\nfailures:\n{}",
            evidence.join("\n"),
            failures.join("\n")
        );

        // --- Land the declarations at the planned FQNs and take the
        // per-language incremental splice.
        std::fs::write(
            wt.join("src/lib.rs"),
            "pub mod widget;\n\npub struct Placeholder;\n\npub fn placeholder() -> i32 { 0 }\n",
        )
        .unwrap();
        std::fs::write(
            wt.join("src/widget.rs"),
            "pub struct Widget {\n    pub value: i32,\n}\n\npub fn compute(value: i32) -> i32 {\n    value + 1\n}\n",
        )
        .unwrap();
        wt_commit(
            &wt,
            &["src/lib.rs", "src/widget.rs"],
            "implement the planned nodes",
        );

        // The Rust-only re-scan spawns only the rust frontend (the toml
        // manifests, misc `.gitignore`/`.gitattributes` and the unchanged agent
        // definition skipped and reused) and the re-emitted rust scope no longer
        // covers the whole base, so the delta splices against the seeded DB.
        let rescan = run(&wt, &["scan", "."]);
        let rescan_err = String::from_utf8_lossy(&rescan.stderr).into_owned();
        assert!(
            rescan_err.contains("[scan] incremental:"),
            "the realization scan must take the incremental delta dispatch: {rescan_err}"
        );
        assert!(
            rescan_err.contains("[scan] running rust frontend")
                && !rescan_err.contains("[scan] running toml frontend")
                && !rescan_err.contains("[scan] running misc frontend")
                && !rescan_err.contains("[scan] running agent frontend"),
            "the Rust-only edit must spawn only the rust frontend; toml, misc and agent are \
             skipped and reused: {rescan_err}"
        );
        assert!(
            rescan_err.contains("[load] splice:") && rescan_err.contains("full load skipped"),
            "the re-emitted rust scope no longer covers the whole base, so the delta must \
             splice: {rescan_err}"
        );
        assert!(
            !rescan_err.contains("[load] full-load fallback")
                && !rescan_err.contains("[load] writing parquet load files"),
            "the spliced delta must never take a full load: {rescan_err}"
        );

        // --- Post-splice: every family must resolve at its FQN. A miss is a
        // DROP: the edge was there pre-scan. Every kind's node is realized
        // (status cleared), so its families carry the status guard.
        let mut verdicts: Vec<String> = Vec::new();
        for (_, label, fqn, create, parent_label, parent_fqn, k) in kinds {
            let task = format!("demo/plan.phase-01.task-{k}");
            let realized = " AND (n.status IS NULL OR n.status <> 'planned')";
            for (family, matched) in families(label, fqn, create, parent_label, parent_fqn, &task) {
                let was = pre[&(fqn.to_string(), family)];
                let hit = count_rows(
                    &db_path,
                    &format!("{matched}{realized} RETURN count(*) AS n"),
                ) > 0;
                let verdict = match (was, hit) {
                    (true, true) => "KEPT",
                    (true, false) => "DROPPED",
                    (false, _) => "NOT-AUTHORED",
                };
                verdicts.push(format!(
                    "{label:<8} {family:<38} {verdict:<13} post={hit} [{fqn}]"
                ));
                if was && !hit {
                    failures.push(format!(
                        "{label} `{fqn}`: the {family} edge was keyed on the planned node but did \
                         NOT resolve to the realized node after the splice (DROPPED)"
                    ));
                }
            }
        }
        println!(
            "incident-edge realization matrix (per family per kind):\n{}",
            verdicts.join("\n")
        );
        assert!(
            failures.is_empty(),
            "incident-edge realization matrix (pre-fix evidence for Phase-3 tasks 2/3):\n{}\n\
             failures:\n{}",
            verdicts.join("\n"),
            failures.join("\n")
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A still-planned node the graph never realizes is
    /// not touched by EITHER build path. A planned `Module` at an FQN with no
    /// code anywhere (`rust.never-landed.ghost`) holds every incident
    /// family — `Language —Contains→ Module`, `Task —ModuleCreate→ Module`,
    /// `Component —SpecImplementedBy→ Module`, `Note —Details→ Module` — AND
    /// its own OUTGOING `Contains` to two planned child Files. The node row and
    /// the complete incoming + outgoing edge set are snapshotted with
    /// relation-type-agnostic patterns (so an unasserted family still breaks
    /// equality) before and after:
    ///
    /// 1. a FULL load (the branch database is removed, so the scan cannot
    ///    splice), and
    /// 2. a per-language incremental scan that changes only `src/lib.rs` and a
    ///    new `src/realized.rs` — files unrelated to the still-planned module —
    ///    which spawns only the rust frontend (the toml manifests, misc
    ///    `.gitignore`/`.gitattributes` and the unchanged agent definition are
    ///    skipped and reused) and splices (the re-emitted rust scope no longer
    ///    covers the whole base).
    ///
    /// Both snapshots must equal the pre-build snapshot byte for byte. In the
    /// SAME splice scan a second planned, LOCATED FQN
    /// (`rust.never-landed.realized.compute`) whose declaration lands must
    /// REALIZE — status cleared, location filled, FQN kept at its own label —
    /// proving the still-planned exclusion did not overreach into the
    /// location-based kinds.
    ///
    /// The seed-row heal realizes a planned `Module` whose code DOES land (the
    /// assembled graph holds the real declaration), so the landing FQN here
    /// stays a `Function` (a located kind) to keep this test's subject — a
    /// Module NO code ever realizes — unambiguous. THIS test's no-code
    /// still-planned Module assertion stays asserted verbatim and is never
    /// weakened by the heal.
    ///
    /// Scratch /tmp repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); a real rust-frontend build +
    /// scan is real I/O, so this is `#[ignore]`d e2e
    /// (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust+agent frontends/db.lbug); run via cargo test-e2e"]
    fn still_planned_node_keeps_its_node_and_edges_across_a_scan() {
        use apg::artifacts;
        use apg::testutil::{ApgCommand, Repo, issue_plan_stamps, wt_commit};
        use std::collections::BTreeSet;

        const GHOST_MODULE: &str = "rust.never-landed.ghost";
        const GHOST_FILE_A: &str = "src/ghost.rs";
        const GHOST_FILE_B: &str = "src/ghost_extra.rs";
        const LANDING_FUNCTION: &str = "rust.never-landed.realized.compute";
        const COMPONENT_FQN: &str = "solution.component.still-planned-ghost";
        const NOTE_FQN: &str = "implementation.note.still-planned-ghost";
        const TASK_FQN: &str = "demo/plan.phase-01.task-1";

        /// `count(*)` over `query` on the DB at `db_path`, read-only.
        fn count_rows(db_path: &Path, query: &str) -> i64 {
            let db = Database::new(db_path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (_, rows) = query_rows(&conn, query).unwrap();
            let n = rows
                .first()
                .and_then(|r| r.first())
                .and_then(|c| c.trim().parse::<i64>().ok())
                .unwrap_or(0);
            drop(conn);
            drop(db);
            n
        }
        fn edge_present(db_path: &Path, matched: &str) -> bool {
            count_rows(db_path, &format!("{matched} RETURN count(*) AS n")) > 0
        }
        /// The Module's own row plus its COMPLETE incoming and outgoing edge
        /// set. The patterns name no relation type (`label(r)` renders it), so
        /// every family incident to the FQN is in the snapshot — including one
        /// the fixture does not explicitly assert.
        fn snapshot(db_path: &Path, fqn: &str) -> Vec<String> {
            let db = Database::new(db_path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let mut out = Vec::new();
            for (tag, query) in [
                (
                    "row",
                    format!(
                        "MATCH (n:Module {{fqn: '{fqn}'}}) \
                         RETURN n.fqn AS fqn, n.status AS status"
                    ),
                ),
                (
                    "out",
                    format!(
                        "MATCH (m:Module {{fqn: '{fqn}'}})-[r]->(b) \
                         RETURN label(r) AS rel, labels(b) AS kind, b.fqn AS fqn"
                    ),
                ),
                (
                    "in",
                    format!(
                        "MATCH (a)-[r]->(m:Module {{fqn: '{fqn}'}}) \
                         RETURN label(r) AS rel, labels(a) AS kind, a.fqn AS fqn"
                    ),
                ),
            ] {
                let (_, rows) = query_rows(&conn, &query).unwrap();
                let mut rows: Vec<String> = rows.into_iter().map(|r| r.join("|")).collect();
                rows.sort();
                out.extend(rows.into_iter().map(|r| format!("{tag}: {r}")));
            }
            drop(conn);
            drop(db);
            out
        }

        let repo = Repo::new("p4-still-planned");
        // The isolated HOME lives outside the scanned repo (cargo's caches).
        let home = repo
            .root
            .parent()
            .unwrap()
            .join(format!("apg-p4-still-planned-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A ROOT cargo crate. `Cargo.lock`/`target` stay ignored so the tree
        // remains clean for `project start`'s clean-default gate.
        repo.write(
            ".gitignore",
            "Cargo.lock\n/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        );
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"never-landed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.write("src/lib.rs", "pub fn placeholder() -> i32 { 0 }\n");
        // The agent frontend's sole claim: `agent.implementer` is the roster
        // identity the task assignment must resolve against.
        repo.write(
            ".opencode/agents/implementer.md",
            "---\nname: implementer\n---\nTest implementer.\n",
        );
        repo.commit_all("init source");

        // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
        repo.strip_fixture_config();

        let run = |dir: &Path, args: &[&str]| -> std::process::Output {
            let out = ApgCommand::new(args).cwd(dir).env("HOME", &home_s).output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run(&repo.root, &["init", "."]);
        repo.commit_all("apg init");
        // The task's mandatory `implements` Component: a real solution-layer
        // node committed before the main scan, so the branch graph and the
        // worktree layer tree carry it from the start (the authoring core reads
        // `read_existing_nodes`). Its `implemented-by` edge is added after the
        // task, once the planned FQN exists to carry it.
        repo.write(
            "apg/layers/solution/component/still-planned-ghost.json",
            &serde_json::to_string_pretty(&apg::layers::NodeFile {
                layer: "solution".into(),
                node_type: "component".into(),
                name: "still-planned-ghost".into(),
                body: String::new(),
                properties: Default::default(),
                out: Vec::new(),
                in_edges: Vec::new(),
            })
            .unwrap(),
        );
        repo.commit_all("author the implements Component");
        // Main's full scan includes the `agent` stream so the branch graph
        // carries the Agent roster a task assignment resolves against.
        let main_scan = run(&repo.root, &["scan", "."]);
        assert!(
            String::from_utf8_lossy(&main_scan.stderr)
                .contains("[load] writing parquet load files"),
            "main's cold scan must full-load"
        );
        seed_start_item(&repo.root, "demo");
        run(&repo.root, &["project", "start", "demo"]);
        let wt = repo.root.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");
        let apg_root = wt.join("apg");
        let db_path = apg_root.join(".trans").join("db.lbug");

        // --- Declare the planned nodes. The ghost Module's FQN has no code
        // anywhere in the fixture (its planned Files are never created), so it
        // is the still-planned node both build paths must leave verbatim. Its
        // two planned child Files are the Module's OUTGOING Contains. The
        // second FQN is a LOCATED kind whose declaration lands in the splice.
        //
        // The phase-add boundary reads the branch's tier chain, and the skeleton
        // name only exists once the phase definition is on disk, so the seam is
        // issued before the phase add and again before the first task add.
        issue_plan_stamps(&apg_root, "demo").unwrap();
        run(
            &wt,
            &[
                "plan",
                "phase",
                "add",
                "demo",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "D",
            ],
        );
        for (kind, fqn, name, parent) in [
            ("module", GHOST_MODULE, "ghost", Some("rust")),
            ("file", GHOST_FILE_A, "ghost.rs", Some(GHOST_MODULE)),
            ("file", GHOST_FILE_B, "ghost_extra.rs", Some(GHOST_MODULE)),
            ("function", LANDING_FUNCTION, "compute", None),
        ] {
            let mut args: Vec<String> = vec![
                "plan".into(),
                "planned".into(),
                "add".into(),
                "demo".into(),
                kind.into(),
                fqn.into(),
                "--name".into(),
                name.into(),
            ];
            if let Some(parent) = parent {
                args.push("--parent".into());
                args.push(parent.into());
            }
            run(&wt, &args.iter().map(String::as_str).collect::<Vec<_>>());
        }
        // The task operation family: one `module_create` on the still-planned
        // Module, assigned to the scratch roster's sole Agent and implementing
        // the Component authored above.
        issue_plan_stamps(&apg_root, "demo").unwrap();
        run(
            &wt,
            &[
                "plan",
                "task",
                "add",
                "demo",
                "1",
                "1",
                "--title",
                "the ghost module stays planned",
                "--assigned-to",
                "agent.implementer",
                "--implements",
                COMPONENT_FQN,
                "--module-create",
                GHOST_MODULE,
            ],
        );

        // --- Author the durable incident families against the same FQN: the
        // committed Component gains an `implemented-by` edge and a Note carries
        // `details`, both projected through the same reingest seam the
        // write-through path uses.
        let solution = apg::layers::NodeFile {
            layer: "solution".into(),
            node_type: "component".into(),
            name: "still-planned-ghost".into(),
            body: String::new(),
            properties: Default::default(),
            out: vec![apg::layers::OutEdge {
                kind: "implemented-by".into(),
                target: GHOST_MODULE.into(),
                properties: Default::default(),
            }],
            in_edges: Vec::new(),
        };
        let solution_path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Solution,
            &solution.node_type,
            &solution.name,
        );
        std::fs::write(
            &solution_path,
            serde_json::to_string_pretty(&solution).unwrap(),
        )
        .unwrap();
        let mut layer_files = vec![
            solution_path
                .strip_prefix(&wt)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ];
        let note = apg::layers::NodeFile {
            layer: "implementation".into(),
            node_type: "note".into(),
            name: "still-planned-ghost".into(),
            body: "A still-planned Module keeps its row and every incident edge.".into(),
            properties: Default::default(),
            out: vec![apg::layers::OutEdge {
                kind: "details".into(),
                target: GHOST_MODULE.into(),
                properties: Default::default(),
            }],
            in_edges: Vec::new(),
        };
        let note_path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Implementation,
            &note.node_type,
            &note.name,
        );
        std::fs::create_dir_all(note_path.parent().unwrap()).unwrap();
        std::fs::write(&note_path, serde_json::to_string_pretty(&note).unwrap()).unwrap();
        layer_files.push(
            note_path
                .strip_prefix(&wt)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
        let planned: BTreeSet<String> =
            [GHOST_MODULE, GHOST_FILE_A, GHOST_FILE_B, LANDING_FUNCTION]
                .iter()
                .map(|s| (*s).to_string())
                .collect();
        let layer_records =
            apg::layers::ingest_tree(&apg_root, &BTreeSet::new(), &planned).unwrap();
        {
            // The direct `reingest_layers` open needs the live session closed
            // under session.lock; the guard is dropped before the next
            // session-routed call.
            let _rebuild_guard = apg::session::RebuildGuard::acquire(&apg_root).unwrap();
            artifacts::reingest_layers(&apg_root, &BTreeSet::new(), &layer_records).unwrap();
        }
        let layer_paths: Vec<&str> = layer_files.iter().map(String::as_str).collect();
        wt_commit(&wt, &layer_paths, "author the still-planned spec rows");

        // --- Pre-build: every incident family is keyed on the planned Module
        // (so a post-build miss is a DROP, never a fixture that never authored
        // it), and the full row + edge snapshot is the reference both build
        // paths must reproduce byte for byte.
        let families = [
            (
                "task operation (ModuleCreate)",
                format!(
                    "MATCH (t:Task {{fqn: '{TASK_FQN}'}})-[:ModuleCreate]->\
                     (n:Module {{fqn: '{GHOST_MODULE}'}})"
                ),
            ),
            (
                "implemented-by (SpecImplementedBy)",
                format!(
                    "MATCH (c:Component {{fqn: '{COMPONENT_FQN}'}})-[:SpecImplementedBy]->\
                     (n:Module {{fqn: '{GHOST_MODULE}'}})"
                ),
            ),
            (
                "details (Details)",
                format!(
                    "MATCH (x:Note {{fqn: '{NOTE_FQN}'}})-[:Details]->\
                     (n:Module {{fqn: '{GHOST_MODULE}'}})"
                ),
            ),
            (
                "contains (Language parent)",
                format!(
                    "MATCH (p:Language {{fqn: 'rust'}})-[:Contains]->\
                     (n:Module {{fqn: '{GHOST_MODULE}'}})"
                ),
            ),
            (
                "outgoing contains (planned child file A)",
                format!(
                    "MATCH (m:Module {{fqn: '{GHOST_MODULE}'}})-[:Contains]->\
                     (f:File {{fqn: '{GHOST_FILE_A}'}})"
                ),
            ),
            (
                "outgoing contains (planned child file B)",
                format!(
                    "MATCH (m:Module {{fqn: '{GHOST_MODULE}'}})-[:Contains]->\
                     (f:File {{fqn: '{GHOST_FILE_B}'}})"
                ),
            ),
        ];
        let mut failures = Vec::new();
        for (family, matched) in &families {
            if !edge_present(&db_path, matched) {
                failures.push(format!(
                    "the {family} edge was never projected onto the still-planned Module \
                     `{GHOST_MODULE}` — the fixture is wrong, not the build path"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "every incident family must be keyed on the still-planned Module before the build:\n{}",
            failures.join("\n")
        );
        let before = snapshot(&db_path, GHOST_MODULE);

        // --- Build path 1: FULL load. Removing the branch database makes the
        // incremental preparation unable to splice, so the whole tree is
        // re-emitted and re-assembled from scratch.
        std::fs::remove_file(wt.join("apg/.trans/db.lbug")).unwrap();
        let full = run(&wt, &["scan", "."]);
        let full_err = String::from_utf8_lossy(&full.stderr).into_owned();
        assert!(
            full_err.contains("[load] writing parquet load files"),
            "the scan after removing the database must FULL-load: {full_err}"
        );
        assert!(
            !full_err.contains("[load] splice:"),
            "the removed database must force a full load, never a splice: {full_err}"
        );
        let after_full = snapshot(&db_path, GHOST_MODULE);
        assert_eq!(
            after_full,
            before,
            "a FULL scan must leave a no-code still-planned Module's row and every \
             incident/outgoing edge byte-identical\nbefore:\n{}\nafter:\n{}",
            before.join("\n"),
            after_full.join("\n")
        );

        // --- Build path 2: a per-language incremental scan changing unrelated
        // files. The Rust-only edit spawns only the rust frontend (the toml
        // manifests, misc `.gitignore`/`.gitattributes` and the unchanged agent
        // definition skipped and reused) and the re-emitted rust scope no
        // longer covers the whole base, so the delta splices.
        // `src/lib.rs` + the new `src/realized.rs` land the second planned FQN;
        // neither file belongs to the still-planned Module.
        std::fs::write(
            wt.join("src/lib.rs"),
            "pub mod realized;\n\npub fn placeholder() -> i32 { 0 }\n",
        )
        .unwrap();
        std::fs::write(
            wt.join("src/realized.rs"),
            "pub fn compute(value: i32) -> i32 {\n    value + 1\n}\n",
        )
        .unwrap();
        wt_commit(
            &wt,
            &["src/lib.rs", "src/realized.rs"],
            "land the planned function in unrelated files",
        );
        let rescan = run(&wt, &["scan", "."]);
        let rescan_err = String::from_utf8_lossy(&rescan.stderr).into_owned();
        assert!(
            rescan_err.contains("[scan] incremental:"),
            "the follow-on scan must take the incremental delta dispatch: {rescan_err}"
        );
        assert!(
            rescan_err.contains("[scan] running rust frontend")
                && !rescan_err.contains("[scan] running toml frontend")
                && !rescan_err.contains("[scan] running misc frontend")
                && !rescan_err.contains("[scan] running agent frontend"),
            "the Rust-only edit must spawn only the rust frontend; toml, misc and agent are \
             skipped and reused: {rescan_err}"
        );
        assert!(
            rescan_err.contains("[load] splice:") && rescan_err.contains("full load skipped"),
            "the re-emitted rust scope no longer covers the whole base, so the delta must \
             splice: {rescan_err}"
        );
        assert!(
            !rescan_err.contains("[load] full-load fallback")
                && !rescan_err.contains("[load] writing parquet load files"),
            "the spliced delta must never take a full load: {rescan_err}"
        );
        let after_splice = snapshot(&db_path, GHOST_MODULE);
        assert_eq!(
            after_splice,
            before,
            "an incremental scan splicing on a Rust-only edit and changing unrelated files \
             must leave a no-code still-planned Module's row and every incident/outgoing \
             edge byte-identical\n\
             before:\n{}\nafter:\n{}",
            before.join("\n"),
            after_splice.join("\n")
        );

        // --- The same splice scan must still realize the landed LOCATED FQN:
        // the planned placeholder is gone, the real node keeps the FQN with its
        // status cleared and its location filled.
        let db = Database::new(&db_path, fixture_db_config().read_only(true)).unwrap();
        let conn = Connection::new(&db).unwrap();
        let (_, rows) = query_rows(
            &conn,
            &format!(
                "MATCH (n:Function {{fqn: '{LANDING_FUNCTION}'}}) \
                 RETURN n.status AS status, n.path AS path, \
                 n.start_line AS sl, n.end_line AS el"
            ),
        )
        .unwrap();
        drop(conn);
        drop(db);
        let row = rows.first().unwrap_or_else(|| {
            panic!(
                "the landed planned Function `{LANDING_FUNCTION}` is absent from the \
                 post-splice DB — its FQN was not kept"
            )
        });
        let status = cell(row, 0);
        let path = cell(row, 1);
        let sl: u64 = cell(row, 2).parse().unwrap_or(0);
        let el: u64 = cell(row, 3).parse().unwrap_or(0);
        assert_eq!(
            status, "",
            "the landed planned Function must have its status cleared (real node kept, not a \
             removed placeholder)"
        );
        assert_eq!(
            path, "src/realized.rs",
            "the landed planned Function must carry its real path"
        );
        assert!(
            sl > 0 && el >= sl,
            "the landed planned Function's location must be filled (start_line={sl}, \
             end_line={el})"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The SPLICE-side seed-row heal — the assembled
    /// graph holds the real declaration in a NON-target file, and the splice
    /// realizes the planned seed row anyway.
    ///
    /// The heal arm (`rust.apg.splice.apply.apply`) selects a
    /// seeded `status: planned` row by FQN when the assembled graph carries the
    /// REAL declaration at that FQN (`assembled_real` plus a filled location for
    /// the located kinds); the path-based selection can never reach a
    /// location-less placeholder, so this is the only arm that can heal one. A
    /// still-planned FQN with no code keeps its row and every incident edge
    /// under the exclusion gate
    /// (`requirements.requirement.still-planned-node-keeps-node-and-edges`), and
    /// a FQN the assembled graph lacks entirely is left to `removed_fqns` —
    /// which never deletes a `planned` row either (`db_code_label` excludes the
    /// placeholders).
    ///
    /// WHY APPLY-LEVEL: the CLI cannot produce this seed state once the assembly
    /// is fixed. Authoring refuses a realized FQN
    /// (`plan_cmd::authoring::plan_add_planned_at`), so a planned row must be
    /// projected before its code exists; the first scan after the code lands
    /// targets the declaration file (it changed) and realizes the located kinds
    /// through the normal path-based selection; and a sibling worktree that
    /// warms the shared facts first leaves THIS worktree's seed DB on the
    /// previous content key, which `splice::seed_checked` refuses (StaleSeed) in
    /// favour of the full-load assembly (the realization matrix pins).
    /// The heal is therefore the legacy-seed defense-in-depth arm, and its exact
    /// input is constructed over a real scratch `db.lbug` with the same
    /// `build_db`/`seed`/`apply`/`publish` machinery every other splice e2e
    /// drives: planned `Module`/`File`/`Struct`/`Function` rows whose real
    /// declarations exist only in the assembled (cached-fact) graph, a delta
    /// whose ONLY target is an unrelated file, and a second planned Module with
    /// no code anywhere (plus a planned child Function the assembled graph lacks
    /// entirely).
    ///
    /// Asserted in ONE splice: (1) HEAL POSITIVE — all four seed rows realize
    /// (status cleared, location filled, FQN kept) although the declaration's
    /// file is not a target; (2) GATE CLOSED — the no-code Module keeps its row
    /// and every incoming/outgoing edge byte-identically, the assembled-absent
    /// child Function (named in `removed_fqns`) is never healed, selected or
    /// deleted, and `nodes_deleted` stays 0; (3) SPLICED-VS-FULL-REBUILD
    /// AGREEMENT — the published DB's healed rows (status cleared, location
    /// filled) equal a full rebuild's.
    ///
    /// Real I/O (db.lbug/fs), so `#[ignore]`d e2e
    /// (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn splice_heals_a_planned_seed_row_the_assembly_realizes() {
        const MODULE_FQN: &str = "rust.heal.widget";
        const FILE_FQN: &str = "heal/widget.rs";
        const STRUCT_FQN: &str = "rust.heal.widget.Widget";
        const FUNCTION_FQN: &str = "rust.heal.widget.Widget.compute";
        // The no-code planned Module: carried by the assembled graph as the
        // plan store's placeholder, never realized (so its row and every
        // incident edge must survive verbatim). Its planned child File is the
        // Module's outgoing `Contains` (Module→File is a declared pair).
        const NOCODE_MODULE: &str = "rust.heal.orphan";
        const NOCODE_CHILD_FILE: &str = "heal/ghost.rs";
        // A planned child Function the assembled graph lacks ENTIRELY and the
        // delta's `removed_fqns` names — the assembled-absent boundary.
        const NOCODE_ABSENT: &str = "rust.heal.orphan.ghost";
        // The delta's only re-emission target — unrelated to every FQN above.
        const OTHER_FILE: &str = "heal/other.rs";
        const TASK_FQN: &str = "demo/plan.phase-01.task-1";
        const COMPONENT_FQN: &str = "solution.component.heal-seed";
        const NOTE_FQN: &str = "implementation.note.heal-seed";

        /// One row of `fqn`'s own label: `(status)` for Module,
        /// `(status, start_line, end_line)` for File, `(status, path,
        /// start_line, end_line)` for Struct/Function. `None` when absent.
        fn db_row(db_path: &Path, label: &str, fqn: &str) -> Option<Vec<String>> {
            let query = match label {
                "Module" => format!("MATCH (n:Module {{fqn: '{fqn}'}}) RETURN n.status AS status"),
                "File" => format!(
                    "MATCH (n:File {{fqn: '{fqn}'}}) RETURN n.status AS status, \
                     n.start_line AS sl, n.end_line AS el"
                ),
                _ => format!(
                    "MATCH (n:{label} {{fqn: '{fqn}'}}) RETURN n.status AS status, \
                     n.path AS path, n.start_line AS sl, n.end_line AS el"
                ),
            };
            let db = Database::new(db_path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (_, rows) = query_rows(&conn, &query).unwrap();
            let row = rows.into_iter().next();
            drop(conn);
            drop(db);
            row
        }

        /// The node's own row plus its COMPLETE incoming and outgoing edge set.
        /// The patterns name no relation type (`label(r)` renders it), so every
        /// family incident to the FQN is in the snapshot — including one the
        /// fixture does not explicitly assert.
        fn snapshot(db_path: &Path, label: &str, fqn: &str) -> Vec<String> {
            let db = Database::new(db_path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let mut out = Vec::new();
            for (tag, query) in [
                (
                    "row",
                    format!(
                        "MATCH (n:{label} {{fqn: '{fqn}'}}) \
                         RETURN n.fqn AS fqn, n.status AS status"
                    ),
                ),
                (
                    "out",
                    format!(
                        "MATCH (m:{label} {{fqn: '{fqn}'}})-[r]->(b) \
                         RETURN label(r) AS rel, labels(b) AS kind, b.fqn AS fqn"
                    ),
                ),
                (
                    "in",
                    format!(
                        "MATCH (a)-[r]->(m:{label} {{fqn: '{fqn}'}}) \
                         RETURN label(r) AS rel, labels(a) AS kind, a.fqn AS fqn"
                    ),
                ),
            ] {
                let (_, rows) = query_rows(&conn, &query).unwrap();
                let mut rows: Vec<String> = rows.into_iter().map(|r| r.join("|")).collect();
                rows.sort();
                out.extend(rows.into_iter().map(|r| format!("{tag}: {r}")));
            }
            drop(conn);
            drop(db);
            out
        }

        let planned = |kind: NodeKind| Node {
            kind,
            status: Some("planned".to_string()),
            ..Node::default()
        };

        // --- The seeded DB: the four planned placeholders (the state the plan
        // authoring projection produces), the no-code planned Module with its
        // full incident family, the planned child Function the assembled graph
        // will lack, an unrelated file, and the previous `Scan` row.
        let mut seed = Graph::default();
        seed.nodes.insert(
            "rust".into(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
        );
        seed.nodes
            .insert(MODULE_FQN.into(), planned(NodeKind::Module));
        seed.nodes.insert(FILE_FQN.into(), planned(NodeKind::File));
        seed.nodes
            .insert(STRUCT_FQN.into(), planned(NodeKind::Struct));
        seed.nodes
            .insert(FUNCTION_FQN.into(), planned(NodeKind::Function));
        seed.nodes
            .insert(NOCODE_MODULE.into(), planned(NodeKind::Module));
        seed.nodes
            .insert(NOCODE_CHILD_FILE.into(), planned(NodeKind::File));
        seed.nodes
            .insert(NOCODE_ABSENT.into(), planned(NodeKind::Function));
        seed.nodes.insert(
            OTHER_FILE.into(),
            located(NodeKind::File, OTHER_FILE, 1, 10),
        );
        seed.nodes.insert(
            TASK_FQN.into(),
            Node {
                kind: NodeKind::Task,
                title: Some("heal the planned seed row".into()),
                status: Some("pending".into()),
                ..Node::default()
            },
        );
        seed.nodes.insert(
            COMPONENT_FQN.into(),
            Node {
                kind: NodeKind::Component,
                ..Node::default()
            },
        );
        seed.nodes.insert(
            NOTE_FQN.into(),
            Node {
                kind: NodeKind::Note,
                body: Some("The splice-side seed-row heal.".into()),
                ..Node::default()
            },
        );
        for (from, to) in [
            ("rust", MODULE_FQN),
            (MODULE_FQN, FILE_FQN),
            (FILE_FQN, STRUCT_FQN),
            (FILE_FQN, FUNCTION_FQN),
            ("rust", NOCODE_MODULE),
            (NOCODE_MODULE, NOCODE_CHILD_FILE),
            (NOCODE_CHILD_FILE, NOCODE_ABSENT),
        ] {
            seed.contains.insert((from.into(), to.into()));
        }
        seed.module_create
            .insert((TASK_FQN.into(), NOCODE_MODULE.into()));
        seed.function_create
            .insert((TASK_FQN.into(), NOCODE_ABSENT.into()));
        seed.spec_implemented_by
            .insert((COMPONENT_FQN.into(), NOCODE_MODULE.into()));
        seed.details.insert((NOTE_FQN.into(), NOCODE_MODULE.into()));
        seed.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
        );

        // --- The assembled graph: the four cached real declarations (the heal's
        // premise), the still-planned no-code Module, NO child Function, and the
        // unrelated changed file the delta's target set names.
        let mut assembled = Graph::default();
        assembled.nodes.insert(
            "rust".into(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
        );
        assembled.nodes.insert(
            MODULE_FQN.into(),
            Node {
                kind: NodeKind::Module,
                ..Node::default()
            },
        );
        assembled
            .nodes
            .insert(FILE_FQN.into(), located(NodeKind::File, FILE_FQN, 1, 20));
        assembled.nodes.insert(
            STRUCT_FQN.into(),
            located(NodeKind::Struct, FILE_FQN, 1, 10),
        );
        assembled.nodes.insert(
            FUNCTION_FQN.into(),
            located(NodeKind::Function, FILE_FQN, 12, 18),
        );
        assembled
            .nodes
            .insert(NOCODE_MODULE.into(), planned(NodeKind::Module));
        assembled
            .nodes
            .insert(NOCODE_CHILD_FILE.into(), planned(NodeKind::File));
        assembled.nodes.insert(
            OTHER_FILE.into(),
            located(NodeKind::File, OTHER_FILE, 1, 40),
        );
        assembled.nodes.insert(
            TASK_FQN.into(),
            Node {
                kind: NodeKind::Task,
                title: Some("heal the planned seed row".into()),
                status: Some("pending".into()),
                ..Node::default()
            },
        );
        assembled.nodes.insert(
            COMPONENT_FQN.into(),
            Node {
                kind: NodeKind::Component,
                ..Node::default()
            },
        );
        assembled.nodes.insert(
            NOTE_FQN.into(),
            Node {
                kind: NodeKind::Note,
                body: Some("The splice-side seed-row heal.".into()),
                ..Node::default()
            },
        );
        for (from, to) in [
            ("rust", MODULE_FQN),
            (MODULE_FQN, FILE_FQN),
            (FILE_FQN, STRUCT_FQN),
            (FILE_FQN, FUNCTION_FQN),
            ("rust", NOCODE_MODULE),
            (NOCODE_MODULE, NOCODE_CHILD_FILE),
        ] {
            assembled.contains.insert((from.into(), to.into()));
        }
        assembled
            .module_create
            .insert((TASK_FQN.into(), NOCODE_MODULE.into()));
        assembled
            .spec_implemented_by
            .insert((COMPONENT_FQN.into(), NOCODE_MODULE.into()));
        assembled
            .details
            .insert((NOTE_FQN.into(), NOCODE_MODULE.into()));
        assembled.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );
        assert!(
            !assembled.nodes.contains_key(NOCODE_ABSENT),
            "the assembled-absent boundary requires the Function to be missing entirely"
        );

        let mut fixture = SeedFixture::new("heal-seed-row");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        build_db(&prev_path, &seed);
        fixture.start();

        // Fixture sanity: the four rows really are planned, location-less seed
        // rows, and the no-code Module's incident family exists before the
        // splice (so a post-splice miss is a DROP, never a fixture that never
        // authored it).
        for (label, fqn) in [
            ("Module", MODULE_FQN),
            ("File", FILE_FQN),
            ("Struct", STRUCT_FQN),
            ("Function", FUNCTION_FQN),
        ] {
            let row = db_row(&prev_path, label, fqn)
                .unwrap_or_else(|| panic!("`{fqn}` is absent from the seeded DB"));
            assert_eq!(
                cell(&row, 0),
                "planned",
                "`{fqn}` must be a planned seed row"
            );
        }
        let before_carried = snapshot(&prev_path, "Module", NOCODE_MODULE);
        let before_absent = snapshot(&prev_path, "Function", NOCODE_ABSENT);
        assert!(
            before_carried.iter().any(|l| l.starts_with("row:")),
            "the no-code planned Module must have its own seed row"
        );
        assert!(
            before_carried
                .iter()
                .filter(|l| l.starts_with("in:"))
                .count()
                >= 2
                && before_carried.iter().any(|l| l.starts_with("out:")),
            "the no-code planned Module must carry its incoming and outgoing edges \
             before the splice: {before_carried:?}"
        );
        assert!(
            before_absent.iter().any(|l| l.starts_with("row:"))
                && before_absent
                    .iter()
                    .filter(|l| l.starts_with("in:"))
                    .count()
                    >= 2,
            "the assembled-absent planned Function must carry its row and incoming \
             edges before the splice: {before_absent:?}"
        );

        let targets: BTreeSet<String> = [OTHER_FILE.to_string()].into_iter().collect();
        assert!(
            !targets.contains(FILE_FQN),
            "the declaration's file must be a NON-target (the heal's premise)"
        );
        let removed: BTreeSet<String> = [NOCODE_ABSENT.to_string()].into_iter().collect();

        let seeded = seed_or_panic(&prev_path);
        let report = seeded
            .apply(&SpliceDelta {
                graph: &assembled,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();

        // --- (1) HEAL POSITIVE: every planned seed row whose real declaration
        // the assembled graph carries realizes — status cleared, location
        // filled, FQN kept — although the declaration's file is not a target.
        let mut failures = Vec::new();
        for (label, fqn, located_kind) in [
            ("Module", MODULE_FQN, false),
            ("File", FILE_FQN, true),
            ("Struct", STRUCT_FQN, true),
            ("Function", FUNCTION_FQN, true),
        ] {
            let Some(row) = db_row(&seeded.temp_path, label, fqn) else {
                failures.push(format!(
                    "{label} `{fqn}`: FQN not kept — absent after the splice"
                ));
                continue;
            };
            let status = cell(&row, 0);
            if !status.is_empty() {
                failures.push(format!(
                    "{label} `{fqn}`: status {status:?}, want \"\" — the seed-row heal must \
                     clear the planned placeholder"
                ));
            }
            if located_kind {
                let (path, sl, el) = match label {
                    "File" => (
                        String::new(),
                        cell(&row, 1).parse().unwrap_or(0),
                        cell(&row, 2).parse().unwrap_or(0),
                    ),
                    _ => (
                        cell(&row, 1),
                        cell(&row, 2).parse().unwrap_or(0),
                        cell(&row, 3).parse().unwrap_or(0),
                    ),
                };
                if sl == 0 || el < sl {
                    failures.push(format!(
                        "{label} `{fqn}`: location not filled \
                         (start_line={sl}, end_line={el})"
                    ));
                }
                if label != "File" && path != FILE_FQN {
                    failures.push(format!(
                        "{label} `{fqn}`: wrong path `{path}` (want `{FILE_FQN}`)"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "the assembled real declarations must heal every planned seed row:\n{}",
            failures.join("\n")
        );

        // The healed rows keep their FQN-keyed `Contains` edges (the heal is an
        // in-place upsert, and the delta re-emits the assembled `Contains`).
        let db = Database::new(&seeded.temp_path, fixture_db_config().read_only(true)).unwrap();
        let conn = Connection::new(&db).unwrap();
        for matched in [
            format!(
                "MATCH (p:Language {{fqn: 'rust'}})-[:Contains]->(n:Module {{fqn: '{MODULE_FQN}'}})"
            ),
            format!(
                "MATCH (m:Module {{fqn: '{MODULE_FQN}'}})-[:Contains]->(f:File {{fqn: '{FILE_FQN}'}})"
            ),
            format!(
                "MATCH (f:File {{fqn: '{FILE_FQN}'}})-[:Contains]->(s:Struct {{fqn: '{STRUCT_FQN}'}})"
            ),
            format!(
                "MATCH (f:File {{fqn: '{FILE_FQN}'}})-[:Contains]->(x:Function {{fqn: '{FUNCTION_FQN}'}})"
            ),
        ] {
            let (_, rows) = query_rows(&conn, &format!("{matched} RETURN count(*) AS n")).unwrap();
            let n = rows
                .first()
                .and_then(|r| r.first())
                .and_then(|c| c.trim().parse::<i64>().ok())
                .unwrap_or(0);
            assert_eq!(n, 1, "the healed rows must keep the edge `{matched}`");
        }
        drop(conn);
        drop(db);

        // --- (2) GATE CLOSED: the no-code planned Module keeps its row AND
        // every incoming/outgoing edge byte-identically, and the
        // assembled-absent planned Function (named in `removed_fqns`) is never
        // healed, selected or deleted.
        let after_carried = snapshot(&seeded.temp_path, "Module", NOCODE_MODULE);
        assert_eq!(
            after_carried,
            before_carried,
            "a still-planned Module with no code must keep its row and every incident/outgoing \
             edge byte-identical through the heal splice\nbefore:\n{}\nafter:\n{}",
            before_carried.join("\n"),
            after_carried.join("\n")
        );
        let after_absent = snapshot(&seeded.temp_path, "Function", NOCODE_ABSENT);
        assert_eq!(
            after_absent,
            before_absent,
            "a planned row the assembled graph lacks entirely must not be healed, selected or \
             deleted (even when `removed_fqns` names it)\nbefore:\n{}\nafter:\n{}",
            before_absent.join("\n"),
            after_absent.join("\n")
        );
        assert_eq!(
            report.nodes_deleted, 0,
            "the heal splice must never widen the delete scope for a planned row: {report:?}"
        );

        // --- (3) SPLICED-VS-FULL-REBUILD AGREEMENT: publish, then compare the
        // healed rows to a full rebuild of the same assembled graph.
        publish(seeded).unwrap();
        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &assembled);
        for (label, fqn) in [
            ("Module", MODULE_FQN),
            ("File", FILE_FQN),
            ("Struct", STRUCT_FQN),
            ("Function", FUNCTION_FQN),
        ] {
            let row = db_row(&prev_path, label, fqn)
                .unwrap_or_else(|| panic!("`{fqn}` is absent from the published spliced DB"));
            // Row equality carries the located kinds' `path` (the declaration's
            // file) and positive start_line/end_line; the status cell pins the
            // healed placeholder's clearing.
            assert_eq!(
                Some(row.clone()),
                db_row(&expected_path, label, fqn),
                "the spliced DB's healed {label} `{fqn}` must equal a full rebuild's"
            );
            assert!(
                cell(&row, 0).is_empty(),
                "the published DB's `{fqn}` must carry no planned status: {row:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A re-scan keeps a program Struct's Struct-to-File
    /// `copy` Uses edge to a statement-only copybook. `lib/STMTS.cpy` holds
    /// procedure statements only (no declarations), so `CODE_REL_PAIRS` must
    /// admit the Struct→File pair for the edge to survive the rescan. Both
    /// programs COPY it: each COBOL-only edit spawns only the cobol frontend
    /// (the misc `.gitignore`/`.gitattributes` skipped and reused) and takes
    /// the splice path instead of the whole-base full-load fallback,
    /// re-emitting both edges or leaving the other program's edge untouched,
    /// and every post-scan state equals a `--force` full rebuild.
    ///
    /// Scratch /tmp repo + candidate binary + spawned cobol frontend: real I/O,
    /// so this is `#[ignore]`d e2e (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/cobol frontend/db.lbug); run via cargo test-e2e"]
    fn copy_uses_edge_survives_a_splice_rescan() {
        use apg::testutil::{ApgCommand, Repo, wt_commit};

        /// One `apg` invocation in `dir` with an isolated `HOME`; returns its
        /// output, failing loudly on a non-zero exit.
        fn apg_cli(dir: &Path, home: &str, args: &[&str]) -> std::process::Output {
            let out = ApgCommand::new(args).cwd(dir).env("HOME", home).output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        }

        /// `apg scan .` (plus `extra`) in `dir`, with the copybook search in
        /// `apg/config.json`'s `frontends.cobol.copy-path`; returns its stderr
        /// log (the `[load]` decision lines).
        fn scan_log(dir: &Path, home: &str, extra: &[&str]) -> String {
            cobol_lib_copy_path(dir);
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_cli(dir, home, &args).stderr).into_owned()
        }

        /// Every program Struct's Uses edge to a File, as sorted
        /// `"<struct> -> <file> <properties>"` lines.
        fn uses_rows(dir: &Path, home: &str) -> Vec<String> {
            let cypher = "MATCH (s:Struct)-[r:Uses]->(f:File) RETURN s.fqn AS s, f.fqn AS f, r.properties AS p";
            let out = apg_cli(dir, home, &["query", "--json", cypher]);
            let rows: Vec<serde_json::Value> =
                serde_json::from_slice(&out.stdout).expect("json rows");
            let mut lines: Vec<String> = rows
                .iter()
                .map(|r| format!("{} -> {} {}", r["s"], r["f"], r["p"]))
                .collect();
            lines.sort();
            lines
        }

        /// The copy edges of both programs to `lib/STMTS.cpy`, each carrying
        /// `kind=copy` and never a NULL property.
        fn assert_copy_edges(label: &str, rows: &[String]) {
            assert_eq!(
                rows.len(),
                2,
                "{label}: one copy Uses edge per program: {rows:#?}"
            );
            for prog in ["PROGA", "PROGB"] {
                assert!(
                    rows.iter().any(|r| r.contains(prog)
                        && r.contains("\"lib/STMTS.cpy\"")
                        && r.contains("copy")),
                    "{label}: {prog} must keep its copy edge to lib/STMTS.cpy: {rows:#?}"
                );
            }
            assert!(
                rows.iter().all(|r| !r.contains("null")),
                "{label}: NULL properties: {rows:#?}"
            );
        }

        /// True only when the splice path ran: the success line ends in
        /// `full load skipped` (the fallbacks also print `[load] splice:`).
        fn spliced(log: &str) -> bool {
            log.contains("full load skipped")
        }

        /// Assert a COBOL-only delta scan spawned only the cobol frontend and
        /// took the splice path, never the whole-base full-load fallback.
        fn assert_cobol_splice(label: &str, log: &str) {
            let spawns: Vec<&str> = log
                .lines()
                .filter_map(|l| {
                    l.strip_prefix("[scan] running ")
                        .and_then(|r| r.strip_suffix(" frontend..."))
                })
                .collect();
            assert!(
                !spawns.is_empty() && spawns.iter().all(|l| *l == "cobol"),
                "{label}: a COBOL-only edit must spawn only the cobol frontend: {log}"
            );
            assert!(
                log.contains("[scan] incremental:"),
                "{label}: the scan must take the incremental delta dispatch: {log}"
            );
            assert!(
                spliced(log) && log.contains("[load] splice:"),
                "{label}: the cobol-only delta must take the splice path: {log}"
            );
            assert!(
                !log.contains("[load] full-load fallback"),
                "{label}: the cobol-only delta must never take the full-load fallback: {log}"
            );
        }

        fn only_progb(rows: &[String]) -> Vec<String> {
            rows.iter()
                .filter(|r| r.contains("PROGB"))
                .cloned()
                .collect()
        }

        const PROG_A: &str = "       IDENTIFICATION DIVISION.\n       PROGRAM-ID. PROGA.\n       PROCEDURE DIVISION.\n       MAIN-PARA.\n       COPY STMTS.\n           STOP RUN.\n";
        const PROG_B: &str = "       IDENTIFICATION DIVISION.\n       PROGRAM-ID. PROGB.\n       PROCEDURE DIVISION.\n       MAIN-PARA.\n       COPY STMTS.\n           STOP RUN.\n";

        let repo = Repo::new("cobol-splice-copy");
        // The isolated HOME lives outside the scanned repo (suite install).
        let home = repo
            .root
            .parent()
            .unwrap()
            .join(format!("apg-cobol-splice-copy-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        repo.write(
            ".gitignore",
            "/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        );
        repo.write("A.cob", PROG_A);
        repo.write("B.cob", PROG_B);
        repo.write("lib/STMTS.cpy", "           DISPLAY 'S'.\n");
        repo.commit_all("init source");

        // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
        repo.strip_fixture_config();
        apg_cli(&repo.root, &home_s, &["init", "."]);
        // `project start` branches off a clean default, so the copybook
        // search is committed with the scaffold.
        cobol_lib_copy_path(&repo.root);
        repo.commit_all("apg init");
        // Main's full scan: the branch DB is seeded from it on `project start`.
        scan_log(&repo.root, &home_s, &[]);
        assert_copy_edges("main full scan", &uses_rows(&repo.root, &home_s));

        seed_start_item(&repo.root, "demo");
        apg_cli(&repo.root, &home_s, &["project", "start", "demo"]);
        let wt = repo.root.join("apg").join(".worktrees").join("demo");
        assert_copy_edges("branch seed", &uses_rows(&wt, &home_s));

        // (1) Copybook-only edit: the re-scan spawns only the cobol frontend,
        // splices, and keeps both copy edges to the statement-only copybook.
        std::fs::write(
            wt.join("lib/STMTS.cpy"),
            "           DISPLAY 'S'.\n           DISPLAY 'T'.\n",
        )
        .unwrap();
        wt_commit(
            &wt,
            &["lib/STMTS.cpy"],
            "append a statement to the copybook",
        );
        let log1 = scan_log(&wt, &home_s, &[]);
        assert_cobol_splice("copybook re-scan", &log1);
        let after_copybook = uses_rows(&wt, &home_s);
        assert_copy_edges("copybook rescan", &after_copybook);

        // (2) Program-only edit to A.cob: the re-scan spawns only the cobol
        // frontend and splices again, and B's copy edge is untouched.
        std::fs::write(
            wt.join("A.cob"),
            PROG_A.replace(
                "       COPY STMTS.",
                "           DISPLAY 'A'.\n       COPY STMTS.",
            ),
        )
        .unwrap();
        wt_commit(&wt, &["A.cob"], "edit only the first program");
        let log2 = scan_log(&wt, &home_s, &[]);
        assert_cobol_splice("program re-scan", &log2);
        let after_program = uses_rows(&wt, &home_s);
        assert_copy_edges("program rescan", &after_program);
        assert_eq!(
            only_progb(&after_copybook),
            only_progb(&after_program),
            "B's copy edge must be untouched by an A-only edit"
        );

        // (3) The post-scan state equals a `--force` full rebuild.
        let log3 = scan_log(&wt, &home_s, &["--force"]);
        assert!(
            !spliced(&log3),
            "--force must full-rebuild, not splice: {log3}"
        );
        assert_eq!(
            after_program,
            uses_rows(&wt, &home_s),
            "post-scan copy edges must equal a --force rebuild"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A program Struct's Struct-to-File `copy` Uses edge to
    /// a statement-only copybook survives a spec-only delta rescan: the
    /// changed-tree incremental scan spawns only the json structural frontend
    /// (the hand-written node file's language — cobol and every other installed
    /// frontend are skipped and their facts reused), so the copy edges survive
    /// from the reused cobol cached facts. The re-emitted one-target scope no
    /// longer fires the whole-base scope gate, but the scan still cannot
    /// splice: the new `global.constraint.cobol-warm-copy` authored row is
    /// absent from the seed database, so `seed_checked` refuses with
    /// `UnrepresentedAuthored` and the full-load fallback re-assembles the full
    /// graph — equal to the full scan and to a `--force` rebuild.
    ///
    /// Scratch /tmp repo + candidate binary + spawned cobol frontend: real I/O,
    /// so this is `#[ignore]`d e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/cobol frontend/db.lbug); run via cargo test-e2e"]
    fn copy_uses_edge_survives_a_warm_full_load_reassembly() {
        use apg::testutil::Repo;

        const PROG_A: &str = "       IDENTIFICATION DIVISION.\n       PROGRAM-ID. PROGA.\n       PROCEDURE DIVISION.\n       MAIN-PARA.\n       COPY STMTS.\n           STOP RUN.\n";
        const PROG_B: &str = "       IDENTIFICATION DIVISION.\n       PROGRAM-ID. PROGB.\n       PROCEDURE DIVISION.\n       MAIN-PARA.\n       COPY STMTS.\n           STOP RUN.\n";
        let scan = |dir: &Path, home: &str, extra: &[&str]| -> String {
            cobol_lib_copy_path(dir);
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_ok(dir, home, &args).stderr).into_owned()
        };
        let copy_rows = |dir: &Path, home: &str| {
            edge_lines(
                dir,
                home,
                "MATCH (a:Struct)-[r:Uses]->(b:File) RETURN a.fqn AS a, b.fqn AS b, r.properties AS p",
            )
        };
        let copy_p = serde_json::json!("{\"kind\":\"copy\"}").to_string();
        let assert_copy = |label: &str, rows: &[String]| {
            assert_eq!(
                rows.len(),
                2,
                "{label}: one copy edge per program: {rows:#?}"
            );
            for prog in ["PROGA", "PROGB"] {
                assert!(
                    rows.iter().any(|r| r.contains(prog)
                        && r.contains(" -> lib/STMTS.cpy ")
                        && r.ends_with(&copy_p)),
                    "{label}: {prog} -> lib/STMTS.cpy kind=copy: {rows:#?}"
                );
            }
            assert!(
                rows.iter().all(|r| !r.ends_with(" null")),
                "{label}: NULL properties: {rows:#?}"
            );
        };

        let repo = Repo::new("cobol-warm-copy");
        let home = sibling_home(&repo, "cobol-warm-copy");
        let home_s = home.to_str().unwrap().to_string();
        repo.write(
            ".gitignore",
            "/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        );
        repo.write("A.cob", PROG_A);
        repo.write("B.cob", PROG_B);
        repo.write("lib/STMTS.cpy", "           DISPLAY 'S'.\n");
        repo.commit_all("init source");
        // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
        repo.strip_fixture_config();
        apg_ok(&repo.root, &home_s, &["init", "."]);
        // `project start` branches off a clean default, so the copybook
        // search is committed with the scaffold.
        cobol_lib_copy_path(&repo.root);
        repo.commit_all("apg init");
        scan(&repo.root, &home_s, &[]);
        seed_start_item(&repo.root, "demo");
        apg_ok(&repo.root, &home_s, &["project", "start", "demo"]);
        let wt = repo.root.join("apg").join(".worktrees").join("demo");

        // (1) Full scan: both programs hold their kind=copy edge.
        scan(&wt, &home_s, &["--force"]);
        let full = copy_rows(&wt, &home_s);
        assert_copy("(1) full scan", &full);

        // (2) A spec-only delta (one hand-written durable node file, no COBOL
        // change): the node file's `.json` language selects only the json
        // structural frontend (cobol and the other installed frontends are
        // skipped and their facts reused), and the re-emitted one-target scope
        // does not cover the whole base. The new authored Constraint row is
        // absent from the seed database, so the seed guard refuses
        // (`UnrepresentedAuthored`) and the full-load fallback re-assembles the
        // full graph — both copy edges survive from the reused cobol cached
        // facts.
        let layers_dir = wt.join("apg/layers/global/constraint");
        std::fs::create_dir_all(&layers_dir).unwrap();
        std::fs::write(
            layers_dir.join("cobol-warm-copy.json"),
            "{\n  \"layer\": \"global\",\n  \"type\": \"constraint\",\n  \"name\": \"cobol-warm-copy\",\n  \"body\": \"A spec-only rescan re-assembles from cached facts.\"\n}\n",
        )
        .unwrap();
        let log2 = scan(&wt, &home_s, &[]);
        for line in [
            "[scan] incremental:",
            "[scan] running json frontend",
            "[load] splice: rebuild-scan `splice`: previous db.lbug does not represent the assembled graph's authored/transient rows",
            "[load] full-load fallback: re-assembling the full graph",
        ] {
            assert!(log2.contains(line), "(2) log must contain `{line}`: {log2}");
        }
        assert!(
            !log2.contains("[scan] running cobol frontend"),
            "(2) the spec-only delta must skip the cobol frontend and reuse its facts: {log2}"
        );
        assert!(
            !log2
                .contains("[load] full-load fallback: re-emitted file scope covers the whole base")
                && !log2.contains("full load skipped")
                && log2.contains("[load] writing parquet load files"),
            "(2) the seed-guard spec-only delta must full-load, never splice: {log2}"
        );
        assert!(
            !log2.contains("no changed targets"),
            "(2) the changed-tree scan must not skip the changed language: {log2}"
        );
        let warm = copy_rows(&wt, &home_s);
        assert_copy("(2) warm reassembly", &warm);
        assert_eq!(warm, full, "(2) warm rows equal the full scan");
        scan(&wt, &home_s, &["--force"]);
        assert_eq!(copy_rows(&wt, &home_s), warm, "(2) --force rows");

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// SQL Uses-edge `kind` properties survive a per-language delta re-scan —
    /// the `Other.sql`-only edit spawns only the sql frontend (the `.sqlproj`
    /// xml and misc `.gitignore`/`.gitattributes` skipped and reused) and takes
    /// the splice path, never the whole-base full-load fallback — and the warm
    /// cached-fact reassembly (`splice_cached` behind a missing seed db.lbug),
    /// each equal to the full scan and a `--force` rebuild; and a property-less
    /// Rust Uses edge stores exactly `"{}"` (never `""`/NULL) after a Rust-only
    /// delta rescan (only the rust frontend spawned, Cargo.toml toml and misc
    /// skipped and reused, the splice path taken), byte-equal to a `--force`
    /// rebuild.
    ///
    /// Scratch /tmp repos + candidate binary + spawned sql/rust frontends:
    /// real I/O, so this is `#[ignore]`d e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/sql frontend/db.lbug); run via cargo test-e2e"]
    fn sql_uses_edge_properties_survive_splice_and_warm_reassembly() {
        use apg::testutil::{Repo, wt_commit};

        const SQLPROJ: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Project DefaultTargets=\"Build\" ToolsVersion=\"4.0\" xmlns=\"http://schemas.microsoft.com/developer/msbuild/2003\">\n  <PropertyGroup>\n    <Name>Db</Name>\n    <DefaultSchema>dbo</DefaultSchema>\n  </PropertyGroup>\n  <ItemGroup>\n    <Build Include=\"*.sql\" />\n  </ItemGroup>\n</Project>\n";
        let sql_scan = |dir: &Path, home: &str, extra: &[&str]| -> String {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_ok(dir, home, &args).stderr).into_owned()
        };
        // An edge line `<from> -> <to> <p>` whose ends match and whose raw
        // properties are the JSON string `{"kind":"<kind>"}`.
        let has = |rows: &[String], from: &str, to: &str, kind: &str| {
            let p = serde_json::json!(format!("{{\"kind\":\"{kind}\"}}")).to_string();
            rows.iter().any(|r| {
                r.split_once(" -> ")
                    .and_then(|(a, rest)| rest.split_once(' ').map(|(b, q)| (a, b, q)))
                    .is_some_and(|(a, b, q)| a.ends_with(from) && b.ends_with(to) && q == p)
            })
        };

        // ---- SQL ----
        let repo = Repo::new("sql-splice-props");
        let home = sibling_home(&repo, "sql-splice-props");
        let home_s = home.to_str().unwrap().to_string();
        repo.write(
            ".gitignore",
            "/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        );
        repo.write("Db/Db.sqlproj", SQLPROJ);
        repo.write(
            "Db/Orders.sql",
            "CREATE TABLE dbo.Orders\n(\n    Id INT NOT NULL,\n    Total INT NULL\n)\nGO\n",
        );
        repo.write(
            "Db/AddOrder.sql",
            "CREATE PROCEDURE dbo.AddOrder\nAS\n    INSERT INTO dbo.Orders (Id, Total) VALUES (1, 2)\nGO\n",
        );
        repo.write(
            "Db/vOrders.sql",
            "CREATE VIEW dbo.vOrders\nAS\n    SELECT Id, Total FROM dbo.Orders\nGO\n",
        );
        repo.write("Db/Other.sql", "CREATE TABLE dbo.Other (Id INT)\nGO\n");
        repo.commit_all("init source");
        // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
        repo.strip_fixture_config();
        apg_ok(&repo.root, &home_s, &["init", "."]);
        repo.commit_all("apg init");
        sql_scan(&repo.root, &home_s, &[]);
        seed_start_item(&repo.root, "demo");
        apg_ok(&repo.root, &home_s, &["project", "start", "demo"]);
        let wt = repo.root.join("apg").join(".worktrees").join("demo");

        // (1) Full scan: the write and read edges carry their kind.
        sql_scan(&wt, &home_s, &["--force"]);
        let full = sql_uses_rows(&wt, &home_s);
        assert!(
            has(&full, ".dbo.AddOrder", ".dbo.Orders", "write"),
            "(1) AddOrder -> Orders kind=write: {full:#?}"
        );
        assert!(
            has(&full, ".dbo.vOrders", ".dbo.Orders", "read"),
            "(1) vOrders -> Orders kind=read: {full:#?}"
        );
        assert!(
            full.iter().all(|r| !r.ends_with(" null")),
            "(1) NULL properties: {full:#?}"
        );

        // (2) Other.sql-only edit: only the sql frontend spawns (xml/misc
        // skipped and reused), the delta splices, and every edge's properties
        // survive.
        std::fs::write(
            wt.join("Db/Other.sql"),
            "CREATE TABLE dbo.Other (Id INT, Name INT)\nGO\n",
        )
        .unwrap();
        wt_commit(&wt, &["Db/Other.sql"], "edit only Other.sql");
        let log2 = sql_scan(&wt, &home_s, &[]);
        assert!(
            log2.contains("[scan] running sql frontend")
                && !log2.contains("[scan] running xml frontend")
                && !log2.contains("[scan] running misc frontend"),
            "(2) the Other.sql-only edit must spawn only the sql frontend; xml and misc are \
             skipped and reused: {log2}"
        );
        assert!(
            log2.contains("[load] splice:") && log2.contains("full load skipped"),
            "(2) the re-emitted sql scope no longer covers the whole base, so the delta must \
             splice: {log2}"
        );
        assert!(
            !log2.contains("[load] full-load fallback")
                && !log2.contains("[load] writing parquet load files"),
            "(2) the spliced delta must never take a full load: {log2}"
        );
        assert_eq!(sql_uses_rows(&wt, &home_s), full, "(2) rescan rows");
        sql_scan(&wt, &home_s, &["--force"]);
        assert_eq!(sql_uses_rows(&wt, &home_s), full, "(2) --force rows");

        // (3) Drop the seed db.lbug, keep the fact store: the cached-fact
        // reassembly full-loads with the same properties.
        std::fs::remove_file(wt.join("apg/.trans/db.lbug")).unwrap();
        let log3 = sql_scan(&wt, &home_s, &[]);
        assert!(
            log3.contains("[scan] warm cache:")
                || log3.contains("[scan] incremental: 0 target file(s)"),
            "(3) must assemble from the warm fact store: {log3}"
        );
        assert!(
            log3.contains("[load] splice: no previous db.lbug to seed from — full load"),
            "(3) the dropped seed must force the full load: {log3}"
        );
        let warm = sql_uses_rows(&wt, &home_s);
        assert_eq!(warm, full, "(3) warm reassembly rows");
        assert!(
            warm.iter().all(|r| !r.ends_with(" null")),
            "(3) NULL properties: {warm:#?}"
        );

        // ---- Rust: a property-less Uses edge is exactly "{}" ----
        let rrepo = Repo::new("rust-splice-props");
        let rhome = sibling_home(&rrepo, "rust-splice-props");
        let rhome_s = rhome.to_str().unwrap().to_string();
        rrepo.write(
            ".gitignore",
            "Cargo.lock\n/target\n**/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        );
        rrepo.write(
            "Cargo.toml",
            "[package]\nname = \"splice-props\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        let lib = "pub struct Item;\n\npub fn make() -> Item {\n    Item\n}\n";
        rrepo.write("src/lib.rs", lib);
        rrepo.commit_all("init source");
        // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
        rrepo.strip_fixture_config();
        apg_ok(&rrepo.root, &rhome_s, &["init", "."]);
        rrepo.commit_all("apg init");
        let rscan = |dir: &Path, extra: &[&str]| -> String {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_ok(dir, &rhome_s, &args).stderr).into_owned()
        };
        rscan(&rrepo.root, &[]);
        seed_start_item(&rrepo.root, "demo");
        apg_ok(&rrepo.root, &rhome_s, &["project", "start", "demo"]);
        let rwt = rrepo.root.join("apg").join(".worktrees").join("demo");
        rscan(&rwt, &["--force"]);
        std::fs::write(
            rwt.join("src/lib.rs"),
            lib.replace("    Item\n", "    let item = Item;\n    item\n"),
        )
        .unwrap();
        wt_commit(&rwt, &["src/lib.rs"], "body-only edit of make");
        let rlog = rscan(&rwt, &[]);
        assert!(
            rlog.contains("[scan] running rust frontend")
                && !rlog.contains("[scan] running toml frontend")
                && !rlog.contains("[scan] running misc frontend"),
            "(4) the one-file Rust edit must spawn only the rust frontend; toml and misc are \
             skipped and reused: {rlog}"
        );
        assert!(
            rlog.contains("[load] splice:") && rlog.contains("full load skipped"),
            "(4) the re-emitted rust scope no longer covers the whole base, so the delta must \
             splice: {rlog}"
        );
        assert!(
            !rlog.contains("[load] full-load fallback")
                && !rlog.contains("[load] writing parquet load files"),
            "(4) the spliced delta must never take a full load: {rlog}"
        );
        let raw = "MATCH (a:Function)-[r:Uses]->(b:Struct) WHERE a.fqn STARTS WITH 'rust.' RETURN a.fqn AS a, b.fqn AS b, r.properties AS p";
        let rows = edge_lines(&rwt, &rhome_s, raw);
        assert!(
            rows.iter()
                .any(|r| r.contains(".make -> ") && r.contains(".Item ")),
            "(4) make -> Item Uses edge: {rows:#?}"
        );
        assert!(
            rows.iter().all(|r| r.ends_with(" \"{}\"")),
            "(4) every property-less value must be exactly \"{{}}\": {rows:#?}"
        );
        rscan(&rwt, &["--force"]);
        assert_eq!(edge_lines(&rwt, &rhome_s, raw), rows, "(4) --force rows");

        for p in [&repo.root, &home, &rrepo.root, &rhome] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    /// The CROSS-CUT reference lifecycle. A delta scan
    /// re-emits only the changed crate, so a re-emitted unit's call to a symbol
    /// that lives only in the seeded (unchanged) crate is emitted by the
    /// frontend as a `Calls`/`UnresolvedCall` naming the target's canonical FQN.
    /// The one-file Rust edit spawns only the rust frontend (the toml manifests
    /// and misc `.gitignore`/`.gitattributes` streams skipped and reused) and
    /// the re-emitted scope no longer covers the whole base, so the CLI delta
    /// takes the splice path instead of the whole-base full-load fallback; the
    /// published `db.lbug` carries the same resolved `Calls` edge and unknown
    /// unresolved target a full rebuild produces. The direct splice apply in
    /// part (2) hands the target-only delta graph to the splice
    /// exactly as `finalize_delta_graph` leaves it: `finalize_delta_graph`'s
    /// edge is DANGLING (no node for the seed-only target), and the splice's
    /// `endpoint_label` (delta graph first, else the seeded DB) plus
    /// `pair_allowed` (Calls is Function→Function only) lands it against the
    /// seed. A genuinely unknown target (`ghost_target`, absent from both code
    /// universes) stays unresolved. A still-planned target, handed to the
    /// splice exactly as `finalize_delta_graph` leaves it (an `UnresolvedTarget`
    /// placeholder row, never a real declaration), also stays unresolved and
    /// keeps the seed's `status: planned` row.
    ///
    /// Scratch /tmp repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); a real rust-frontend build +
    /// scan and a real `db.lbug` are real I/O, so this is `#[ignore]`d e2e
    /// (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/rust frontend/db.lbug); run via cargo test-e2e"]
    fn delta_cross_cut_reference_publishes_a_resolved_calls_edge() {
        use apg::testutil::{ApgCommand, Repo, wt_commit};

        const CALLER: &str = "rust.app.edit.caller";
        const HELPER: &str = "rust.helperlib.helper";
        const GHOST: &str = "ghost_target";

        /// One `apg` invocation in `dir` with an isolated `HOME`; fails loudly on
        /// a non-zero exit.
        fn apg_cli(dir: &Path, home: &str, args: &[&str]) -> std::process::Output {
            let out = ApgCommand::new(args).cwd(dir).env("HOME", home).output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        }

        /// `apg scan .` (plus `extra`) in `dir`; returns its
        /// stderr log (the `[load]` decision lines).
        fn scan_log(dir: &Path, home: &str, extra: &[&str]) -> String {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_cli(dir, home, &args).stderr).into_owned()
        }

        /// True only when the splice published: the success line ends in
        /// `full load skipped` (the fallbacks also print `[load] splice:`).
        fn spliced(log: &str) -> bool {
            log.contains("full load skipped")
        }

        /// The DB's `(caller, callee)` Function→Function `Calls` rows.
        fn calls_rows(dir: &Path, home: &str) -> BTreeSet<(String, String)> {
            let cypher = "MATCH (a:Function)-[:Calls]->(b:Function) RETURN a.fqn AS a, b.fqn AS b";
            let out = apg_cli(dir, home, &["query", "--json", cypher]);
            let rows: Vec<serde_json::Value> =
                serde_json::from_slice(&out.stdout).expect("json rows");
            rows.iter()
                .map(|r| {
                    (
                        r["a"].as_str().unwrap().to_string(),
                        r["b"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        }

        /// The DB's `(source, target, category)` Function→UnresolvedTarget
        /// `UnresolvedCall` rows.
        fn unresolved_call_rows(dir: &Path, home: &str) -> BTreeSet<(String, String, String)> {
            let cypher = "MATCH (a:Function)-[:UnresolvedCall]->(u:UnresolvedTarget) \
                          RETURN a.fqn AS a, u.fqn AS u, u.category AS c";
            let out = apg_cli(dir, home, &["query", "--json", cypher]);
            let rows: Vec<serde_json::Value> =
                serde_json::from_slice(&out.stdout).expect("json rows");
            rows.iter()
                .map(|r| {
                    (
                        r["a"].as_str().unwrap().to_string(),
                        r["u"].as_str().unwrap().to_string(),
                        r["c"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        }

        // ---- (1) Real scratch repo: the per-language delta spliced ----------
        let repo = Repo::new("p1-cross-cut-reference");
        // The isolated HOME lives outside the scanned repo (suite install).
        let home = repo
            .root
            .parent()
            .unwrap()
            .join(format!("apg-p1-cross-cut-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A two-crate workspace: the edit touches `app` only, so the emission
        // filter re-emits the WHOLE `app` crate and leaves `helperlib` — and the
        // `helper` its `caller` calls — in the seeded copy alone (the delta graph
        // carries no node for it). `Cargo.lock`/`target` stay ignored so the tree
        // remains clean for `project start`.
        repo.write(
            ".gitignore",
            "Cargo.lock\n/target\n**/target\napg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        );
        repo.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\", \"helperlib\"]\nresolver = \"2\"\n",
        );
        repo.write(
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nhelperlib = { path = \"../helperlib\" }\n",
        );
        repo.write("app/src/lib.rs", "pub mod edit;\n");
        repo.write("app/src/edit.rs", "pub fn caller() -> i32 {\n    0\n}\n");
        repo.write(
            "helperlib/Cargo.toml",
            "[package]\nname = \"helperlib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        repo.write(
            "helperlib/src/lib.rs",
            "pub fn helper() -> i32 {\n    0\n}\n",
        );
        repo.commit_all("init source");

        // Fresh-only `apg init` refuses the `Repo::new`-seeded config; strip it first.
        repo.strip_fixture_config();
        apg_cli(&repo.root, &home_s, &["init", "."]);
        repo.commit_all("apg init");
        let main_log = scan_log(&repo.root, &home_s, &[]);
        assert!(
            main_log.contains("[load] writing parquet load files"),
            "main's cold scan must full-load: {main_log}"
        );
        seed_start_item(&repo.root, "demo");
        apg_cli(&repo.root, &home_s, &["project", "start", "demo"]);
        let wt = repo.root.join("apg").join(".worktrees").join("demo");
        assert!(wt.is_dir(), "the project worktree must exist");

        // The ONE-FILE edit: `app`'s re-emitted `caller` now calls `helperlib`'s
        // unchanged `helper` across the crate cut, plus a genuinely unknown
        // function (absent from both code universes).
        std::fs::write(
            wt.join("app/src/edit.rs"),
            "pub fn caller() -> i32 {\n    helperlib::helper() + ghost_target()\n}\n",
        )
        .unwrap();
        wt_commit(&wt, &["app/src/edit.rs"], "call the unchanged crate helper");

        // The one-file Rust edit spawns only the rust frontend (the toml
        // manifests and misc `.gitignore`/`.gitattributes` skipped and reused)
        // and splices — the re-emitted rust scope does not cover the whole base.
        let splice_log = scan_log(&wt, &home_s, &[]);
        assert!(
            splice_log.contains("[scan] running rust frontend")
                && !splice_log.contains("[scan] running toml frontend")
                && !splice_log.contains("[scan] running misc frontend"),
            "the one-file Rust edit must spawn only the rust frontend; toml and misc are \
             skipped and reused: {splice_log}"
        );
        assert!(
            spliced(&splice_log) && splice_log.contains("[load] splice:"),
            "the re-emitted rust scope no longer covers the whole base, so the delta must \
             splice: {splice_log}"
        );
        assert!(
            !splice_log.contains("[load] full-load fallback")
                && !splice_log.contains("[load] writing parquet load files"),
            "the spliced delta must never take a full load: {splice_log}"
        );

        // The splice published the cross-cut resolved edge against the seed.
        let splice_calls = calls_rows(&wt, &home_s);
        assert!(
            splice_calls.contains(&(CALLER.to_string(), HELPER.to_string())),
            "the splice must publish the cross-cut `Calls` edge to the seed-only helper: \
             {splice_calls:?}"
        );

        // The genuinely unknown target stayed unresolved (never a resolved call).
        let splice_unres = unresolved_call_rows(&wt, &home_s);
        assert!(
            splice_unres.contains(&(CALLER.to_string(), GHOST.to_string(), "unknown".to_string())),
            "a genuinely unknown target must stay unresolved: {splice_unres:?}"
        );
        assert!(
            !splice_unres
                .iter()
                .any(|(from, to, _)| from == CALLER && to == HELPER),
            "the cross-cut target must be RESOLVED, not left unresolved: {splice_unres:?}"
        );

        // The spliced DB equals a `--force` full rebuild of the same tree.
        let force_log = scan_log(&wt, &home_s, &["--force"]);
        assert!(
            !spliced(&force_log),
            "--force must full-rebuild, not splice: {force_log}"
        );
        assert!(
            force_log.contains("[load] writing parquet load files"),
            "--force must run the full load: {force_log}"
        );
        assert_eq!(
            calls_rows(&wt, &home_s),
            splice_calls,
            "the spliced `Calls` rows must equal a full rebuild"
        );
        assert_eq!(
            unresolved_call_rows(&wt, &home_s),
            splice_unres,
            "the spliced unresolved rows must equal a full rebuild"
        );

        // ---- (2) Fixture: the still-planned target stays unresolved ---------
        // The splice is handed the target-only delta graph EXACTLY as
        // `finalize_delta_graph` leaves it: the cross-cut `Calls` edge is
        // dangling (no node for the seed-only helper), while a still-planned and
        // a genuinely unknown target keep their `UnresolvedTarget` placeholder
        // row and their `UnresolvedCall` edge.
        let mut fixture = SeedFixture::new("cross-cut-reference");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();
        let module = || Node {
            kind: NodeKind::Module,
            ..Node::default()
        };

        // The seeded full tree: `a.go` owns the caller, `b.go` the unchanged
        // helper the caller now calls across the cut; the planned Function and
        // the external target are the not-yet-real references.
        let mut prev = Graph::default();
        prev.nodes.insert("m".into(), module());
        prev.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 40));
        prev.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        prev.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 10));
        prev.nodes
            .insert("m.B.g".into(), located(NodeKind::Function, &b, 2, 10));
        prev.nodes.insert(
            "m.Planned.p".into(),
            Node {
                kind: NodeKind::Function,
                name: Some("p".into()),
                status: Some("planned".into()),
                ..Node::default()
            },
        );
        prev.nodes.insert(
            "ext.Unknown".into(),
            Node {
                kind: NodeKind::UnresolvedTarget,
                category: Some("external".into()),
                ..Node::default()
            },
        );
        prev.contains.insert(("m".into(), a.clone()));
        prev.contains.insert(("m".into(), b.clone()));
        prev.contains.insert((a.clone(), "m.A.f".into()));
        prev.contains.insert((b.clone(), "m.B.g".into()));
        prev.unresolved_calls
            .insert(("m.A.f".into(), "ext.Unknown".into(), String::new()));
        prev.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
        );
        build_db(&prev_path, &prev);
        fixture.start();

        // The target-only delta graph (only `a.go` re-emitted) as the finalizer
        // leaves it: the `Calls` edge has no target node, and both unresolved
        // targets keep their placeholder row.
        let mut delta = Graph::default();
        delta.nodes.insert("m".into(), module());
        delta
            .nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 45));
        delta
            .nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 12));
        delta.nodes.insert(
            "m.Planned.p".into(),
            Node {
                kind: NodeKind::UnresolvedTarget,
                ..Node::default()
            },
        );
        delta.nodes.insert(
            "ext.Unknown".into(),
            Node {
                kind: NodeKind::UnresolvedTarget,
                category: Some("external".into()),
                ..Node::default()
            },
        );
        delta.contains.insert(("m".into(), a.clone()));
        delta.contains.insert((a.clone(), "m.A.f".into()));
        delta.calls.insert(("m.A.f".into(), "m.B.g".into()));
        delta
            .unresolved_calls
            .insert(("m.A.f".into(), "m.Planned.p".into(), String::new()));
        delta
            .unresolved_calls
            .insert(("m.A.f".into(), "ext.Unknown".into(), String::new()));
        delta.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };
        let targets: BTreeSet<String> = [a.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        seeded
            .apply(&SpliceDelta {
                graph: &delta,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();
        publish(seeded).unwrap();

        let db = Database::new(&prev_path, fixture_db_config().read_only(true)).unwrap();
        let conn = Connection::new(&db).unwrap();
        let (names, rows) = query_rows(
            &conn,
            "MATCH (a:Function)-[:Calls]->(b:Function) RETURN a.fqn AS a, b.fqn AS b",
        )
        .unwrap();
        let ai = column_index(&names, "a").unwrap();
        let bi = column_index(&names, "b").unwrap();
        let calls: BTreeSet<(String, String)> =
            rows.iter().map(|r| (cell(r, ai), cell(r, bi))).collect();
        assert!(
            calls.contains(&("m.A.f".to_string(), "m.B.g".to_string())),
            "the dangling cross-cut edge must land against the seed: {calls:?}"
        );

        let (names, rows) = query_rows(
            &conn,
            "MATCH (a:Function)-[:UnresolvedCall]->(u:UnresolvedTarget) \
             RETURN a.fqn AS a, u.fqn AS u",
        )
        .unwrap();
        let ai = column_index(&names, "a").unwrap();
        let ui = column_index(&names, "u").unwrap();
        let unresolved: BTreeSet<(String, String)> =
            rows.iter().map(|r| (cell(r, ai), cell(r, ui))).collect();
        assert!(
            unresolved.contains(&("m.A.f".to_string(), "m.Planned.p".to_string())),
            "a still-planned target must stay unresolved: {unresolved:?}"
        );
        assert!(
            unresolved.contains(&("m.A.f".to_string(), "ext.Unknown".to_string())),
            "a genuinely unknown target must stay unresolved: {unresolved:?}"
        );

        let (names, rows) = query_rows(
            &conn,
            "MATCH (n:Function) RETURN n.fqn AS fqn, n.status AS status",
        )
        .unwrap();
        let fi = column_index(&names, "fqn").unwrap();
        let si = column_index(&names, "status").unwrap();
        let status: BTreeMap<String, String> =
            rows.iter().map(|r| (cell(r, fi), cell(r, si))).collect();
        assert_eq!(
            status.get("m.B.g").map(String::as_str),
            Some(""),
            "the seed-only helper row must survive the splice: {status:?}"
        );
        assert_eq!(
            status.get("m.Planned.p").map(String::as_str),
            Some("planned"),
            "the still-planned seed row must never be realized: {status:?}"
        );
        drop(conn);
        drop(db);

        let unresolved_targets = unresolved_rows(&prev_path);
        assert!(
            unresolved_targets.contains(&("m.Planned.p".to_string(), String::new())),
            "the still-planned target keeps its UnresolvedTarget row: {unresolved_targets:?}"
        );
        assert!(
            unresolved_targets.contains(&("ext.Unknown".to_string(), "external".to_string())),
            "the unknown target keeps its categorized UnresolvedTarget row: {unresolved_targets:?}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An UNCHANGED authored spec that targets
    /// SEED-ONLY code must survive a per-language delta rescan.
    ///
    /// A scratch /tmp Go repo carries a `Note` whose `details` edge and a
    /// `Component` whose `implemented-by` edge both name `go.scratch/b.Foo` —
    /// a real Function the delta scan does NOT target (the edit touches
    /// `a/a.go` only). It also ships one `.opencode/agents/` definition and a
    /// branch-local plan whose `Task` is assigned to that agent, so the
    /// captured `Agent` roster is the far endpoint of a `Task`→`Agent`
    /// `AssignedTo` row.
    /// The fixture first full-scans the tree so the seed
    /// `db.lbug` records both authored/transient nodes AND their code-targeted
    /// edges. The one-file body edit maps to the go language only, so the
    /// changed-tree scan spawns only the go frontend (go.mod toml, misc
    /// `.gitignore` and the agent definition skipped and reused) and the
    /// re-emitted go scope no longer covers the whole base, so the delta
    /// splices instead of taking the whole-base full-load fallback. The
    /// published `db.lbug` must still carry every authored→seed-only-code edge
    /// and the `Task`→`Agent` assignment, exactly as a `--force` full rebuild of
    /// the same tree does.
    ///
    /// A later one-file delta EDITS the agent definition: `.opencode/agents/`
    /// maps to the agent language, so the agent frontend spawns and re-emits it
    /// into the target spool, the splice lands it and the ingestor must not
    /// admit a second, stale record for the same FQN (which panics on a
    /// duplicate project node), and the published `Agent` row must equal a
    /// `--force` rebuild's.
    ///
    /// Scratch /tmp repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); a real Go frontend scan, real
    /// `db.lbug` files and a real git checkout are real I/O, so this is
    /// `#[ignore]`d e2e (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/db.lbug/git); run via cargo test-e2e"]
    fn delta_retains_authored_code_target_edges_without_a_full_load() {
        use apg::schema::Record;
        use apg::testutil::{ApgCommand, Repo};

        /// The seed-only Function the authored edges name: the Go module is
        /// `scratch` and `Foo` lives in package `b`, so the module FQN is
        /// `go.scratch/b`.
        const TARGET: &str = "go.scratch/b.Foo";
        const NOTE: &str = "implementation.note.foo-note";
        const COMPONENT: &str = "solution.component.foo-cmp";
        /// The fixture agent's FQN (its `implementer.md` file stem) and the plan
        /// task assigned to it.
        const AGENT: &str = "agent.implementer";
        const TASK: &str = "delta-authored/plan.phase-01.task-1";

        /// One `apg` invocation in `dir` with an isolated `HOME`; fails loudly on
        /// a non-zero exit.
        fn apg_cli(dir: &Path, home: &str, args: &[&str]) -> std::process::Output {
            let out = ApgCommand::new(args).cwd(dir).env("HOME", home).output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        }

        /// `apg scan .` (plus `extra`) in `dir`; returns its stderr log (the
        /// `[load]` decision lines).
        fn scan_log(dir: &Path, home: &str, extra: &[&str]) -> String {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_cli(dir, home, &args).stderr).into_owned()
        }

        /// True only when the splice published: the success line ends in
        /// `full load skipped` (the fallbacks also print `[load] splice:`).
        fn spliced(log: &str) -> bool {
            log.contains("full load skipped")
        }

        /// The JSON rows of one `apg query`.
        fn query_json(dir: &Path, home: &str, cypher: &str) -> Vec<serde_json::Value> {
            let out = apg_cli(dir, home, &["query", "--json", cypher]);
            serde_json::from_slice(&out.stdout).expect("json rows")
        }

        /// The DB's authored→seed-only-code edge rows for one rel table, as
        /// sorted `(from, to)` pairs.
        fn edge_rows(
            dir: &Path,
            home: &str,
            source_label: &str,
            table: &str,
        ) -> BTreeSet<(String, String)> {
            let cypher = format!(
                "MATCH (a:{source_label})-[:{table}]->(b:Function) \
                 RETURN a.fqn AS a, b.fqn AS b"
            );
            query_json(dir, home, &cypher)
                .iter()
                .map(|r| {
                    (
                        r["a"].as_str().unwrap().to_string(),
                        r["b"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        }

        /// The DB's `Task`→`Agent` `AssignedTo` rows, as sorted `(task, agent)`
        /// pairs.
        fn assigned_rows(dir: &Path, home: &str) -> BTreeSet<(String, String)> {
            query_json(
                dir,
                home,
                "MATCH (t:Task)-[:AssignedTo]->(a:Agent) RETURN t.fqn AS t, a.fqn AS a",
            )
            .iter()
            .map(|r| {
                (
                    r["t"].as_str().unwrap().to_string(),
                    r["a"].as_str().unwrap().to_string(),
                )
            })
            .collect()
        }

        /// The DB's `Agent` rows, as sorted `(fqn, path, start_line,
        /// end_line)` tuples — the whole row a full rebuild would write.
        fn agent_rows(dir: &Path, home: &str) -> BTreeSet<(String, String, String, String)> {
            query_json(
                dir,
                home,
                "MATCH (a:Agent) RETURN a.fqn AS fqn, a.path AS path, \
                 a.start_line AS start_line, a.end_line AS end_line",
            )
            .iter()
            .map(|r| {
                (
                    r["fqn"].as_str().unwrap().to_string(),
                    r["path"].as_str().unwrap().to_string(),
                    r["start_line"].as_str().unwrap().to_string(),
                    r["end_line"].as_str().unwrap().to_string(),
                )
            })
            .collect()
        }

        let repo = Repo::new("delta-authored-code-target");
        // The isolated HOME lives outside the scanned repo (suite install).
        let home = repo
            .root
            .parent()
            .unwrap()
            .join(format!("apg-delta-authored-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A Go module: `a.Leaf` is the file the edit touches; `b.Foo` is the
        // unchanged seed-only code the authored edges target.
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 1 }\n",
        );
        repo.write(
            "b/b.go",
            "package b\n\n// Foo is the untouched seed-only target.\nfunc Foo() int { return 2 }\n",
        );

        // The agent roster: one `.opencode/agents/` definition, emitted by the
        // agent frontend on the cold scan as `agent.implementer`.
        repo.write(
            ".opencode/agents/implementer.md",
            "# Implementer\n\nCore implementation.\n",
        );

        // The unchanged spec: an implementation-layer Note `details` and a
        // solution Component `implemented-by` both naming the seed-only
        // `b.Foo`. Code endpoints have no node file, so each edge carries only
        // its spec-side half.
        let apg_root = repo.apg_root();
        let mut note = apg::testutil::node("implementation", "note", "foo-note");
        note.body = "the note that details the seed-only target".to_string();
        note.out = vec![apg::testutil::out_edge("details", TARGET)];
        apg::layers::write_node(&apg_root, &note).unwrap();

        let mut comp = apg::testutil::node("solution", "component", "foo-cmp");
        comp.body = "the component that implements the seed-only target".to_string();
        comp.out = vec![apg::testutil::out_edge("implemented-by", TARGET)];
        apg::layers::write_node(&apg_root, &comp).unwrap();

        // The branch-local plan store (gitignored, so not part of the git delta
        // between the two scans): one task assigned to the fixture's agent.
        let plan_records = [
            Record::PlanPhase {
                fqn: "delta-authored/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "d".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: TASK.into(),
                title: "T".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "delta-authored/plan.phase-01".into(),
                to: TASK.into(),
                properties: NodeProperties::default(),
            },
            Record::AssignedTo {
                from: TASK.into(),
                to: AGENT.into(),
            },
        ];
        let plan_jsonl: String = plan_records
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect();
        let plans = apg_root.join(".trans").join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(plans.join("delta-authored.jsonl"), plan_jsonl).unwrap();

        repo.commit_all("source plus the unchanged authored spec");

        // (1) Cold full scan: the seed DB carries the authored rows AND their
        // edges onto the real `b.Foo` code row, plus the roster-assigned task.
        let cold_log = scan_log(&repo.root, &home_s, &[]);
        assert!(
            cold_log.contains("[load] writing parquet load files"),
            "the cold scan must full-load: {cold_log}"
        );
        assert!(
            !spliced(&cold_log),
            "the cold scan has no seed to splice: {cold_log}"
        );
        let expected_details: BTreeSet<(String, String)> = [(NOTE.to_string(), TARGET.to_string())]
            .into_iter()
            .collect();
        let expected_implemented: BTreeSet<(String, String)> =
            [(COMPONENT.to_string(), TARGET.to_string())]
                .into_iter()
                .collect();
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Note", "Details"),
            expected_details,
            "the seed must project the `Details` edge onto the seed-only `b.Foo`"
        );
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Component", "SpecImplementedBy"),
            expected_implemented,
            "the seed must project the `SpecImplementedBy` edge onto the seed-only `b.Foo`"
        );
        let expected_assigned: BTreeSet<(String, String)> = [(TASK.to_string(), AGENT.to_string())]
            .into_iter()
            .collect();
        assert_eq!(
            assigned_rows(&repo.root, &home_s),
            expected_assigned,
            "the seed must project the plan's `Task`→`Agent` `AssignedTo` row"
        );

        // (2) A ONE-FILE body edit to `a/a.go`: `b/b.go` and the authored spec
        // are unchanged. The changed path maps to the go language only, so only
        // the go frontend spawns (go.mod toml, misc `.gitignore` and the agent
        // definition skipped and reused) and the re-emitted go scope no longer
        // covers the whole base: the delta splices.
        repo.write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 42 }\n",
        );
        let inc_log = scan_log(&repo.root, &home_s, &[]);
        assert!(
            inc_log.contains("[scan] running go frontend")
                && !inc_log.contains("[scan] running toml frontend")
                && !inc_log.contains("[scan] running misc frontend")
                && !inc_log.contains("[scan] running agent frontend"),
            "the one-file Go edit must spawn only the go frontend; toml, misc and agent are \
             skipped and reused: {inc_log}"
        );
        assert!(
            spliced(&inc_log) && inc_log.contains("[load] splice:"),
            "the re-emitted go scope no longer covers the whole base, so the delta must \
             splice: {inc_log}"
        );
        assert!(
            !inc_log.contains("[load] full-load fallback")
                && !inc_log.contains("[load] writing parquet load files"),
            "the spliced delta must never take a full load: {inc_log}"
        );

        // (3) The published DB still carries every authored→seed-only-code edge,
        // the plan's `Task`→`Agent` assignment, and the seed-only code row
        // itself.
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Note", "Details"),
            expected_details,
            "the splice must retain the `Details` edge onto seed-only code"
        );
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Component", "SpecImplementedBy"),
            expected_implemented,
            "the splice must retain the `SpecImplementedBy` edge onto seed-only code"
        );
        assert_eq!(
            assigned_rows(&repo.root, &home_s),
            expected_assigned,
            "the splice must retain the `Task`→`Agent` `AssignedTo` row"
        );
        let surviving = query_json(
            &repo.root,
            &home_s,
            &format!("MATCH (n:Function {{fqn: '{TARGET}'}}) RETURN n.fqn AS fqn"),
        );
        assert_eq!(
            surviving.len(),
            1,
            "the seed-only target row must survive the splice rescan"
        );

        // (4) The full-rebuild reference: `--force` on the SAME tree carries
        // exactly the same authored→seed-only-code rows.
        let force_log = scan_log(&repo.root, &home_s, &["--force"]);
        assert!(
            !spliced(&force_log),
            "--force must full-rebuild, not splice: {force_log}"
        );
        assert!(
            force_log.contains("[load] writing parquet load files"),
            "--force must run the full load: {force_log}"
        );
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Note", "Details"),
            expected_details,
            "the spliced `Details` rows must equal a full rebuild's"
        );
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Component", "SpecImplementedBy"),
            expected_implemented,
            "the spliced `SpecImplementedBy` rows must equal a full rebuild's"
        );
        assert_eq!(
            assigned_rows(&repo.root, &home_s),
            expected_assigned,
            "the spliced `AssignedTo` row must equal a full rebuild's"
        );

        // (5) A CHANGED agent definition on a one-file delta rescan: the changed
        // `.opencode/agents/` path maps to the agent language, so the agent
        // frontend spawns and re-emits the definition into the target spool, the
        // splice lands it and the ingestor must NOT admit a second, stale record
        // for the same FQN (it panics on a duplicate project node). The fresh
        // record is the sole source of the row.
        repo.write(
            ".opencode/agents/implementer.md",
            "# Implementer\n\nEdited implementation guidance.\n",
        );
        let changed_log = scan_log(&repo.root, &home_s, &[]);
        assert!(
            changed_log.contains("[scan] running agent frontend")
                && !changed_log.contains("[scan] running go frontend"),
            "the changed agent definition must spawn only the agent frontend; go is \
             skipped and reused: {changed_log}"
        );
        assert!(
            spliced(&changed_log) && changed_log.contains("[load] splice:"),
            "the re-emitted agent scope no longer covers the whole base, so the delta must \
             splice: {changed_log}"
        );
        assert!(
            !changed_log.contains("[load] full-load fallback")
                && !changed_log.contains("[load] writing parquet load files"),
            "the spliced delta must never take a full load: {changed_log}"
        );
        assert!(
            !changed_log.contains("duplicate project node FQN"),
            "a changed agent definition must not re-admit its stale roster record: {changed_log}"
        );
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Note", "Details"),
            expected_details,
            "the agent-definition splice must retain the `Details` edge onto seed-only code"
        );
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Component", "SpecImplementedBy"),
            expected_implemented,
            "the agent-definition splice must retain the `SpecImplementedBy` edge onto \
             seed-only code"
        );
        assert_eq!(
            assigned_rows(&repo.root, &home_s),
            expected_assigned,
            "the agent-definition splice must retain the `Task`→`Agent` `AssignedTo` row"
        );
        let changed_agents = agent_rows(&repo.root, &home_s);
        assert!(
            changed_agents
                .iter()
                .any(|(fqn, path, ..)| fqn == AGENT && path == ".opencode/agents/implementer.md"),
            "the changed definition must be re-emitted as its `Agent` row: {changed_agents:?}"
        );

        // (6) The full-rebuild reference for the edited definition: the changed
        // definition's row and the authored→seed-only-code rows must equal what a
        // `--force` rebuild of the same tree writes.
        let changed_force_log = scan_log(&repo.root, &home_s, &["--force"]);
        assert!(
            !spliced(&changed_force_log),
            "--force must full-rebuild, not splice: {changed_force_log}"
        );
        assert_eq!(
            agent_rows(&repo.root, &home_s),
            changed_agents,
            "the spliced changed-definition `Agent` rows must equal a full rebuild's"
        );
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Note", "Details"),
            expected_details,
            "the agent-definition `Details` rows must equal a full rebuild's"
        );
        assert_eq!(
            edge_rows(&repo.root, &home_s, "Component", "SpecImplementedBy"),
            expected_implemented,
            "the agent-definition `SpecImplementedBy` rows must equal a full rebuild's"
        );
        assert_eq!(
            assigned_rows(&repo.root, &home_s),
            expected_assigned,
            "the agent-definition `AssignedTo` row must equal a full rebuild's"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Applying a **target-only** delta graph to a
    /// seeded copy must equal a full rebuild of the same tree **row by row on
    /// every table** — every code, authored and transient node table and every
    /// rel table, a lost or duplicated row included.
    ///
    /// The delta graph is the shape the incremental path really hands the
    /// splicer: the edited package `m`'s re-emitted units (`a.go` with the new
    /// `m.A.h`), the re-ingested authored/transient rows, the roster's `Agent`
    /// row, the new `Scan` head, and the cross-cut `Calls`/`Uses` rels whose far
    /// endpoint (`n.B.g` / `n.B.S`) lives only in the seed. The re-emission is
    /// package-granular, so the untouched package `n` is absent from the delta
    /// graph exactly as here; its seed rows and outgoing `Contains` rels must
    /// survive untouched. The splicer lands the dangling cross-cut rels against
    /// the seed (`endpoint_label` + `pair_allowed`), GCs the retired
    /// `UnresolvedTarget`, and refreshes the `Scan` row.
    ///
    /// The oracle enumerates every table `show_tables()` reports (NODE and REL
    /// alike) and serialises each row's full property tuple with its
    /// multiplicity — counts alone cannot catch a changed property or a
    /// duplicated rel (`domain.constraint.db-splice-equivalence`).
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn delta_graph_application_equals_a_full_rebuild_on_every_table() {
        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost OR
        /// duplicated row fails; the cells are the table's full property tuple
        /// in a stable (sorted) column order — never the internal storage id.
        fn every_table_snapshot(path: &Path) -> BTreeMap<String, usize> {
            let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (names, tables) =
                query_rows(&conn, "CALL show_tables() RETURN name, type").unwrap();
            let name_i = column_index(&names, "name").unwrap();
            let type_i = column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = cell(&table_row, name_i);
                let kind = cell(&table_row, type_i);
                let (tnames, trows) =
                    query_rows(&conn, &format!("CALL table_info('{table}') RETURN *")).unwrap();
                let prop_i = column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows.iter().map(|r| cell(r, prop_i)).collect();
                props.sort();
                let (_, rows) = if kind == "REL" {
                    // Every node table shares the `fqn` key, so an unlabelled
                    // rel endpoint always projects it; the rel's own declared
                    // properties follow.
                    let mut columns: Vec<String> = vec!["a.fqn".into(), "b.fqn".into()];
                    columns.extend(props.iter().map(|p| format!("r.`{p}`")));
                    query_rows(
                        &conn,
                        &format!("MATCH (a)-[r:{table}]->(b) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                } else {
                    let columns: Vec<String> = props.iter().map(|p| format!("n.`{p}`")).collect();
                    query_rows(
                        &conn,
                        &format!("MATCH (n:{table}) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                };
                for row in rows {
                    let mut cells = row;
                    // The rel's serialized-properties column decodes to the same
                    // empty map whether it is the canonical `{}` (a full load's
                    // scanned-code row) or the empty column the splice's `MERGE`
                    // leaves unset — `layers::properties_from_json` documents
                    // both as the code row's "no properties". Compare the
                    // canonical encoding so the oracle compares the stored
                    // semantics, not that one serialization detail.
                    if kind == "REL"
                        && let Some(i) = props.iter().position(|p| p == "properties")
                    {
                        cells[2 + i] =
                            properties_json(&properties_from_json(&cells[2 + i]).unwrap());
                    }
                    *out.entry(format!("{kind}:{table}:{}", cells.join("|")))
                        .or_default() += 1;
                }
            }
            drop(conn);
            drop(db);
            out
        }

        let mut fixture = SeedFixture::new("delta-graph-every-table");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/m/a.go".to_string();
        let b = "/x/n/b.go".to_string();

        let module = || Node {
            kind: NodeKind::Module,
            ..Node::default()
        };
        let language = || Node {
            kind: NodeKind::Language,
            ..Node::default()
        };

        /// The seed side of the tier-4 agent scaffolding: the `agent` language
        /// root, its module, the claimed definition `File` and the `Agent` row.
        fn agent_scaffolding(g: &mut Graph) {
            let def = ".opencode/agents/implementer.md";
            g.nodes.insert(
                "agent".into(),
                Node {
                    kind: NodeKind::Language,
                    ..Node::default()
                },
            );
            g.nodes.insert(
                AGENT_MODULE.into(),
                Node {
                    kind: NodeKind::Module,
                    ..Node::default()
                },
            );
            g.contains.insert(("agent".into(), AGENT_MODULE.into()));
            add_agent_definition(g, def, "implementer", 1, 10);
        }

        /// The authored/transient rows both sides carry: a `Service` driven by a
        /// `Requirement`, and a `PlanPhase` ⊃ `Task` chain whose `Task`
        /// is assigned to the tier-4 `Agent`.
        fn authored(g: &mut Graph) {
            g.nodes.insert(
                "requirements.requirement.req".into(),
                Node {
                    kind: NodeKind::Requirement,
                    title: Some("the requirement".into()),
                    body: Some("the requirement body".into()),
                    feature: Some("the feature".into()),
                    ..Node::default()
                },
            );
            g.nodes.insert(
                "domain.service.svc".into(),
                Node {
                    kind: NodeKind::Service,
                    name: Some("svc".into()),
                    body: Some("the service".into()),
                    ..Node::default()
                },
            );
            g.driven_by.insert((
                "domain.service.svc".into(),
                "requirements.requirement.req".into(),
            ));
            g.nodes.insert(
                "delta-graph/plan.phase-01".into(),
                Node {
                    kind: NodeKind::PlanPhase,
                    number: Some(1),
                    title: Some("Phase one".into()),
                    deliverable: Some("the deliverable".into()),
                    status: Some("pending".into()),
                    ..Node::default()
                },
            );
            let task = "delta-graph/plan.phase-01.task-1";
            g.nodes.insert(
                task.into(),
                Node {
                    kind: NodeKind::Task,
                    title: Some("Task one".into()),
                    status: Some("pending".into()),
                    ..Node::default()
                },
            );
            g.contains
                .insert(("delta-graph/plan.phase-01".into(), task.into()));
            g.assigned_to
                .insert((task.into(), "agent.implementer".into()));
        }

        // ---- The seeded previous tree -------------------------------------
        // Target package `m` owns `a.go`; seed-only package `n` owns `b.go` and
        // the units the edited package references across the cut.
        let mut prev = Graph::default();
        prev.nodes.insert("go".into(), language());
        prev.nodes.insert("m".into(), module());
        prev.nodes.insert("n".into(), module());
        prev.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 40));
        prev.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        prev.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 30));
        prev.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 12));
        prev.nodes
            .insert("n.B".into(), located(NodeKind::Struct, &b, 1, 30));
        prev.nodes
            .insert("n.B.S".into(), located(NodeKind::Struct, &b, 1, 20));
        prev.nodes
            .insert("n.B.g".into(), located(NodeKind::Function, &b, 2, 12));
        prev.nodes.insert(
            "ext.Old".into(),
            Node {
                kind: NodeKind::UnresolvedTarget,
                category: Some("external".into()),
                ..Node::default()
            },
        );
        prev.contains.insert(("go".into(), "m".into()));
        prev.contains.insert(("go".into(), "n".into()));
        prev.contains.insert(("m".into(), a.clone()));
        prev.contains.insert(("n".into(), b.clone()));
        prev.contains.insert((a.clone(), "m.A".into()));
        prev.contains.insert((a.clone(), "m.A.f".into()));
        prev.contains.insert(("m.A".into(), "m.A.f".into()));
        prev.contains.insert((b.clone(), "n.B".into()));
        prev.contains.insert((b.clone(), "n.B.S".into()));
        prev.contains.insert((b.clone(), "n.B.g".into()));
        prev.contains.insert(("n.B".into(), "n.B.g".into()));
        prev.unresolved_calls
            .insert(("m.A.f".into(), "ext.Old".into(), String::new()));
        authored(&mut prev);
        agent_scaffolding(&mut prev);
        prev.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
        );
        build_db(&prev_path, &prev);
        fixture.start();

        // ---- The target-only delta graph -----------------------------------
        // The edited package `m` re-emits `a.go` with the new `m.A.h` and the
        // cross-cut references into the seed-only `n`; package `n`, its units and
        // its `Contains` rows are deliberately absent.
        let mut delta = Graph::default();
        delta.nodes.insert("go".into(), language());
        delta.nodes.insert("m".into(), module());
        delta
            .nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 45));
        delta
            .nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 35));
        delta
            .nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 14));
        delta
            .nodes
            .insert("m.A.h".into(), located(NodeKind::Function, &a, 16, 28));
        delta.nodes.insert(
            "ext.New".into(),
            Node {
                kind: NodeKind::UnresolvedTarget,
                category: Some("stdlib".into()),
                ..Node::default()
            },
        );
        delta.contains.insert(("go".into(), "m".into()));
        delta.contains.insert(("m".into(), a.clone()));
        delta.contains.insert((a.clone(), "m.A".into()));
        delta.contains.insert((a.clone(), "m.A.f".into()));
        delta.contains.insert((a.clone(), "m.A.h".into()));
        delta.contains.insert(("m.A".into(), "m.A.f".into()));
        delta.contains.insert(("m.A".into(), "m.A.h".into()));
        // The cross-cut rels: their far endpoint lives only in the seed.
        delta.calls.insert(("m.A.f".into(), "n.B.g".into()));
        delta.uses.insert(("m.A.f".into(), "m.A".into()));
        delta.uses.insert(("m.A.h".into(), "n.B.S".into()));
        delta
            .unresolved_calls
            .insert(("m.A.f".into(), "ext.New".into(), String::new()));
        authored(&mut delta);
        // The roster re-emission carries the `Agent` rows only: an unchanged
        // definition's File/module scaffolding is not re-emitted.
        delta.nodes.insert(
            "agent.implementer".into(),
            Node {
                kind: NodeKind::Agent,
                location: Some(Location {
                    path: PathBuf::from(".opencode/agents/implementer.md"),
                    start: 0,
                    end: 0,
                    start_line: 1,
                    end_line: 10,
                }),
                code_type: "docs".to_string(),
                ..Node::default()
            },
        );
        delta.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        // ---- The full-rebuild reference: the whole new tree ----------------
        let mut full = Graph::default();
        full.nodes.insert("go".into(), language());
        full.nodes.insert("m".into(), module());
        full.nodes.insert("n".into(), module());
        full.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 45));
        full.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        full.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 35));
        full.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 14));
        full.nodes
            .insert("m.A.h".into(), located(NodeKind::Function, &a, 16, 28));
        full.nodes
            .insert("n.B".into(), located(NodeKind::Struct, &b, 1, 30));
        full.nodes
            .insert("n.B.S".into(), located(NodeKind::Struct, &b, 1, 20));
        full.nodes
            .insert("n.B.g".into(), located(NodeKind::Function, &b, 2, 12));
        full.nodes.insert(
            "ext.New".into(),
            Node {
                kind: NodeKind::UnresolvedTarget,
                category: Some("stdlib".into()),
                ..Node::default()
            },
        );
        full.contains.insert(("go".into(), "m".into()));
        full.contains.insert(("go".into(), "n".into()));
        full.contains.insert(("m".into(), a.clone()));
        full.contains.insert(("n".into(), b.clone()));
        full.contains.insert((a.clone(), "m.A".into()));
        full.contains.insert((a.clone(), "m.A.f".into()));
        full.contains.insert((a.clone(), "m.A.h".into()));
        full.contains.insert(("m.A".into(), "m.A.f".into()));
        full.contains.insert(("m.A".into(), "m.A.h".into()));
        full.contains.insert((b.clone(), "n.B".into()));
        full.contains.insert((b.clone(), "n.B.S".into()));
        full.contains.insert((b.clone(), "n.B.g".into()));
        full.contains.insert(("n.B".into(), "n.B.g".into()));
        full.calls.insert(("m.A.f".into(), "n.B.g".into()));
        full.uses.insert(("m.A.f".into(), "m.A".into()));
        full.uses.insert(("m.A.h".into(), "n.B.S".into()));
        full.unresolved_calls
            .insert(("m.A.f".into(), "ext.New".into(), String::new()));
        authored(&mut full);
        agent_scaffolding(&mut full);
        full.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        // ---- Apply the delta to a seeded copy and publish ------------------
        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };
        // The delete scope is the edited package's file; `n` is untouched.
        let targets: BTreeSet<String> = [a.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        seeded
            .apply(&SpliceDelta {
                graph: &delta,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();
        publish(seeded).unwrap();

        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &full);

        let spliced = every_table_snapshot(&prev_path);
        let expected = every_table_snapshot(&expected_path);
        assert_eq!(
            spliced, expected,
            "a target-only delta application must equal a full rebuild ROW BY \
             ROW on every table"
        );

        // Non-vacuity: the oracle really enumerated a POPULATED copy of every
        // interesting tier, and the cross-cut rels/landed units are present.
        for prefix in [
            "NODE:Language:",
            "NODE:Module:",
            "NODE:File:",
            "NODE:Struct:",
            "NODE:Function:",
            "NODE:Agent:",
            "NODE:UnresolvedTarget:",
            "NODE:Scan:",
            "NODE:Requirement:",
            "NODE:Service:",
            "NODE:PlanPhase:",
            "NODE:Task:",
            "REL:Contains:",
            "REL:Calls:",
            "REL:Uses:",
            "REL:UnresolvedCall:",
            "REL:DrivenBy:",
            "REL:AssignedTo:",
        ] {
            assert!(
                spliced.keys().any(|k| k.starts_with(prefix)),
                "the oracle must enumerate a populated {prefix} table: {spliced:?}"
            );
        }
        for needle in [
            "|m.A.h|",
            "|ext.New|",
            "|agent.implementer|",
            "|requirements.requirement.req|",
            "|delta-graph/plan.phase-01.task-1|",
            "REL:Calls:m.A.f|n.B.g|",
            "REL:Uses:m.A.h|n.B.S|",
            "REL:DrivenBy:domain.service.svc|requirements.requirement.req|",
            "REL:AssignedTo:delta-graph/plan.phase-01.task-1|agent.implementer",
        ] {
            assert!(
                spliced.keys().any(|k| k.contains(needle)),
                "the every-table oracle must carry `{needle}`: {spliced:?}"
            );
        }
        // The retired seed-only reference and its `UnresolvedTarget` row are gone
        // exactly as in the full rebuild (the every-table equality above proves
        // the full rebuild agrees; this names the lifecycle).
        assert!(
            !spliced.keys().any(|k| k.contains("ext.Old")),
            "the retired UnresolvedTarget must be GC'd: {spliced:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The module re-decide gate (`fully_reached`). A
    /// seeded Module whose file subtree is only PARTIALLY re-emitted keeps its
    /// seed row and every outgoing `Module -> File` / `Module -> Module`
    /// `Contains` rel: re-emitting one child file must merge additively, never
    /// wipe the untouched sibling (`b.go`) or the nested child module
    /// (`m.sub`). The fully-targeted control module (`gone`, every file in the
    /// target set) IS re-decided, so its old `Contains` to the removed child is
    /// gone — and the spliced `Contains` set equals a full rebuild's.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn partially_targeted_module_keeps_unchanged_child_contains() {
        /// The `Contains` rows of a DB file opened read-only, as
        /// `(parent_fqn, child_fqn)`.
        fn contains_rows(path: &Path) -> BTreeSet<(String, String)> {
            let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (_, rows) = query_rows(
                &conn,
                "MATCH (a)-[:Contains]->(b) RETURN a.fqn AS a, b.fqn AS b",
            )
            .unwrap();
            let out = rows.iter().map(|r| (cell(r, 0), cell(r, 1))).collect();
            drop(conn);
            drop(db);
            out
        }

        let mut fixture = SeedFixture::new("partial-module");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();

        let a = "/x/m/a.go".to_string();
        let b = "/x/m/b.go".to_string();
        let c = "/x/m/sub/c.go".to_string();
        let g1 = "/x/gone/g1.go".to_string();
        let orphan = "/x/gone/orphan.go".to_string();

        let module = || Node {
            kind: NodeKind::Module,
            ..Node::default()
        };
        let language = || Node {
            kind: NodeKind::Language,
            ..Node::default()
        };

        // Seed: `m` owns `a.go` (target) and `b.go` (untouched sibling) plus the
        // nested child module `m.sub` (owning `c.go`); control module `gone`
        // owns `g1.go` (target, kept) and `orphan.go` (target, removed) — every
        // file in scope, so `gone` is fully reached.
        let mut prev = Graph::default();
        prev.nodes.insert("go".into(), language());
        prev.nodes.insert("m".into(), module());
        prev.nodes.insert("m.sub".into(), module());
        prev.nodes.insert("gone".into(), module());
        prev.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 40));
        prev.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        prev.nodes
            .insert(c.clone(), located(NodeKind::File, &c, 1, 20));
        prev.nodes
            .insert(g1.clone(), located(NodeKind::File, &g1, 1, 30));
        prev.nodes
            .insert(orphan.clone(), located(NodeKind::File, &orphan, 1, 20));
        prev.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 30));
        prev.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 12));
        prev.nodes
            .insert("m.B.g".into(), located(NodeKind::Function, &b, 2, 12));
        prev.nodes
            .insert("m.C.q".into(), located(NodeKind::Function, &c, 2, 12));
        prev.nodes
            .insert("gone.G1.h".into(), located(NodeKind::Function, &g1, 2, 12));
        prev.nodes.insert(
            "gone.G2.o".into(),
            located(NodeKind::Function, &orphan, 2, 12),
        );
        prev.contains.insert(("go".into(), "m".into()));
        prev.contains.insert(("go".into(), "gone".into()));
        prev.contains.insert(("m".into(), a.clone()));
        prev.contains.insert(("m".into(), b.clone()));
        prev.contains.insert(("m".into(), "m.sub".into()));
        prev.contains.insert(("m.sub".into(), c.clone()));
        prev.contains.insert(("gone".into(), g1.clone()));
        prev.contains.insert(("gone".into(), orphan.clone()));
        prev.contains.insert((a.clone(), "m.A".into()));
        prev.contains.insert((a.clone(), "m.A.f".into()));
        prev.contains.insert(("m.A".into(), "m.A.f".into()));
        prev.contains.insert((b.clone(), "m.B.g".into()));
        prev.contains.insert((c.clone(), "m.C.q".into()));
        prev.contains.insert((g1.clone(), "gone.G1.h".into()));
        prev.contains.insert((orphan.clone(), "gone.G2.o".into()));
        prev.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
        );
        build_db(&prev_path, &prev);
        fixture.start();

        // The target-only delta re-emits exactly `a.go` (under the partially
        // targeted `m`) and `g1.go` (under the fully targeted `gone`); `b.go`,
        // `m.sub`/`c.go` and `gone`'s removed child stay out of the delta.
        let mut delta = Graph::default();
        delta.nodes.insert("go".into(), language());
        delta.nodes.insert("m".into(), module());
        delta.nodes.insert("gone".into(), module());
        delta
            .nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 45));
        delta
            .nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 35));
        delta
            .nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 14));
        delta
            .nodes
            .insert("m.A.h".into(), located(NodeKind::Function, &a, 16, 28));
        delta
            .nodes
            .insert(g1.clone(), located(NodeKind::File, &g1, 1, 34));
        delta
            .nodes
            .insert("gone.G1.h".into(), located(NodeKind::Function, &g1, 2, 14));
        delta.contains.insert(("go".into(), "m".into()));
        delta.contains.insert(("go".into(), "gone".into()));
        delta.contains.insert(("m".into(), a.clone()));
        delta.contains.insert((a.clone(), "m.A".into()));
        delta.contains.insert((a.clone(), "m.A.f".into()));
        delta.contains.insert((a.clone(), "m.A.h".into()));
        delta.contains.insert(("m.A".into(), "m.A.f".into()));
        delta.contains.insert(("m.A".into(), "m.A.h".into()));
        delta.contains.insert(("gone".into(), g1.clone()));
        delta.contains.insert((g1.clone(), "gone.G1.h".into()));
        delta.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        // The full-rebuild reference: the whole new tree — `m` still owns
        // `b.go` and the nested `m.sub`, and `gone` no longer owns `orphan.go`.
        let mut full = Graph::default();
        full.nodes.insert("go".into(), language());
        full.nodes.insert("m".into(), module());
        full.nodes.insert("m.sub".into(), module());
        full.nodes.insert("gone".into(), module());
        full.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 45));
        full.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        full.nodes
            .insert(c.clone(), located(NodeKind::File, &c, 1, 20));
        full.nodes
            .insert(g1.clone(), located(NodeKind::File, &g1, 1, 34));
        full.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 35));
        full.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 14));
        full.nodes
            .insert("m.A.h".into(), located(NodeKind::Function, &a, 16, 28));
        full.nodes
            .insert("m.B.g".into(), located(NodeKind::Function, &b, 2, 12));
        full.nodes
            .insert("m.C.q".into(), located(NodeKind::Function, &c, 2, 12));
        full.nodes
            .insert("gone.G1.h".into(), located(NodeKind::Function, &g1, 2, 14));
        full.contains.insert(("go".into(), "m".into()));
        full.contains.insert(("go".into(), "gone".into()));
        full.contains.insert(("m".into(), a.clone()));
        full.contains.insert(("m".into(), b.clone()));
        full.contains.insert(("m".into(), "m.sub".into()));
        full.contains.insert(("m.sub".into(), c.clone()));
        full.contains.insert(("gone".into(), g1.clone()));
        full.contains.insert((a.clone(), "m.A".into()));
        full.contains.insert((a.clone(), "m.A.f".into()));
        full.contains.insert((a.clone(), "m.A.h".into()));
        full.contains.insert(("m.A".into(), "m.A.f".into()));
        full.contains.insert(("m.A".into(), "m.A.h".into()));
        full.contains.insert((b.clone(), "m.B.g".into()));
        full.contains.insert((c.clone(), "m.C.q".into()));
        full.contains.insert((g1.clone(), "gone.G1.h".into()));
        full.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        // Splice the target-only delta into a seeded copy and publish.
        let seeded = match seed(&prev_path) {
            SeedDecision::Seed(s) => s,
            SeedDecision::FullLoad(f) => panic!("expected a seed, got: {}", f.describe()),
        };
        let targets: BTreeSet<String> = [a.clone(), g1.clone(), orphan.clone()]
            .into_iter()
            .collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        seeded
            .apply(&SpliceDelta {
                graph: &delta,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();
        publish(seeded).unwrap();

        let expected_path = dir.join("expected.lbug");
        build_db(&expected_path, &full);

        let spliced = contains_rows(&prev_path);

        // The partially-targeted `m` keeps the untouched sibling and the nested
        // child module's Contains rels.
        for edge in [("m", b.as_str()), ("m", "m.sub"), ("m.sub", c.as_str())] {
            assert!(
                spliced.contains(&(edge.0.to_string(), edge.1.to_string())),
                "an unchanged child of a partially-targeted module must survive: \
                 {edge:?} missing from {spliced:?}"
            );
        }
        // The fully-targeted control module is re-decided: its old Contains to
        // the removed child is gone (the removed File/unit themselves too).
        assert!(
            !spliced
                .iter()
                .any(|(_, child)| child == &orphan || child == "gone.G2.o"),
            "a fully-targeted module's removed-child Contains must be gone: {spliced:?}"
        );

        // The spliced Contains set equals a full rebuild of the same tree.
        let expected = contains_rows(&expected_path);
        assert_eq!(
            spliced, expected,
            "a partially-targeted module's Contains set must equal a full rebuild"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A DELETED agent definition on a one-file delta
    /// rescan must publish the same graph a full rebuild does, once the
    /// full-load fallback re-assembles the full graph.
    ///
    /// The scratch /tmp Go repo carries two `.opencode/agents/` definitions and
    /// a branch-local plan whose `Task` is assigned to one of them. The cold
    /// full scan seeds a `db.lbug` with both `Agent` rows and the `Task`→`Agent`
    /// `AssignedTo` row. The delta then DELETES that assignment's definition
    /// and edits one file OUTSIDE `.opencode/agents/`: the agent frontend emits
    /// nothing for the deleted definition and the delta spool re-emits only the
    /// UNCHANGED roster record, so the target-only delta graph has no node for
    /// the deleted `Agent`. Its assembled authored digest therefore loses the
    /// `AssignedTo` row the seed carries, `seed_checked` refuses with
    /// `UnrepresentedAuthored`, and `run_pipeline` re-assembles the FULL graph
    /// (buffered spool + unchanged-file reuse) before the ordinary full load —
    /// the target-only delta graph never reaches `build_load_files`. The scan
    /// must complete with no duplicate-FQN panic and no ghost `Agent` row for
    /// the deleted definition, no stale `AssignedTo` row may survive, and the
    /// published `Agent` / `Task`→`Agent` rows must equal a `--force` full
    /// rebuild of the same tree.
    ///
    /// Scratch /tmp repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); real frontend scans, real
    /// `db.lbug` files and a real git checkout are real I/O, so this is
    /// `#[ignore]`d e2e (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go/agent frontends/db.lbug/git); run via cargo test-e2e"]
    fn deleted_agent_definition_rescan_matches_a_full_rebuild() {
        use apg::schema::Record;
        use apg::testutil::{ApgCommand, Repo};

        /// The surviving definition's FQN and the deleted one's FQN + path.
        const KEPT: &str = "agent.reviewer";
        const DELETED: &str = "agent.implementer";
        const DELETED_PATH: &str = ".opencode/agents/implementer.md";
        /// The plan task whose `assigned-to` names the deleted definition.
        const TASK: &str = "deleted-agent/plan.phase-01.task-1";

        /// One `apg` invocation in `dir` with an isolated `HOME`; fails loudly on
        /// a non-zero exit (a duplicate-FQN panic is such an exit).
        fn apg_cli(dir: &Path, home: &str, args: &[&str]) -> std::process::Output {
            let out = ApgCommand::new(args).cwd(dir).env("HOME", home).output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        }

        /// `apg scan .` (plus `extra`) in `dir`; returns its stderr log (the
        /// `[scan]`/`[load]` decision lines).
        fn scan_log(dir: &Path, home: &str, extra: &[&str]) -> String {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_cli(dir, home, &args).stderr).into_owned()
        }

        /// The JSON rows of one `apg query`.
        fn query_json(dir: &Path, home: &str, cypher: &str) -> Vec<serde_json::Value> {
            let out = apg_cli(dir, home, &["query", "--json", cypher]);
            serde_json::from_slice(&out.stdout).expect("json rows")
        }

        /// The DB's `Task`→`Agent` `AssignedTo` rows, as sorted `(task, agent)`
        /// pairs.
        fn assigned_rows(dir: &Path, home: &str) -> BTreeSet<(String, String)> {
            query_json(
                dir,
                home,
                "MATCH (t:Task)-[:AssignedTo]->(a:Agent) RETURN t.fqn AS t, a.fqn AS a",
            )
            .iter()
            .map(|r| {
                (
                    r["t"].as_str().unwrap().to_string(),
                    r["a"].as_str().unwrap().to_string(),
                )
            })
            .collect()
        }

        /// The DB's `Agent` rows, as sorted `(fqn, path, start_line,
        /// end_line)` tuples — the whole row a full rebuild would write.
        fn agent_rows(dir: &Path, home: &str) -> BTreeSet<(String, String, String, String)> {
            query_json(
                dir,
                home,
                "MATCH (a:Agent) RETURN a.fqn AS fqn, a.path AS path, \
                 a.start_line AS start_line, a.end_line AS end_line",
            )
            .iter()
            .map(|r| {
                (
                    r["fqn"].as_str().unwrap().to_string(),
                    r["path"].as_str().unwrap().to_string(),
                    r["start_line"].as_str().unwrap().to_string(),
                    r["end_line"].as_str().unwrap().to_string(),
                )
            })
            .collect()
        }

        let repo = Repo::new("deleted-agent-definition");
        // The isolated HOME lives outside the scanned repo (suite install).
        let home = repo
            .root
            .parent()
            .unwrap()
            .join(format!("apg-deleted-agent-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        let home_s = home.to_str().unwrap().to_string();

        // A Go module: `a/a.go` is the edited file; `b/b.go` is untouched, so
        // the delta carries a genuine reuse plan (and a delta graph that lacks
        // its units).
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 1 }\n",
        );
        repo.write(
            "b/b.go",
            "package b\n\n// Foo is the untouched file.\nfunc Foo() int { return 2 }\n",
        );

        // Two `.opencode/agents/` definitions: the assignment's one is deleted
        // by the delta; the other is unchanged and must survive.
        repo.write(DELETED_PATH, "# Implementer\n\nCore implementation.\n");
        repo.write(
            ".opencode/agents/reviewer.md",
            "# Reviewer\n\nReview guidance.\n",
        );

        // The branch-local plan store (gitignored, so not part of the git delta
        // between the two scans): one task assigned to the definition the delta
        // deletes.
        let plan_records = [
            Record::PlanPhase {
                fqn: "deleted-agent/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "d".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: TASK.into(),
                title: "T".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "deleted-agent/plan.phase-01".into(),
                to: TASK.into(),
                properties: NodeProperties::default(),
            },
            Record::AssignedTo {
                from: TASK.into(),
                to: DELETED.into(),
            },
        ];
        let plan_jsonl: String = plan_records
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect();
        let plans = repo.apg_root().join(".trans").join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(plans.join("deleted-agent.jsonl"), plan_jsonl).unwrap();

        repo.commit_all("source, agent definitions and the plan assignment");

        // (1) Cold full scan: the seed DB carries BOTH `Agent` rows and the
        // `Task`→`Agent` `AssignedTo` row.
        let cold_log = scan_log(&repo.root, &home_s, &[]);
        assert!(
            cold_log.contains("[load] writing parquet load files"),
            "the cold scan must full-load: {cold_log}"
        );
        assert!(
            !cold_log.contains("full load skipped"),
            "the cold scan has no seed to splice: {cold_log}"
        );
        let seeded_agents = agent_rows(&repo.root, &home_s);
        for fqn in [DELETED, KEPT] {
            assert!(
                seeded_agents.iter().any(|(agent, ..)| agent == fqn),
                "the seed must carry `{fqn}`: {seeded_agents:?}"
            );
        }
        assert_eq!(
            assigned_rows(&repo.root, &home_s),
            BTreeSet::from([(TASK.to_string(), DELETED.to_string())]),
            "the seed must project the plan's `Task`→`Agent` `AssignedTo` row"
        );

        // (2) Delete the assignment's definition and edit ONE file outside
        // `.opencode/agents/`, so the delta has a target and a reuse plan.
        std::fs::remove_file(repo.root.join(DELETED_PATH)).unwrap();
        repo.write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 42 }\n",
        );
        let inc_log = scan_log(&repo.root, &home_s, &[]);
        assert!(
            inc_log.contains("[scan] incremental:"),
            "the deletion + edit must take the delta path: {inc_log}"
        );
        assert!(
            !inc_log.contains("0 reusable file(s)"),
            "unchanged files' facts must be in the reuse plan: {inc_log}"
        );
        assert!(
            !inc_log.contains("duplicate project node FQN"),
            "the target-only delta graph must never reach build_load_files: {inc_log}"
        );
        assert!(
            inc_log.contains("[load] full-load fallback: re-assembling the full graph"),
            "the deleted definition's delta digest loses the `AssignedTo` row, so \
             `seed_checked` refuses and the fallback re-assembles the full graph: {inc_log}"
        );
        assert!(
            !inc_log.contains("full load skipped"),
            "the target-only delta graph must never be published: {inc_log}"
        );

        // (3) The published DB carries no ghost `Agent` row for the deleted
        // definition and no stale `AssignedTo` row.
        let inc_agents = agent_rows(&repo.root, &home_s);
        assert!(
            inc_agents
                .iter()
                .all(|(fqn, path, ..)| fqn != DELETED && path != DELETED_PATH),
            "the deleted definition must leave no ghost `Agent` row: {inc_agents:?}"
        );
        assert_eq!(
            inc_agents.iter().filter(|(fqn, ..)| fqn == KEPT).count(),
            1,
            "the unchanged definition must survive: {inc_agents:?}"
        );
        let inc_assigned = assigned_rows(&repo.root, &home_s);
        assert!(
            inc_assigned.iter().all(|(_, agent)| agent != DELETED),
            "no stale `AssignedTo` row may survive for the deleted agent: {inc_assigned:?}"
        );
        assert!(
            inc_assigned.is_empty(),
            "the assignment's agent is gone, so a full rebuild carries no \
             `AssignedTo` row: {inc_assigned:?}"
        );

        // (4) The full-rebuild reference: `--force` on the SAME tree writes the
        // same `Agent` and `AssignedTo` rows.
        let force_log = scan_log(&repo.root, &home_s, &["--force"]);
        assert!(
            !force_log.contains("full load skipped"),
            "--force must full-rebuild, not splice: {force_log}"
        );
        assert!(
            force_log.contains("[load] writing parquet load files"),
            "--force must run the full load: {force_log}"
        );
        assert_eq!(
            agent_rows(&repo.root, &home_s),
            inc_agents,
            "the fallback rescan's `Agent` rows must equal a --force full rebuild's"
        );
        assert_eq!(
            assigned_rows(&repo.root, &home_s),
            inc_assigned,
            "the fallback rescan's `AssignedTo` rows must equal a --force full rebuild's"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The SEED-SIDE unresolved lifecycle.
    ///
    /// The splice copies the previous scan's `db.lbug` whole and applies the
    /// target-only delta as DML. An UNCHANGED file the delta never re-emits
    /// keeps its seeded `UnresolvedCall`/`UnresolvedUse` rows, so when the
    /// delta's own new declarations make one of those targets real the seed
    /// rows would stay unresolved — a shape a full rebuild never produces
    /// (`domain.constraint.db-splice-equivalence`). `resolve_delta_unresolved`
    /// flips exactly those seed rows:
    ///
    /// * `b.go` (outside the delta's target set — its facts live only in the
    ///   seed DB) calls `m.X` and uses `m.S`; the delta's `a.go`, the ONLY
    ///   target, newly declares `m.X` (Function) and `m.S`/`m.T` (Structs), so
    ///   `newly_real` = {X, S, T};
    /// * the seed `UnresolvedCall` → `m.X` becomes `Calls` (Function→Function)
    ///   and the seed `UnresolvedUse` → `m.S` becomes `Uses` (Function→Struct);
    ///   both `UnresolvedTarget` rows are GC'd;
    /// * the WRONG-KIND seed `UnresolvedCall` → `m.T` (a newly-real Struct)
    ///   stays unresolved, as does `m.Ghost` (outside `newly_real`), each
    ///   keeping its `UnresolvedTarget` row;
    /// * the delta graph carries NO unresolved reference and no `b.go` row, so
    ///   every flipped edge above is SEED-resident, never delta-emitted — the
    ///   delta-emitted case is covered by
    ///   `delta_cross_cut_reference_publishes_a_resolved_calls_edge`.
    ///
    /// Real `db.lbug` files (seed copy → DML → publish) are real I/O, so this is
    /// `#[ignore]`d e2e (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn seed_unresolved_edges_resolve_to_newly_real_delta_fqns() {
        let mut fixture = SeedFixture::new("seed-unresolved-newly-real");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();

        let module = || Node {
            kind: NodeKind::Module,
            ..Node::default()
        };
        let target = |cat: &str| Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some(cat.to_string()),
            ..Node::default()
        };

        // The seed is a cold full scan. `b.go` is UNCHANGED and outside every
        // later delta target, so its unresolved rows live only in this DB.
        let mut prev = Graph::default();
        prev.nodes.insert("m".into(), module());
        prev.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 40));
        prev.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        prev.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 10));
        prev.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 10));
        prev.nodes
            .insert("m.B.g".into(), located(NodeKind::Function, &b, 2, 10));
        // The unresolved targets `b.go` names: `m.X` becomes a Function and
        // `m.S`/`m.T` Structs once the delta declares them; `m.Ghost` stays
        // undefined everywhere.
        prev.nodes.insert("m.X".into(), target("unknown"));
        prev.nodes.insert("m.S".into(), target("unknown"));
        prev.nodes.insert("m.T".into(), target("unknown"));
        prev.nodes.insert("m.Ghost".into(), target("external"));
        prev.contains.insert(("m".into(), a.clone()));
        prev.contains.insert(("m".into(), b.clone()));
        prev.contains.insert((a.clone(), "m.A".into()));
        prev.contains.insert((a.clone(), "m.A.f".into()));
        prev.contains.insert((b.clone(), "m.B.g".into()));
        prev.unresolved_calls
            .insert(("m.B.g".into(), "m.X".into(), String::new()));
        // The WRONG-KIND direction: an `UnresolvedCall` onto a Struct target.
        prev.unresolved_calls
            .insert(("m.B.g".into(), "m.T".into(), String::new()));
        prev.unresolved_calls
            .insert(("m.B.g".into(), "m.Ghost".into(), String::new()));
        prev.unresolved_uses.insert(("m.B.g".into(), "m.S".into()));
        prev.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
        );
        build_db(&prev_path, &prev);
        fixture.start();

        // The seed DB really carries the four unresolved targets `b.go` names.
        let seeded_unresolved = unresolved_rows(&prev_path);
        for (fqn, category) in [
            ("m.X", "unknown"),
            ("m.S", "unknown"),
            ("m.T", "unknown"),
            ("m.Ghost", "external"),
        ] {
            assert!(
                seeded_unresolved.contains(&(fqn.to_string(), category.to_string())),
                "the seed must carry `{fqn}`: {seeded_unresolved:?}"
            );
        }

        // The target-only delta: `a.go` is the ONLY target and now DECLARES
        // `m.X` (Function), `m.S` and `m.T` (Structs) beside the re-emitted
        // units. It carries no `b.go` row and no unresolved reference at all.
        let mut delta = Graph::default();
        delta.nodes.insert("m".into(), module());
        delta
            .nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 60));
        delta
            .nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 10));
        delta
            .nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 10));
        delta
            .nodes
            .insert("m.X".into(), located(NodeKind::Function, &a, 12, 20));
        delta
            .nodes
            .insert("m.S".into(), located(NodeKind::Struct, &a, 22, 30));
        delta
            .nodes
            .insert("m.T".into(), located(NodeKind::Struct, &a, 32, 40));
        delta.contains.insert(("m".into(), a.clone()));
        delta.contains.insert((a.clone(), "m.A".into()));
        delta.contains.insert((a.clone(), "m.A.f".into()));
        delta.contains.insert((a.clone(), "m.X".into()));
        delta.contains.insert((a.clone(), "m.S".into()));
        delta.contains.insert((a.clone(), "m.T".into()));
        delta.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );
        assert!(
            delta.unresolved_calls.is_empty() && delta.unresolved_uses.is_empty(),
            "the delta must emit no unresolved reference — this pins the SEED side"
        );
        assert!(
            !delta.nodes.contains_key(&b) && !delta.nodes.contains_key("m.B.g"),
            "`b.go` must stay outside the delta's target set"
        );

        // `newly_real` exactly as `try_splice_build` computes it: the delta
        // graph's real Function/Struct FQNs minus the previous scan's.
        let previous_code: BTreeSet<String> = prev
            .nodes
            .iter()
            .filter(|(_, n)| matches!(n.kind, NodeKind::Function | NodeKind::Struct))
            .map(|(fqn, _)| fqn.clone())
            .collect();
        let newly_real: BTreeSet<String> = delta
            .nodes
            .iter()
            .filter(|(_, n)| {
                matches!(n.kind, NodeKind::Function | NodeKind::Struct)
                    && n.status.as_deref().is_none_or(str::is_empty)
            })
            .map(|(fqn, _)| fqn.clone())
            .filter(|fqn| !previous_code.contains(fqn))
            .collect();
        assert_eq!(
            newly_real,
            BTreeSet::from(["m.S".to_string(), "m.T".to_string(), "m.X".to_string()]),
            "`newly_real` is the delta's new declarations, not the re-emitted units"
        );

        let seeded = seed_or_panic(&prev_path);
        let targets: BTreeSet<String> = [a.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        seeded
            .apply(&SpliceDelta {
                graph: &delta,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();
        {
            // The pipeline's post-apply, pre-publish step. A failure here fails
            // the test loudly rather than being swallowed into a fallback.
            let conn = seeded.conn().unwrap();
            apg::splice::unresolved::resolve_delta_unresolved(&conn, &newly_real).unwrap();
        }
        publish(seeded).unwrap();

        // The published DB: the seed-resident edges flipped, the GC removed the
        // now-real targets' rows, and the two controls survived.
        let db = Database::new(&prev_path, fixture_db_config().read_only(true)).unwrap();
        let conn = Connection::new(&db).unwrap();

        let (names, rows) = query_rows(
            &conn,
            "MATCH (a:Function)-[:Calls]->(b:Function) RETURN a.fqn AS a, b.fqn AS b",
        )
        .unwrap();
        let ai = column_index(&names, "a").unwrap();
        let bi = column_index(&names, "b").unwrap();
        let calls: BTreeSet<(String, String)> =
            rows.iter().map(|r| (cell(r, ai), cell(r, bi))).collect();
        assert!(
            calls.contains(&("m.B.g".to_string(), "m.X".to_string())),
            "the seed UnresolvedCall onto the newly-real Function must become Calls: {calls:?}"
        );

        let (names, rows) = query_rows(
            &conn,
            "MATCH (a:Function)-[:Uses]->(b:Struct) RETURN a.fqn AS a, b.fqn AS b",
        )
        .unwrap();
        let ai = column_index(&names, "a").unwrap();
        let bi = column_index(&names, "b").unwrap();
        let uses: BTreeSet<(String, String)> =
            rows.iter().map(|r| (cell(r, ai), cell(r, bi))).collect();
        assert!(
            uses.contains(&("m.B.g".to_string(), "m.S".to_string())),
            "the seed UnresolvedUse onto the newly-real Struct must become Uses: {uses:?}"
        );

        let (names, rows) = query_rows(
            &conn,
            "MATCH (a:Function)-[:UnresolvedCall]->(u:UnresolvedTarget) \
             RETURN a.fqn AS a, u.fqn AS u",
        )
        .unwrap();
        let ai = column_index(&names, "a").unwrap();
        let ui = column_index(&names, "u").unwrap();
        let unresolved_calls: BTreeSet<(String, String)> =
            rows.iter().map(|r| (cell(r, ai), cell(r, ui))).collect();
        assert!(
            !unresolved_calls.contains(&("m.B.g".to_string(), "m.X".to_string())),
            "the flipped call must not stay unresolved: {unresolved_calls:?}"
        );
        for keep in ["m.T", "m.Ghost"] {
            assert!(
                unresolved_calls.contains(&("m.B.g".to_string(), keep.to_string())),
                "`{keep}` must stay unresolved: {unresolved_calls:?}"
            );
        }

        let (names, rows) = query_rows(
            &conn,
            "MATCH (a:Function)-[:UnresolvedUse]->(u:UnresolvedTarget) \
             RETURN a.fqn AS a, u.fqn AS u",
        )
        .unwrap();
        let ai = column_index(&names, "a").unwrap();
        let ui = column_index(&names, "u").unwrap();
        let unresolved_uses: BTreeSet<(String, String)> =
            rows.iter().map(|r| (cell(r, ai), cell(r, ui))).collect();
        assert!(
            !unresolved_uses.contains(&("m.B.g".to_string(), "m.S".to_string())),
            "the flipped use must not stay unresolved: {unresolved_uses:?}"
        );

        let unresolved_targets = unresolved_rows(&prev_path);
        for gone in ["m.X", "m.S"] {
            assert!(
                !unresolved_targets.iter().any(|(fqn, _)| fqn == gone),
                "`{gone}` is real now, so its UnresolvedTarget row must be GC'd: \
                 {unresolved_targets:?}"
            );
        }
        for (kept, category) in [("m.T", "unknown"), ("m.Ghost", "external")] {
            assert!(
                unresolved_targets.contains(&(kept.to_string(), category.to_string())),
                "`{kept}` stays unresolved and keeps its row: {unresolved_targets:?}"
            );
        }
        drop(conn);
        drop(db);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A namespace-less csharp file's `Language ⊃
    /// File` rel loads, survives a reuse splice that takes the file's unit from
    /// the FactStore, and never goes stale when a file gains or loses its
    /// namespace — each spliced DB equals a full rebuild of the same tree.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn language_file_containment_splices_like_a_full_rebuild() {
        use apg::cache::{CacheKey, FactStore, FileFragment, ScanConfigKey};
        use apg::ingest::{IngestOptions, Reuse, ingest, ingest_with_reuse};

        let dir = scratch("lang-file");
        let key = CacheKey::compute(&ScanConfigKey::default());
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        let both = [CS_TOP, CS_NAMED];

        // (a) Full load: namespace-less Top.cs, namespaced Named.cs.
        let (v1, _) = ingest(
            cs_records(None, Some("App"), false, &both, "oldsha"),
            &opts,
            None,
        );
        let full_path = dir.join("full").join("db.lbug");
        std::fs::create_dir_all(full_path.parent().unwrap()).unwrap();
        build_db(&full_path, &v1);
        let full = published_snapshot(&full_path);
        assert!(
            full.contains("Contains:csharp->cs/Top.cs"),
            "the full load carries Language ⊃ File:\n{full:?}"
        );
        assert!(full.contains("Contains:csharp.App->cs/Named.cs"));
        assert!(!full.contains("Contains:csharp->cs/Named.cs"));

        // Every unchanged file's unit comes from the store (FileFragment::from_graph).
        let mut store = FactStore::at(dir.join("facts"));
        for (p, oid) in [(CS_TOP, "oid-top"), (CS_NAMED, "oid-named")] {
            store
                .put(
                    &FileFragment::from_graph(&v1, p, p, oid, "csharp"),
                    "/x",
                    &key,
                )
                .unwrap();
        }
        store.save_index().unwrap();

        // Seeds the v1 DB, splices the target-only spool + the reused unit, and
        // proves the published DB equals a full rebuild of the new tree.
        let run = |name: &str,
                   reused: (&str, &str),
                   target: &str,
                   top_ns: Option<&str>,
                   named_ns: Option<&str>,
                   named_h: bool|
         -> (BTreeSet<String>, Graph) {
            let mut fixture = SeedFixture::new(&format!("lang-file-{name}"));
            let sub = fixture.root.clone();
            let prev = fixture.db_path();
            build_db(&prev, &v1);
            fixture.start();
            let reuse = Reuse {
                store: &store,
                cache_key: &key,
                files: vec![(reused.0.into(), "csharp".into(), reused.1.into())],
                reader_root: "/x".into(),
                skipped_langs: BTreeSet::new(),
            };
            let (assembled, _) = ingest_with_reuse(
                cs_records(top_ns, named_ns, named_h, &[target], "newsha"),
                &opts,
                Some(&reuse),
                None,
            );
            let targets: BTreeSet<String> = [target.to_string()].into_iter().collect();
            let removed = BTreeSet::new();
            let seeded = seed_or_panic(&prev);
            seeded
                .apply(&SpliceDelta {
                    graph: &assembled,
                    targets: &targets,
                    removed_fqns: &removed,
                    scan: ScanRow {
                        git_sha: Some("newsha".into()),
                        git_clean: Some(true),
                        content_key: Some("newsha-key".into()),
                        scanned_at: "2026-01-02T00:00:00Z".into(),
                    },
                })
                .unwrap();
            publish(seeded).unwrap();
            let (rebuilt, _) = ingest(
                cs_records(top_ns, named_ns, named_h, &both, "newsha"),
                &opts,
                None,
            );
            let reference = sub.join("reference.lbug");
            build_db(&reference, &rebuilt);
            let spliced = published_snapshot(&prev);
            assert_eq!(
                spliced,
                published_snapshot(&reference),
                "{name}: the spliced DB's nodes and Contains rels equal a full rebuild"
            );
            assert_eq!(
                table_counts(&prev),
                table_counts(&reference),
                "{name}: every table's row count equals a full rebuild"
            );
            let result = (spliced, assembled);
            drop(fixture);
            let _ = std::fs::remove_dir_all(&sub);
            result
        };

        // (b) Only Named.cs changes; Top.cs's unit is reused from the store.
        let (b, assembled) = run(
            "reuse",
            (CS_TOP, "oid-top"),
            CS_NAMED,
            None,
            Some("App"),
            true,
        );
        assert!(
            assembled
                .contains
                .contains(&("csharp".to_string(), CS_TOP.to_string())),
            "the cached unit re-roots Top.cs under its Language"
        );
        assert!(b.contains("Contains:csharp->cs/Top.cs"), "{b:?}");
        assert!(b.contains("Function:csharp.App.Svc.h:"), "{b:?}");

        // (c1) Top.cs gains a namespace: no stale Language ⊃ File rel.
        let (c1, _) = run(
            "gain",
            (CS_NAMED, "oid-named"),
            CS_TOP,
            Some("Lib"),
            Some("App"),
            false,
        );
        assert!(!c1.contains("Contains:csharp->cs/Top.cs"), "{c1:?}");
        assert!(c1.contains("Contains:csharp.Lib->cs/Top.cs"), "{c1:?}");

        // (c2) Named.cs loses its namespace: it moves under the Language.
        let (c2, _) = run("lose", (CS_TOP, "oid-top"), CS_NAMED, None, None, false);
        assert!(c2.contains("Contains:csharp->cs/Named.cs"), "{c2:?}");
        assert!(!c2.contains("Contains:csharp.App->cs/Named.cs"), "{c2:?}");
        assert!(c2.contains("Contains:csharp->cs/Top.cs"), "{c2:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `function ps1.C` in `f/b.ps1` holds `ps.f.b.ps1.ps1.C`; the new
    /// `f/b.ps1.ps1` declares `class C`, so the FQN becomes a Struct and the
    /// function re-renders to its `//f/b.ps1` form. The ps-only incremental
    /// re-scan spawns only the ps frontend and takes the splice path, and must
    /// drop the old Function row.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/psfrontend, db.lbug); run via cargo test-e2e"]
    fn ps_function_to_struct_label_change_splices_like_a_full_rebuild() {
        ps_label_change_splices_like_force(
            "ps-label-fn-struct",
            &[("f/b.ps1", "function ps1.C {\n    'c'\n}\n")],
            ("f/b.ps1.ps1", "class C {\n}\n"),
            "ps.f.b.ps1.ps1.C",
            "Function",
            "Struct",
        );
    }

    /// Script `s/b.ps1` is Struct `ps.s.b.ps1`; a `.ps1` in the new directory
    /// `s.b.ps1/` renders directory Module `ps.s.b.ps1`, and the script Struct
    /// takes its unique `//` form. The ps-only incremental re-scan spawns only
    /// the ps frontend and takes the splice path, and must drop the old Struct
    /// row.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/psfrontend, db.lbug); run via cargo test-e2e"]
    fn ps_struct_to_module_label_change_splices_like_a_full_rebuild() {
        ps_label_change_splices_like_force(
            "ps-label-struct-module",
            &[("s/b.ps1", "function Get-S {\n    's'\n}\n")],
            ("s.b.ps1/x.ps1", "Get-A\n"),
            "ps.s.b.ps1",
            "Struct",
            "Module",
        );
    }

    /// The delta re-emits a target file whose function was
    /// RENAMED AWAY, so a CACHED (non-re-emitted) unit's `Calls` edge names a
    /// vanished FQN. The splice closes the graph: the vanished node is detached
    /// with its incoming edge, no `UnresolvedTarget` is fabricated for it, and
    /// the cached unit's LIVE unresolved-target edge survives.
    #[test]
    #[ignore = "e2e tier: real I/O (db.lbug/fs); run via cargo test-e2e"]
    fn cached_edge_to_a_renamed_away_fqn_is_dropped_without_a_fabricated_target() {
        let mut fixture = SeedFixture::new("renamed-away-edge");
        let dir = fixture.root.clone();
        let prev_path = fixture.db_path();
        let a = "/x/a.go".to_string();
        let b = "/x/b.go".to_string();

        let module = || Node {
            kind: NodeKind::Module,
            ..Node::default()
        };
        let target = |cat: &str| Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some(cat.to_string()),
            ..Node::default()
        };

        // prev: a.go declares `m.A.f`; b.go's unit calls it and also references
        // a live external target.
        let mut prev = Graph::default();
        prev.nodes.insert("m".into(), module());
        prev.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 80));
        prev.nodes
            .insert(b.clone(), located(NodeKind::File, &b, 1, 40));
        prev.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 50));
        prev.nodes
            .insert("m.A.f".into(), located(NodeKind::Function, &a, 2, 20));
        prev.nodes
            .insert("m.B.g".into(), located(NodeKind::Function, &b, 2, 30));
        prev.nodes.insert("ext.Keep".into(), target("stdlib"));
        prev.contains.insert(("m".into(), a.clone()));
        prev.contains.insert(("m".into(), b.clone()));
        prev.contains.insert((a.clone(), "m.A".into()));
        prev.contains.insert((a.clone(), "m.A.f".into()));
        prev.contains.insert(("m.A".into(), "m.A.f".into()));
        prev.contains.insert((b.clone(), "m.B.g".into()));
        prev.calls.insert(("m.B.g".into(), "m.A.f".into()));
        prev.unresolved_calls
            .insert(("m.B.g".into(), "ext.Keep".into(), String::new()));
        prev.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", "oldkey", "2026-01-01T00:00:00Z"),
        );
        build_db(&prev_path, &prev);
        fixture.start();

        // The delta re-emits ONLY a.go: `m.A.f` is renamed `m.A.f2`, so the old
        // FQN vanishes while b.go stays a cached, non-re-emitted unit holding
        // the old `m.B.g -> m.A.f` edge in the seed.
        let mut new = Graph::default();
        new.nodes.insert("m".into(), module());
        new.nodes
            .insert(a.clone(), located(NodeKind::File, &a, 1, 90));
        new.nodes
            .insert("m.A".into(), located(NodeKind::Struct, &a, 1, 55));
        new.nodes
            .insert("m.A.f2".into(), located(NodeKind::Function, &a, 2, 22));
        new.contains.insert(("m".into(), a.clone()));
        new.contains.insert((a.clone(), "m.A".into()));
        new.contains.insert((a.clone(), "m.A.f2".into()));
        new.contains.insert(("m.A".into(), "m.A.f2".into()));
        new.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        let seeded = seed_or_panic(&prev_path);
        let targets: BTreeSet<String> = [a.clone()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        seeded
            .apply(&SpliceDelta {
                graph: &new,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();

        let conn = Connection::new(&seeded.db).unwrap();
        let count = |query: &str| -> i64 {
            let (_, rows) = query_rows(&conn, query).unwrap();
            rows.first()
                .and_then(|r| r.first())
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(-1)
        };
        // The renamed-away FQN is gone from both node and edge space...
        assert_eq!(
            count("MATCH (n:Function) WHERE n.fqn = 'm.A.f' RETURN count(*)"),
            0,
            "the renamed-away function is gone"
        );
        assert_eq!(
            count("MATCH (n:Function) WHERE n.fqn = 'm.A.f2' RETURN count(*)"),
            1,
            "the renamed function landed"
        );
        for table in [
            "Contains",
            "Calls",
            "Uses",
            "UnresolvedCall",
            "UnresolvedUse",
        ] {
            assert_eq!(
                count(&format!(
                    "MATCH (a)-[:{table}]->(b) WHERE a.fqn = 'm.A.f' \
                     OR b.fqn = 'm.A.f' RETURN count(*)"
                )),
                0,
                "no {table} edge names the renamed-away FQN"
            );
        }
        // ...and no UnresolvedTarget was fabricated for it.
        assert_eq!(
            count("MATCH (n:UnresolvedTarget) WHERE n.fqn = 'm.A.f' RETURN count(*)"),
            0,
            "a vanished real FQN is never recycled into an unresolved target"
        );
        // The cached unit's live unresolved-target edge survives.
        assert_eq!(
            count(
                "MATCH (a:Function)-[:UnresolvedCall]->(u:UnresolvedTarget) \
                 WHERE a.fqn = 'm.B.g' AND u.fqn = 'ext.Keep' RETURN count(*)"
            ),
            1,
            "the cached unit's live unresolved-target edge survives"
        );
        assert_eq!(
            count("MATCH (n:UnresolvedTarget) WHERE n.fqn = 'ext.Keep' RETURN count(*)"),
            1,
            "the live unresolved target row survives"
        );

        // The closed-graph invariant: every surviving edge endpoint is a real
        // node or a live unresolved target.
        let mut live: BTreeSet<String> = BTreeSet::new();
        for label in [
            "Language",
            "Module",
            "File",
            "Struct",
            "Function",
            "Agent",
            "UnresolvedTarget",
        ] {
            let (_, rows) = query_rows(&conn, &format!("MATCH (n:{label}) RETURN n.fqn")).unwrap();
            live.extend(rows.into_iter().map(|r| cell(&r, 0)));
        }
        for table in [
            "Contains",
            "Calls",
            "Uses",
            "UnresolvedCall",
            "UnresolvedUse",
        ] {
            let (_, rows) = query_rows(
                &conn,
                &format!("MATCH (a)-[:{table}]->(b) RETURN a.fqn, b.fqn"),
            )
            .unwrap();
            for row in rows {
                for i in [0, 1] {
                    let endpoint = cell(&row, i);
                    assert!(
                        live.contains(&endpoint),
                        "a {table} edge has a dangling endpoint {endpoint:?}: {live:?}"
                    );
                }
            }
        }

        let temp = seeded.temp_path.clone();
        drop(conn);
        drop(seeded);
        std::fs::remove_file(&temp).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole-base full-load fallback must publish the TREE's
    /// authored/transient rows — `seed_authored_identity(db) ==
    /// tree_authored_identity(apg_root)` — and leave the worktree mutable.
    ///
    /// `reclaim_cached_units` leaves every cached unit reclaimed, so
    /// `prepare_impl` promotes every unit-less unchanged file into the target
    /// set; the plain `apg scan` after the source commit then spawns each
    /// installed present-file language plus the changed durable node file's
    /// json stream (go, json, misc, agent) and its re-emitted file scope covers
    /// the whole base, so the whole-base gate skips the splice and takes the
    /// full-load fallback (never the seed's `UnrepresentedAuthored` refusal).
    ///
    /// The failure this pins: after a source commit and a plain `apg scan` that
    /// lands on the full-load fallback, the NEXT bookkeeping mutation is refused
    /// with `differing: authored digest` at a matching HEAD, while a
    /// `--force` rebuild clears it. The fixture reproduces the failure's
    /// observed order: a plan mutation plus a durable authored row the last scan
    /// never saw, then a source commit, then a plain `apg scan`. The scratch
    /// `/tmp` project worktree carries real Go code, one `.opencode/agents/`
    /// definition, durable Components whose `implemented-by` and a Note's
    /// `details` name a real Function, and a branch-local plan with two
    /// assigned tasks, a real-code `function modify`, and a planned `function
    /// create`.
    ///
    /// The mechanism the fallback fails on is an ASSEMBLY GAP: the full-load
    /// fallback rebuilds the database from the target spool plus the shared
    /// fact store's cached facts, and the store's documented cache-miss path
    /// (its units reclaimed for a worktree whose registered root is no longer a
    /// live checkout — the H3 shared-store class) leaves an UNCHANGED file with
    /// no cached facts. Its code nodes and the authored→code edges naming them
    /// then vanish from the published DB, so `tree_authored_identity` cannot
    /// reconcile the orphaned `implemented-by` (spec drift) and the freshness
    /// check reports `authored digest`; `--force` re-runs every present-file
    /// frontend and recovers. The splice path keeps the seed's code, so the
    /// failure tracks the fallback.
    ///
    /// Mechanism-agnostic in its verdict — the oracle captures the fallback DB's
    /// digest, the TREE digest (an `Err` names the lost code ref), the
    /// freshness verdict, then a `--force` rebuild's digest and ROW SET, and
    /// prints the diverging authored/transient rows (the digest functions fold
    /// only a value) plus the fallback DB's plan rows against the plan store.
    /// The oracle fails on an assembly gap in the fallback and passes once the
    /// fallback assembly carries the tree's authored/transient rows.
    ///
    /// Scratch `/tmp` repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); a real Go frontend scan, real
    /// `db.lbug` files and a real git checkout are real I/O, so this is
    /// `#[ignore]`d e2e (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/db.lbug/git); run via cargo test-e2e"]
    fn full_load_fallback_publishes_the_tree_authored_digest() {
        use apg::schema::Record;
        use apg::testutil::{ApgCommand, Repo, issue_plan_stamps, wt_commit_paths};

        const PROJECT: &str = "adf";
        /// The real Function the authored edges and the task's `modify` name
        /// (`go.mod` module `scratch`, package `b`).
        const TARGET: &str = "go.scratch/b.Foo";
        /// The plan's planned `creates` target.
        const PLANNED: &str = "go.scratch/a.New";
        const COMPONENT: &str = "solution.component.foo-cmp";
        const AGENT: &str = "agent.implementer";
        const TASK1: &str = "adf/plan.phase-01.task-1";
        const TASK2: &str = "adf/plan.phase-01.task-2";

        /// One `apg` invocation in `dir` with an isolated `HOME`; fails loudly on
        /// a non-zero exit.
        fn apg_cli(dir: &Path, home: &str, args: &[&str]) -> std::process::Output {
            let out = ApgCommand::new(args).cwd(dir).env("HOME", home).output();
            assert!(
                out.status.success(),
                "{args:?} in {}: {}{}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            out
        }

        /// `apg scan .` (plus `extra`) in `dir`; returns its stderr log (the
        /// `[scan]`/`[load]` decision lines).
        fn scan_log(dir: &Path, home: &str, extra: &[&str]) -> String {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_cli(dir, home, &args).stderr).into_owned()
        }

        /// The JSON rows of one `apg query`.
        fn query_json(dir: &Path, home: &str, cypher: &str) -> Vec<serde_json::Value> {
            let out = apg_cli(dir, home, &["query", "--json", cypher]);
            serde_json::from_slice(&out.stdout).expect("json rows")
        }

        let repo = Repo::new("authored-digest-fallback");
        // The project worktree (`apg/.worktrees/<project>` on branch `<project>`)
        // is what gives `apg plan task status` its membership context.
        let wt = repo.start_project(PROJECT);
        // The raw git2 worktree fixture skips `apg project start`, whose registry
        // row every named-project store resolution (`project_apg_root`) reads.
        // The handle is scoped so it releases the registry DB before the store
        // write reopens it.
        {
            let registry =
                apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
            let mut entry =
                apg::registry::RegistryEntry::new(PROJECT, repo.project_worktree_dir(PROJECT));
            entry.branch = Some(PROJECT.to_string());
            registry.put(&entry).unwrap();
        }
        let apg_root = repo.project_apg_root(PROJECT);
        let home = sibling_home(&repo, "authored-digest-fallback");
        let home_s = home.to_str().unwrap().to_string();

        let write = |rel: &str, content: &str| {
            let path = wt.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
        };
        write("go.mod", "module scratch\n\ngo 1.21\n");
        write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 1 }\n",
        );
        write(
            "b/b.go",
            "package b\n\n// Foo is the untouched seed-only target.\nfunc Foo() int { return 2 }\n",
        );
        write(
            ".opencode/agents/implementer.md",
            "# Implementer\n\nCore implementation.\n",
        );

        // The unchanged durable spec: an implementation-layer Note `details`
        // and a solution Component `implemented-by`, both onto the real
        // `b.Foo`. Code endpoints have no node file, so each edge carries only
        // its spec-side half.
        let mut note = apg::testutil::node("implementation", "note", "foo-note");
        note.body = "the note that details the seed-only target".to_string();
        note.out = vec![apg::testutil::out_edge("details", TARGET)];
        apg::layers::write_node(&apg_root, &note).unwrap();
        let mut component = apg::testutil::node("solution", "component", "foo-cmp");
        component.body = "the component that implements the seed-only target".to_string();
        component.out = vec![apg::testutil::out_edge("implemented-by", TARGET)];
        apg::layers::write_node(&apg_root, &component).unwrap();

        // The branch-local plan store (gitignored, so not part of the git delta
        // between the scans): two Agent-assigned tasks, a real-code `modify`, a
        // planned `create`, and one `implements` onto the Component.
        //
        // Seeded directly into the split store's bucket files in the exact
        // layout `save_store` writes: there is no cold-scan `db.lbug` yet, so
        // the store's session-routed `save_store` would fail before the scan
        // that must publish these rows.
        let store_dir = apg::specs::plan_store_dir(&apg_root);
        apg::specs::write_jsonl(
            &store_dir.join("phase-1.jsonl"),
            &[
                Record::PlanPhase {
                    fqn: "adf/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "d".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Contains {
                    from: "adf/plan.phase-01".into(),
                    to: TASK1.into(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: "adf/plan.phase-01".into(),
                    to: TASK2.into(),
                    properties: NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        apg::specs::write_jsonl(
            &store_dir.join("tasks-1.jsonl"),
            &[
                Record::Task {
                    fqn: TASK1.into(),
                    title: "Reproduce".into(),
                    status: String::new(),
                },
                Record::Task {
                    fqn: TASK2.into(),
                    title: "Verify".into(),
                    status: String::new(),
                },
                Record::AssignedTo {
                    from: TASK1.into(),
                    to: AGENT.into(),
                },
                Record::AssignedTo {
                    from: TASK2.into(),
                    to: AGENT.into(),
                },
                Record::Implements {
                    from: TASK1.into(),
                    to: COMPONENT.into(),
                },
                Record::FunctionModify {
                    from: TASK1.into(),
                    to: TARGET.into(),
                },
                Record::FunctionCreate {
                    from: TASK2.into(),
                    to: PLANNED.into(),
                },
            ],
        )
        .unwrap();
        apg::specs::write_jsonl(
            &store_dir.join("planned.jsonl"),
            &[Record::PlannedNode {
                fqn: PLANNED.into(),
                kind: "function".into(),
                name: "New".into(),
                parent: "go.scratch/a".into(),
            }],
        )
        .unwrap();
        apg::specs::write_jsonl(
            &store_dir.join("progress.jsonl"),
            &[
                Record::Task {
                    fqn: TASK1.into(),
                    title: "Reproduce".into(),
                    status: "planned".into(),
                },
                Record::Task {
                    fqn: TASK2.into(),
                    title: "Verify".into(),
                    status: "planned".into(),
                },
            ],
        )
        .unwrap();

        wt_commit_paths(&wt, &["."], "fixture: source, spec and the branch plan");

        // (1) Cold full scan: the seed DB carries every authored row and its
        // real-code edges.
        let cold_log = scan_log(&wt, &home_s, &[]);
        assert!(
            cold_log.contains("[load] writing parquet load files"),
            "the cold scan must full-load: {cold_log}"
        );
        assert!(
            !cold_log.contains("full load skipped"),
            "the cold scan has no seed to splice: {cold_log}"
        );

        // Phase 1's first task start revalidates the holistic plan review, whose
        // sha folds the plan definition and the branch DB's code paths, so the
        // seam is issued once the seed is on disk and the cold scan has published
        // `db.lbug`; the later done and non-first start take no predecessor.
        issue_plan_stamps(&apg_root, PROJECT).unwrap();

        // (2) The plan mutation the last scan never saw (the bug's step 1): a
        // task moves `planned` → `started` → `done`.
        let _ = apg_cli(
            &wt,
            &home_s,
            &["plan", "task", "status", PROJECT, TASK1, "started"],
        );
        let _ = apg_cli(
            &wt,
            &home_s,
            &["plan", "task", "status", PROJECT, TASK1, "done"],
        );
        let done_status: Vec<serde_json::Value> = query_json(
            &wt,
            &home_s,
            &format!("MATCH (t:Task {{fqn: '{TASK1}'}}) RETURN t.status AS status"),
        );
        assert_eq!(
            done_status.first().and_then(|r| r["status"].as_str()),
            Some("done"),
            "the plan mutation must project its task status into the live DB"
        );

        // (3) The spec-writer cadence — a durable authored row the last scan
        // never saw (the seal that makes the seed unrepresentable) — then a
        // source commit (the bug's step 2).
        let mut late = apg::testutil::node("solution", "component", "late-cmp");
        late.body = "the component the last scan never saw".to_string();
        late.out = vec![apg::testutil::out_edge("implemented-by", TARGET)];
        apg::layers::write_node(&apg_root, &late).unwrap();
        write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 42 }\n",
        );
        wt_commit_paths(&wt, &["."], "spec row, source edit");

        // The assembly gap: the shared fact store reclaims this worktree's
        // per-file units (its documented cache-miss path — a registered root
        // that is no longer a live checkout makes every unit unreachable to the
        // collector) while its manifest/scan rows survive, so the next scan
        // still takes the delta dispatch but has no cached facts to splice for
        // the UNCHANGED files. A cache miss is supposed to be harmless; here it
        // silently drops the unchanged code from the fallback's re-assembly.
        let reclaimed = reclaim_cached_units(&apg_root, &wt);
        assert!(
            reclaimed > 0,
            "the fixture must reclaim the cached units for the unchanged files"
        );

        // (4) The plain scan (the bug's step 3): every unit-less unchanged file
        // is promoted into the target set, so the scan spawns every installed
        // present-file language (go, json, misc, agent) and the re-emitted scope
        // covers the whole base; the whole-base gate skips the splice and the
        // full-load fallback re-assembles from the target spool + the (now
        // empty) cached facts.
        let fallback_log = scan_log(&wt, &home_s, &[]);

        // Diagnostics first (no panic): the fallback DB's digest + rows, the
        // tree's digest (an `Err` here is itself the defect — the tree assembly
        // cannot reconcile a code ref the published DB lost), the freshness
        // verdict, then the `--force` reference.
        let db_path = apg_root.join(".trans").join("db.lbug");
        let fallback_digest = seed_authored_identity(&db_path).expect("fallback db digest");
        let fallback_tree = tree_authored_identity(&apg_root);
        let fallback_rows = authored_snapshot(&db_path);
        let refusal = apg::git::refusal_message(&apg_root);
        let force_log = scan_log(&wt, &home_s, &["--force"]);
        let force_digest = seed_authored_identity(&db_path).expect("--force db digest");
        let force_tree = tree_authored_identity(&apg_root);
        let force_rows = authored_snapshot(&db_path);

        let diverging = row_diff(&fallback_rows, &force_rows, "fallback", "--force");
        // H1/H2 falsifier: the plan rows the fallback PUBLISHED vs the rows the
        // plan store (the tree) carries.
        let mut tree_plan_rows: BTreeSet<String> = BTreeSet::new();
        for record in apg::plan_cmd::store::load_store(&apg_root, PROJECT).expect("plan store") {
            match record {
                Record::PlanPhase {
                    fqn,
                    number,
                    title,
                    deliverable,
                    status,
                    ..
                } => {
                    tree_plan_rows.insert(format!(
                        "N:PlanPhase:{fqn}|{number}|{title}|{deliverable}|{status}"
                    ));
                }
                Record::Task { fqn, title, status } => {
                    tree_plan_rows.insert(format!("N:Task:{fqn}|{title}|{status}"));
                }
                _ => {}
            }
        }
        let published_plan_rows: BTreeSet<String> = fallback_rows
            .iter()
            .filter(|row| row.starts_with("N:PlanPhase:") || row.starts_with("N:Task:"))
            .cloned()
            .collect();
        let transient_diverging = row_diff(
            &published_plan_rows,
            &tree_plan_rows,
            "published fallback DB",
            "plan store (tree)",
        );

        let diff_report = format!(
            "fallback db digest {fallback_digest}, tree digest {fallback_tree:?}, \
             --force db digest {force_digest}, --force tree digest {force_tree:?}\n\
             refusal: {refusal:?}\n\
             diverging authored/transient rows (fallback vs --force):\n{}\n\
             plan rows (published fallback DB vs plan store):\n{}",
            if diverging.is_empty() {
                "(none)".to_string()
            } else {
                diverging.join("\n")
            },
            if transient_diverging.is_empty() {
                "(none)".to_string()
            } else {
                transient_diverging.join("\n")
            }
        );

        // The state under test: the plain scan took the whole-base full-load
        // fallback.
        assert!(
            fallback_log.contains("[scan] incremental:"),
            "the commit + edit must take the delta dispatch: {fallback_log}"
        );
        assert!(
            fallback_log.contains("[scan] running go frontend")
                && fallback_log.contains("[scan] running json frontend")
                && fallback_log.contains("[scan] running misc frontend")
                && fallback_log.contains("[scan] running agent frontend")
                && !fallback_log.contains("[scan] running toml frontend"),
            "every unit-less file is promoted, so the scan must spawn go, json (the changed \
             node file), misc and agent, never toml: {fallback_log}"
        );
        assert!(
            fallback_log.contains(
                "[load] full-load fallback: re-emitted file scope covers the whole base — \
                 skipping the splice"
            ),
            "the whole-base delta must take the full-load fallback: {fallback_log}"
        );
        assert!(
            fallback_log.contains("[load] full-load fallback: re-assembling the full graph"),
            "the whole-base gate must re-assemble the full graph: {fallback_log}"
        );
        assert!(
            !fallback_log.contains("[load] splice:")
                && !fallback_log.contains("full load skipped")
                && fallback_log.contains("[load] writing parquet load files"),
            "the whole-base delta must full-load, never splice: {fallback_log}"
        );
        assert!(
            force_log.contains("[load] writing parquet load files")
                && !force_log.contains("full load skipped"),
            "the reference must be a from-scratch full rebuild: {force_log}"
        );

        // The oracle: the fallback's published rows are the tree's. The tree
        // digest must be COMPUTABLE first — `tree_authored_identity` validates
        // every `implemented-by` against the published DB's code universe, so an
        // Err names exactly the code ref the fallback dropped.
        let fallback_tree_digest = match &fallback_tree {
            Ok(digest) => digest.clone(),
            Err(err) => panic!(
                "the full-load fallback must publish a DB the tree's authored digest can be \
                 computed against: {err:#}\n{diff_report}"
            ),
        };
        assert_eq!(
            fallback_digest, fallback_tree_digest,
            "the full-load fallback must publish the tree's authored digest\n{diff_report}"
        );
        assert_eq!(
            fallback_digest, force_digest,
            "the full-load fallback's authored digest must equal a --force rebuild's\n{diff_report}"
        );
        assert!(
            fallback_rows == force_rows,
            "the full-load fallback's authored/transient rows must equal a --force rebuild's\n{diff_report}"
        );
        // The `--force` rebuild is the correctness reference: it re-runs every
        // present-file frontend, so its published DB and the tree agree again.
        assert_eq!(
            force_tree.as_deref().ok(),
            Some(force_digest.as_str()),
            "the --force reference must recover a consistent authored digest\n{diff_report}"
        );
        assert!(
            refusal.is_none(),
            "the next bookkeeping mutation must be admitted, not refused: {refusal:?}\n{diff_report}"
        );

        // End-to-end: the worktree stays mutable — a real plan mutation lands.
        let _ = apg_cli(
            &wt,
            &home_s,
            &["plan", "task", "status", PROJECT, TASK2, "started"],
        );
        let _ = apg_cli(
            &wt,
            &home_s,
            &["plan", "task", "status", PROJECT, TASK2, "done"],
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The guard-preserving e2e verification of the
    /// `SeedFallback::UnrepresentedAuthored` authored-digest guard and the
    /// assembly fix.
    ///
    /// Three things are pinned on a scratch `/tmp` repo, never this one:
    ///
    /// 1. The refusal still FIRES. With a matching content key but a seed DB
    ///    that does not represent the tree's authored/transient rows,
    ///    `seed_checked` returns `UnrepresentedAuthored` — asserted directly at
    ///    the seed seam on the REAL seed DB and the tree's own digest, so the
    ///    assembly change cannot have weakened the comparison.
    /// 2. BOTH reuse paths publish a DB equal to a `--force` rebuild of the
    ///    same tree, in the authored DIGEST and the authored/transient ROW SET:
    ///    a content-key-aligned Go-body delta spawns only the go frontend (the
    ///    toml manifest, misc files and agent definition skipped and reused) and
    ///    the re-emitted go scope no longer covers the whole base, so it takes
    ///    the splice (`[load] splice:` / `full load skipped`, never the
    ///    full-load fallback); a late spec row plus source edit with the shared
    ///    store's units reclaimed for the unchanged files (the assembly gap)
    ///    promotes every unit-less unchanged file into the target set, so every
    ///    present-file language spawns and the whole-base gate takes the
    ///    full-load fallback — so both paths are exercised while the seed's own
    ///    `UnrepresentedAuthored` refusal is still asserted directly at its
    ///    seam.
    /// 3. A diverged DB is still declared stale. Dropping one authored row from
    ///    `db.lbug` alone makes `freshness_differences` name `authored digest`,
    ///    and the next plain scan restores it so the DB equals the tree and the
    ///    `--force` reference again.
    ///
    /// Scratch `/tmp` repo + candidate binary only
    /// (`global.constraint.no-real-project-test`); real Go frontend scans, real
    /// `db.lbug` files and a real git checkout are real I/O, so this is
    /// `#[ignore]`d e2e (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/db.lbug/git); run via cargo test-e2e"]
    fn authored_digest_fallback_and_splice_paths_match_a_force_rebuild() {
        use apg::schema::Record;
        use apg::testutil::{Repo, node, out_edge, wt_commit_paths};

        const PROJECT: &str = "adfm";
        /// The real Function the authored edges name (`go.mod` module
        /// `scratch`, package `b`).
        const TARGET: &str = "go.scratch/b.Foo";
        /// The plan's planned `creates` target.
        const PLANNED: &str = "go.scratch/a.New";
        const COMPONENT: &str = "solution.component.foo-cmp";
        const AGENT: &str = "agent.implementer";
        const TASK1: &str = "adfm/plan.phase-01.task-1";
        const TASK2: &str = "adfm/plan.phase-01.task-2";

        let repo = Repo::new("authored-digest-matrix");
        let wt = repo.start_project(PROJECT);
        let apg_root = repo.project_apg_root(PROJECT);
        let home = sibling_home(&repo, "authored-digest-matrix");
        let home_s = home.to_str().unwrap();
        let db = apg_root.join(".trans").join("db.lbug");

        let write = |rel: &str, content: &str| {
            let path = wt.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
        };
        write("go.mod", "module scratch\n\ngo 1.21\n");
        write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 1 }\n",
        );
        write(
            "b/b.go",
            "package b\n\n// Foo is the untouched seed-only target.\nfunc Foo() int { return 2 }\n",
        );
        write(
            ".opencode/agents/implementer.md",
            "# Implementer\n\nCore implementation.\n",
        );

        // The unchanged durable spec: an implementation-layer Note `details`
        // and a solution Component `implemented-by`, both onto the real
        // `b.Foo`. Code endpoints have no node file, so each edge carries only
        // its spec-side half.
        let mut note = node("implementation", "note", "foo-note");
        note.body = "the note that details the seed-only target".to_string();
        note.out = vec![out_edge("details", TARGET)];
        apg::layers::write_node(&apg_root, &note).unwrap();
        let mut component = node("solution", "component", "foo-cmp");
        component.body = "the component that implements the seed-only target".to_string();
        component.out = vec![out_edge("implemented-by", TARGET)];
        apg::layers::write_node(&apg_root, &component).unwrap();

        // The branch-local plan store (gitignored, so outside the git delta):
        // two Agent-assigned tasks, a real-code `modify`, a planned `create`,
        // and one `implements` onto the Component.
        let plan_records = [
            Record::PlanPhase {
                fqn: "adfm/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "d".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: TASK1.into(),
                title: "Splice".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "adfm/plan.phase-01".into(),
                to: TASK1.into(),
                properties: NodeProperties::default(),
            },
            Record::Task {
                fqn: TASK2.into(),
                title: "Fallback".into(),
                status: "pending".into(),
            },
            Record::Contains {
                from: "adfm/plan.phase-01".into(),
                to: TASK2.into(),
                properties: NodeProperties::default(),
            },
            Record::AssignedTo {
                from: TASK1.into(),
                to: AGENT.into(),
            },
            Record::AssignedTo {
                from: TASK2.into(),
                to: AGENT.into(),
            },
            Record::Implements {
                from: TASK1.into(),
                to: COMPONENT.into(),
            },
            Record::FunctionModify {
                from: TASK1.into(),
                to: TARGET.into(),
            },
            Record::PlannedNode {
                fqn: PLANNED.into(),
                kind: "function".into(),
                name: "New".into(),
                parent: "go.scratch/a".into(),
            },
            Record::FunctionCreate {
                from: TASK2.into(),
                to: PLANNED.into(),
            },
        ];
        let plan_path = apg_root
            .join(".trans")
            .join("plans")
            .join(format!("{PROJECT}.jsonl"));
        std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
        std::fs::write(
            &plan_path,
            plan_records
                .iter()
                .map(|r| serde_json::to_string(r).unwrap() + "\n")
                .collect::<String>(),
        )
        .unwrap();

        wt_commit_paths(&wt, &["."], "fixture: source, spec and the branch plan");

        // One `apg scan .` (plus `extra`) in the worktree; returns its stderr
        // log (the `[scan]`/`[load]` decision lines).
        let scan = |extra: &[&str]| {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_ok(&wt, home_s, &args).stderr).into_owned()
        };
        // The published DB's authored digest and authored/transient row set.
        let published = || {
            (
                seed_authored_identity(&db).expect("published db authored digest"),
                authored_snapshot(&db),
            )
        };

        // The cold scan full-loads: the seed every later path starts from.
        let cold_log = scan(&[]);
        assert!(
            cold_log.contains("[load] writing parquet load files")
                && !cold_log.contains("full load skipped"),
            "the cold scan must full-load: {cold_log}"
        );

        // ---- (2a) The Go-body delta: the SPLICE -----------------------------
        // A same-FQN body change commits; the changed path maps to the go
        // language only, so only the go frontend spawns (the toml manifest,
        // misc files and agent definition are skipped and reused). The
        // re-emitted go scope no longer covers the whole base, so the delta
        // splices instead of taking the full-load fallback.
        write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 11 }\n",
        );
        wt_commit_paths(&wt, &["a/a.go"], "splice: leaf body change");
        let splice_log = scan(&[]);
        assert!(
            splice_log.contains("[scan] running go frontend")
                && !splice_log.contains("[scan] running toml frontend")
                && !splice_log.contains("[scan] running misc frontend")
                && !splice_log.contains("[scan] running agent frontend"),
            "the one-file Go edit must spawn only the go frontend; toml, misc and agent are \
             skipped and reused: {splice_log}"
        );
        assert!(
            splice_log.contains("full load skipped") && splice_log.contains("[load] splice:"),
            "the re-emitted go scope no longer covers the whole base, so the delta must \
             splice: {splice_log}"
        );
        assert!(
            !splice_log.contains("[load] full-load fallback")
                && !splice_log.contains("[load] writing parquet load files"),
            "the spliced delta must never take a full load: {splice_log}"
        );
        let splice_tree = tree_authored_identity(&apg_root).expect("tree digest after the splice");
        let (splice_digest, splice_rows) = published();
        assert_eq!(
            splice_digest, splice_tree,
            "the splice must publish the tree's authored digest"
        );

        let force1_log = scan(&["--force"]);
        assert!(
            force1_log.contains("[load] writing parquet load files")
                && !force1_log.contains("full load skipped"),
            "the reference must be a from-scratch full rebuild: {force1_log}"
        );
        let (force1_digest, force1_rows) = published();
        let force1_tree = tree_authored_identity(&apg_root).expect("tree digest after --force");
        let splice_diff = row_diff(&splice_rows, &force1_rows, "splice", "--force");
        assert_eq!(
            splice_digest,
            force1_digest,
            "the splice's authored digest must equal a --force rebuild's\n{}",
            splice_diff.join("\n")
        );
        assert!(
            splice_rows == force1_rows,
            "the splice's authored/transient rows must equal a --force rebuild's\n{}",
            splice_diff.join("\n")
        );
        assert_eq!(
            force1_tree, force1_digest,
            "the --force reference must agree with the tree"
        );

        // ---- (1) The refusal still fires, (2b) the full-load fallback -------
        // A durable spec row the last scan never saw plus a source edit: the
        // seed DB cannot represent the tree's authored rows.
        let mut late = node("solution", "component", "late-cmp");
        late.body = "the component the last scan never saw".to_string();
        late.out = vec![out_edge("implemented-by", TARGET)];
        apg::layers::write_node(&apg_root, &late).unwrap();
        write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 42 }\n",
        );
        wt_commit_paths(&wt, &["."], "fallback: late spec row, source edit");

        // The guard's own verdict, on the real seed DB with the tree's digest:
        // matching content key, differing authored rows → refusal.
        let seed_digest = seed_authored_identity(&db).expect("seed db authored digest");
        let tree_digest = tree_authored_identity(&apg_root).expect("pre-scan tree digest");
        assert_ne!(
            seed_digest, tree_digest,
            "the fixture must genuinely leave the seed unrepresenting the tree"
        );
        let seed_key = recorded_content_key(&db).expect("seed content key");
        match seed_checked(&db, seed_key.as_deref(), &tree_digest) {
            SeedDecision::FullLoad(SeedFallback::UnrepresentedAuthored { assembled, seed }) => {
                assert_eq!(assembled, tree_digest);
                assert_eq!(seed, seed_digest);
            }
            SeedDecision::FullLoad(other) => {
                panic!("expected UnrepresentedAuthored, got: {}", other.describe())
            }
            SeedDecision::Seed(_) => {
                panic!("an unrepresented seed must never splice: the DB would diverge")
            }
        }

        // The phase-1 bug's assembly gap: the shared store reclaims this
        // worktree's per-file units (its documented cache-miss path) while the
        // manifest/scan rows survive, so the fallback must re-emit the affected
        // unchanged files rather than silently drop their code.
        let reclaimed = reclaim_cached_units(&apg_root, &wt);
        assert!(
            reclaimed > 0,
            "the fixture must reclaim the cached units for the unchanged files"
        );

        let fallback_log = scan(&[]);
        assert!(
            fallback_log.contains(
                "[load] full-load fallback: re-emitted file scope covers the whole base — \
                 skipping the splice"
            ),
            "the whole-base delta must take the full-load fallback: {fallback_log}"
        );
        assert!(
            fallback_log.contains("[load] full-load fallback: re-assembling the full graph"),
            "the whole-base gate must re-assemble the full graph: {fallback_log}"
        );
        assert!(
            !fallback_log.contains("[load] splice:")
                && !fallback_log.contains("full load skipped")
                && fallback_log.contains("[load] writing parquet load files"),
            "the whole-base delta must full-load, never splice: {fallback_log}"
        );
        let (fallback_digest, fallback_rows) = published();
        let fallback_tree = tree_authored_identity(&apg_root).expect("fallback tree digest");

        let force2_log = scan(&["--force"]);
        assert!(
            force2_log.contains("[load] writing parquet load files")
                && !force2_log.contains("full load skipped"),
            "the reference must be a from-scratch full rebuild: {force2_log}"
        );
        let (force2_digest, force2_rows) = published();
        let fallback_diff = row_diff(&fallback_rows, &force2_rows, "fallback", "--force");
        assert_eq!(
            fallback_digest,
            fallback_tree,
            "the full-load fallback must publish the tree's authored digest\n{}",
            fallback_diff.join("\n")
        );
        assert_eq!(
            fallback_digest,
            force2_digest,
            "the full-load fallback's authored digest must equal a --force rebuild's\n{}",
            fallback_diff.join("\n")
        );
        assert!(
            fallback_rows == force2_rows,
            "the full-load fallback's authored/transient rows must equal a --force rebuild's\n{}",
            fallback_diff.join("\n")
        );

        // ---- (3) A diverged DB is still declared stale and recovers ---------
        // Drop one authored row from `db.lbug` ONLY; the tree still carries it.
        stop_live_session(&apg_root);
        let deleted = apg::testutil::detach_node(&apg_root, "solution.component.late-cmp");
        assert_eq!(deleted, 1, "exactly one authored row must be dropped");
        let state = apg::git::git_state(&apg_root);
        let differing = match apg::git::freshness_differences(&apg_root, &state) {
            apg::git::FreshnessSnapshot::Stale { differing, .. } => differing,
            apg::git::FreshnessSnapshot::Fresh { .. } => {
                panic!("a diverged DB must never read fresh")
            }
            apg::git::FreshnessSnapshot::NotApplicable { differing, .. } => {
                panic!(
                    "a diverged DB in an existing repo must not be not-applicable: {differing:?}"
                )
            }
            apg::git::FreshnessSnapshot::Contended { .. } => {
                panic!("a readable fixture must never read contended")
            }
        };
        assert!(
            !differing.is_empty(),
            "a stale verdict always names at least one differing input"
        );
        assert!(
            differing.contains(&"authored digest"),
            "a diverged DB must still be declared stale by the authored digest: {differing:?}"
        );
        assert!(
            !apg::git::is_fresh(&apg_root),
            "a diverged DB must not be reused by the freshness fast path"
        );

        let recover_log = scan(&[]);
        let (recovered_digest, recovered_rows) = published();
        assert_eq!(
            recovered_digest, force2_digest,
            "the next scan must restore the dropped authored row: {recover_log}"
        );
        assert!(
            recovered_rows == force2_rows,
            "the recovered DB's rows must equal the --force reference's"
        );
        assert!(
            apg::git::is_fresh(&apg_root),
            "the recovered DB must be fresh again: {recover_log}"
        );

        stop_live_session(&apg_root);
        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A non-warm full scan REPLACES a present-but-poisoned module
    /// scaffolding record instead of keeping it.
    ///
    /// The store's full-scan fact-set replacement in `record` skips a language
    /// only when its stored fact set already equals the emitted extraction, so a
    /// warm replay persists nothing while the non-warm full scan replaces a
    /// present record even when it is structurally complete but poisoned. This
    /// test seeds a deliberately poisoned record under
    /// exactly the digest the scan will compute, runs the candidate binary's real
    /// `apg scan . --force`, and asserts the record now holds the complete
    /// module set again — then replays it through the warm/reuse assembly.
    ///
    /// The fixture is a scratch `/tmp` Go repo (`go.mod` module `scratch`,
    /// packages `a` and `b`) whose extraction carries the pure-intermediate
    /// module `go.scratch` — a module with no `File` child, expressible only by
    /// the scaffolding record. The cold scan records the complete record; the
    /// test drops `go.scratch` from it through the `FactStore` API and commits.
    /// `apg scan . --force` must heal it: the record equals the cold scan's
    /// complete record again, and a replay of the healed record publishes
    /// `go.scratch` (the module and its `Language` edge), so the warm universe
    /// an `implemented-by` validation reads no longer omits it.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/db.lbug/git); run via cargo test-e2e"]
    fn forced_scan_heals_a_poisoned_scaffolding_record() {
        use apg::cache::{FactStore, Manifest, ModuleScaffolding};
        use apg::delta::ScanRecord;
        use apg::ingest::{IngestOptions, Reuse, ingest_with_reuse};
        use apg::schema::Record;
        use apg::testutil::Repo;

        // ---- The candidate binary's real `apg scan . --force` ---------------
        let repo = Repo::new("poisoned-scaffolding");
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("a/a.go", "package a\n\nfunc A() int { return 1 }\n");
        repo.write("b/b.go", "package b\n\nfunc B() int { return 2 }\n");
        repo.write("README.md", "# scratch\n");
        repo.commit_all("fixture");
        let home = sibling_home(&repo, "poisoned-scaffolding");
        let home_s = home.to_str().unwrap().to_string();

        // The cold full scan records the complete scaffolding (a full scan's
        // graph is complete), the baseline this fixture poisons.
        let _ = apg_ok(&repo.root, &home_s, &["scan", "."]);

        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
        let store_root = store.root.clone();
        let record: ScanRecord = postcard::from_bytes(
            &store
                .scan(apg::cache::worktree_id(&repo.root))
                .expect("the cold scan records this worktree's scan row"),
        )
        .expect("decode the scan record");
        let manifest = Manifest::build(&repo.root);
        let digest = ModuleScaffolding::inputs_digest("go", &manifest.entries);
        let correct = store
            .scaffolding("go", &record.cache_key, &digest)
            .expect("the cold scan records the go scaffolding under the observed inputs");
        assert!(
            correct.modules.len() >= 3,
            "the Go fixture must carry the module and its two package modules: {:?}",
            correct.modules
        );
        // A pure-intermediate module has no direct `File` child, so only the
        // scaffolding record can carry it.
        let intermediate = correct
            .modules
            .iter()
            .find(|m| !correct.files.contains_key(*m))
            .expect("the Go fixture carries a pure-intermediate module")
            .clone();

        // The poisoned record: the same inputs digest, missing the
        // pure-intermediate module (and every edge naming it).
        let mut poisoned = correct.clone();
        poisoned
            .modules
            .retain(|m| m.as_str() != intermediate.as_str());
        poisoned
            .language_edges
            .retain(|(_, m)| m.as_str() != intermediate.as_str());
        poisoned.edges.retain(|(a, b)| {
            a.as_str() != intermediate.as_str() && b.as_str() != intermediate.as_str()
        });
        poisoned.files.remove(&intermediate);
        assert_ne!(poisoned, correct, "the poison must genuinely omit a module");
        assert!(!poisoned.modules.contains(&intermediate));

        store
            .put_scaffolding("go", &poisoned, &record.cache_key, &digest)
            .unwrap();
        store.save_index().unwrap();
        assert_eq!(
            store
                .scaffolding("go", &record.cache_key, &digest)
                .expect("the poisoned record is present"),
            poisoned,
            "the fixture must seed the poisoned record before the scan"
        );
        // Release the store's lock before the child opens it.
        drop(store);

        let force_log =
            String::from_utf8_lossy(&apg_ok(&repo.root, &home_s, &["scan", ".", "--force"]).stderr)
                .into_owned();
        assert!(
            force_log.contains("[load] writing parquet load files")
                && !force_log.contains("full load skipped"),
            "--force must be a from-scratch full rebuild: {force_log}"
        );
        assert!(
            !force_log.contains("scaffolding replacement skipped"),
            "the replacement must commit: {force_log}"
        );

        // (a) The record was REPLACED, not kept: it equals the complete cold
        // scan's record, so the omission is healed.
        let healed = FactStore::at(store_root.clone())
            .load()
            .scaffolding("go", &record.cache_key, &digest)
            .expect("the forced scan rewrites the record under the same inputs digest");
        assert_eq!(
            healed, correct,
            "the non-warm full scan must replace the poisoned record with the complete extraction"
        );
        assert!(
            healed.modules.contains(&intermediate),
            "the healed record must carry the pure-intermediate module: {:?}",
            healed.modules
        );

        // (b) The healed record's warm/reuse replay publishes the module, so
        // the universe an `implemented-by` validation reads no longer omits it.
        let go_langs: BTreeSet<String> = ["go".to_string()].into_iter().collect();
        let universe =
            apg::warm::warm_universe(&store_root, &record.cache_key, &manifest, &go_langs);
        assert!(
            universe.contains(&intermediate),
            "the warm universe must carry the healed module (no false spec drift): {universe:?}"
        );
        let go_files: Vec<(String, String, String)> = manifest
            .entries
            .iter()
            .filter(|(rel, _)| apg::incremental::language_of(rel.as_str()) == "go")
            .map(|(rel, oid)| (rel.clone(), "go".to_string(), oid.clone()))
            .collect();
        let replay_store = FactStore::at(store_root.clone()).load();
        let reuse = Reuse {
            store: &replay_store,
            cache_key: &record.cache_key,
            files: go_files,
            reader_root: repo.root.to_string_lossy().into_owned(),
            skipped_langs: ["go".to_string()].into_iter().collect(),
        };
        let records = vec![Record::ScanMeta {
            git_sha: Some("force-sha".into()),
            git_clean: Some(true),
            content_key: Some("force-key".into()),
            scanned_at: "2026-01-02T00:00:00Z".into(),
        }];
        let (assembled, _) = ingest_with_reuse(
            records,
            &IngestOptions {
                blacklist: &[],
                language: "go",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            Some(&reuse),
            None,
        );
        assert_eq!(
            assembled.nodes.get(&intermediate).map(|n| n.kind),
            Some(NodeKind::Module),
            "the replay must publish the healed pure-intermediate module: {:?}",
            assembled.nodes.keys().collect::<Vec<_>>()
        );
        assert!(
            assembled
                .contains
                .contains(&("go".to_string(), intermediate.clone())),
            "the replay must publish the module's Language edge"
        );
        for (a, b) in &correct.edges {
            assert!(
                assembled.contains.contains(&(a.clone(), b.clone())),
                "the replay must publish the healed hierarchy edge {a} -> {b}"
            );
        }
        drop(replay_store);

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The non-warm full-scan `replace_scaffolding` REPLACES a chain-less
    /// language scaffolding record with the complete extraction, so the next
    /// warm replay publishes the file-less namespace chain.
    ///
    /// An in-memory graph carries the file-less C# namespace chain
    /// (`csharp.Apg` → `csharp.Apg.CsharpFrontend` →
    /// `csharp.Apg.CsharpFrontend.Tests`), and a chain-less `csharp` record
    /// seeded in the on-disk `FactStore` publishes no `csharp.Apg` on replay.
    /// The production `replace_scaffolding` — the non-warm full-scan
    /// replacement path (empty target set, `warm = false`) — restores the
    /// record, and the next replay publishes every namespace `Module`, its
    /// `Language` edge and the `Module -> Module` hierarchy. Nothing here
    /// spawns a frontend or the CLI.
    #[test]
    #[ignore = "e2e tier: real I/O (the scratch(\"poisoned-csharp\") directory and the on-disk FactStore); run via cargo test-e2e"]
    fn replace_scaffolding_restores_a_chain_less_namespace_record() {
        use apg::cache::{CacheKey, FactStore, Manifest, ModuleScaffolding, ScanConfigKey};
        use apg::ingest::{IngestOptions, Reuse, ingest_with_reuse};
        use apg::schema::Record;

        let dir = scratch("poisoned-csharp");
        let changed = "/x/go/changed.go".to_string();
        let skipped = "/x/csharp/Tests.cs".to_string();
        let graph = multi_lang_previous(&changed, &skipped);
        let manifest = Manifest {
            root: "/x".to_string(),
            entries: [
                ("go/changed.go".to_string(), "oid-changed".to_string()),
                ("csharp/Tests.cs".to_string(), "oid-skipped".to_string()),
            ]
            .into_iter()
            .collect(),
        };
        let key = CacheKey::compute(&ScanConfigKey {
            languages: vec!["go".into(), "csharp".into()],
            ..Default::default()
        });
        let digest = ModuleScaffolding::inputs_digest("csharp", &manifest.entries);
        let extracted = ModuleScaffolding::extract(&graph, Path::new("/x"));
        let correct = extracted
            .get("csharp")
            .expect("the graph carries the csharp namespace chain")
            .clone();
        for m in ["csharp.Apg", "csharp.Apg.CsharpFrontend"] {
            assert!(
                correct.modules.contains(&m.to_string()),
                "the extraction must carry the file-less namespace module {m}: {:?}",
                correct.modules
            );
        }
        // The chain-less record: only the file-anchored leaf module survives.
        let leaf = "csharp.Apg.CsharpFrontend.Tests";
        let mut poisoned = correct.clone();
        poisoned.modules.retain(|m| m.as_str() == leaf);
        poisoned.language_edges.retain(|(_, m)| m.as_str() == leaf);
        poisoned.edges.clear();
        poisoned.files.retain(|m, _| m.as_str() == leaf);
        assert_ne!(poisoned, correct);
        assert!(!poisoned.modules.contains(&"csharp.Apg".to_string()));

        let store_root = dir.join("facts");
        {
            let store = FactStore::at(store_root.clone()).load();
            store
                .put_scaffolding("csharp", &poisoned, &key, &digest)
                .unwrap();
            store.save_index().unwrap();
            assert_eq!(
                store.scaffolding("csharp", &key, &digest).unwrap(),
                poisoned,
                "the fixture must seed the chain-less csharp record"
            );
        }
        let records = || {
            vec![Record::ScanMeta {
                git_sha: Some("newsha".into()),
                git_clean: Some(true),
                content_key: Some("newkey".into()),
                scanned_at: "2026-01-02T00:00:00Z".into(),
            }]
        };
        let opts = IngestOptions {
            blacklist: &[],
            language: "csharp",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };
        // The chain-less record cannot publish the namespace chain.
        {
            let store = FactStore::at(store_root.clone()).load();
            let (before, _) = ingest_with_reuse(
                records(),
                &opts,
                Some(&Reuse {
                    store: &store,
                    cache_key: &key,
                    files: vec![(
                        "csharp/Tests.cs".to_string(),
                        "csharp".to_string(),
                        "oid-skipped".to_string(),
                    )],
                    reader_root: "/x".to_string(),
                    skipped_langs: ["csharp".to_string()].into_iter().collect(),
                }),
                None,
            );
            assert!(
                !before.nodes.contains_key("csharp.Apg"),
                "a chain-less record must not publish the file-less namespace module: {:?}",
                before.nodes.keys().collect::<Vec<_>>()
            );
            assert!(!before.contains.contains(&(
                "csharp.Apg".to_string(),
                "csharp.Apg.CsharpFrontend".to_string()
            )));
        }

        // The production non-warm full-scan replacement path (empty target set,
        // `warm = false`): it overwrites every language's record.
        apg::incremental::replace_scaffolding(
            &store_root,
            &key,
            Path::new("/x"),
            &graph,
            &manifest,
        )
        .unwrap();
        {
            let store = FactStore::at(store_root.clone()).load();
            let healed = store
                .scaffolding("csharp", &key, &digest)
                .expect("the replacement writes the csharp record");
            assert_eq!(
                healed, correct,
                "the replacement must overwrite the chain-less record with the full extraction"
            );
        }

        // The next warm replay publishes every namespace Module with no drift
        // abort, and the warm universe (what `implemented-by` validation reads)
        // carries the chain.
        let csharp_langs: BTreeSet<String> = ["csharp".to_string()].into_iter().collect();
        let universe = apg::warm::warm_universe(&store_root, &key, &manifest, &csharp_langs);
        assert!(
            universe.contains("csharp.Apg"),
            "the warm universe must carry the healed namespace chain: {universe:?}"
        );
        {
            let store = FactStore::at(store_root.clone()).load();
            let (after, _) = ingest_with_reuse(
                records(),
                &opts,
                Some(&Reuse {
                    store: &store,
                    cache_key: &key,
                    files: vec![(
                        "csharp/Tests.cs".to_string(),
                        "csharp".to_string(),
                        "oid-skipped".to_string(),
                    )],
                    reader_root: "/x".to_string(),
                    skipped_langs: ["csharp".to_string()].into_iter().collect(),
                }),
                None,
            );
            for m in &correct.modules {
                assert_eq!(
                    after.nodes.get(m).map(|n| n.kind),
                    Some(NodeKind::Module),
                    "the replay must publish the namespace module {m}: {:?}",
                    after.nodes.keys().collect::<Vec<_>>()
                );
                assert!(
                    after.contains.contains(&("csharp".to_string(), m.clone())),
                    "the replay must publish the Language edge for {m}"
                );
            }
            for (a, b) in &correct.edges {
                assert!(
                    after.contains.contains(&(a.clone(), b.clone())),
                    "the replay must publish the namespace hierarchy edge {a} -> {b}"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole-base fallback and warm reuse paths publish the same five code
    /// tables — every `Language`, `Module`, `File`, `Struct` and `Function` row
    /// — a `--force` rebuild of the same scratch tree publishes.
    ///
    /// A `/tmp` Go + Markdown tree gives the reused streams both module shapes:
    /// Go's pure-intermediate `go.scratch` Module (no `File` child, expressible
    /// only by the scaffolding record) and Markdown's file-anchored root
    /// Module. After one cold full load:
    ///
    /// 1. the whole-base full-load fallback: the shared store's unchanged-file
    ///    units are reclaimed, a durable spec row the seed never saw is written
    ///    and one Go file is edited — the reclaim promotes every unit-less
    ///    unchanged file into the target set, so the scan spawns the present-file
    ///    languages (go, md, misc) plus json for the changed node file (emitting
    ///    nothing), never toml, and the re-emitted file scope covers the whole
    ///    base, so the whole-base gate skips the splice and the fallback
    ///    re-assembles the full graph;
    /// 2. the warm replay: the seed `db.lbug` is dropped with the tree
    ///    unchanged, so the scan re-assembles from the shared fact store with no
    ///    frontend run at all;
    /// 3. the reference: `apg scan . --force`.
    ///
    /// Each reuse path's five tables must equal the reference's row for row (a
    /// diff names the arm, the table and the missing/extra FQN), so a reuse path
    /// that drops a `Language`, a file-less namespace `Module` or any located
    /// row cannot pass on counts alone.
    ///
    /// Scratch `/tmp` repo + candidate binary + spawned Go/Markdown frontends:
    /// real I/O, so this is `#[ignore]`d e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go+md frontends/db.lbug/git); run via cargo test-e2e"]
    fn reuse_paths_match_a_force_rebuild_on_every_code_table() {
        use apg::testutil::{Repo, node, out_edge};

        /// The five code tables the reuse paths must reproduce.
        const TABLES: [&str; 5] = ["Language", "Module", "File", "Struct", "Function"];
        /// The real Function the late spec row names (`go.mod` module
        /// `scratch`, package `b`).
        const TARGET: &str = "go.scratch/b.Foo";

        let repo = Repo::new("reuse-code-tables");
        let home = sibling_home(&repo, "reuse-code-tables");
        let home_s = home.to_str().unwrap();
        let apg_root = repo.apg_root();
        let db = apg_root.join(".trans").join("db.lbug");

        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 1 }\n",
        );
        repo.write(
            "b/b.go",
            "package b\n\n// Foo is the untouched seed-only target.\nfunc Foo() int { return 2 }\n\n\
             // Item is the untouched located Struct.\ntype Item struct{ N int }\n",
        );
        repo.write(
            "README.md",
            "# scratch\n\nThe Markdown structural stream.\n",
        );
        repo.commit_all("fixture: multi-language source");

        let scan = |extra: &[&str]| -> String {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            String::from_utf8_lossy(&apg_ok(&repo.root, home_s, &args).stderr).into_owned()
        };
        // Every row of the five code tables of the published DB (per table the
        // FQN and, for the located tables, its line span).
        let code_tables = |arm: &str| -> BTreeMap<&'static str, BTreeSet<String>> {
            let published = Database::new(&db, fixture_db_config().read_only(true))
                .unwrap_or_else(|e| panic!("{arm}: open {}: {e}", db.display()));
            let conn = Connection::new(&published).unwrap();
            let mut out: BTreeMap<&'static str, BTreeSet<String>> = BTreeMap::new();
            for table in TABLES {
                let columns = if table == "Language" || table == "Module" {
                    "n.fqn".to_string()
                } else {
                    "n.fqn, n.start_line, n.end_line".to_string()
                };
                let (_, rows) =
                    query_rows(&conn, &format!("MATCH (n:{table}) RETURN {columns}")).unwrap();
                out.insert(table, rows.iter().map(|row| row.join("|")).collect());
            }
            out
        };

        // The cold scan full-loads: the seed every later path starts from.
        let cold_log = scan(&[]);
        assert!(
            cold_log.contains("[load] writing parquet load files")
                && !cold_log.contains("full load skipped"),
            "the cold scan must full-load: {cold_log}"
        );
        let cold = code_tables("cold");
        // The fixture must genuinely carry both languages and both module
        // shapes, or an equality over empty sets would pass vacuously.
        for language in ["go", "md"] {
            assert!(
                cold["Language"].contains(language),
                "the fixture must carry the {language} Language row: {:?}",
                cold["Language"]
            );
        }
        for module in ["go.scratch", "go.scratch/a", "go.scratch/b"] {
            assert!(
                cold["Module"].contains(module),
                "the Go extraction must carry the Module {module}: {:?}",
                cold["Module"]
            );
        }
        assert!(
            cold["File"].iter().any(|f| f.starts_with("README.md|")),
            "the Markdown stream must anchor a File row: {:?}",
            cold["File"]
        );
        assert!(
            cold["Struct"]
                .iter()
                .any(|s| s.starts_with("go.scratch/b.Item|")),
            "the fixture must carry a located Struct row: {:?}",
            cold["Struct"]
        );

        // ---- (1) The whole-base full-load fallback --------------------------
        // A durable spec row the last scan never saw plus a source edit: the
        // reclaimed units promote every unit-less unchanged file into the target
        // set, so the scan spawns the present-file languages (go, md, misc) plus
        // json for the changed node file (emitting nothing), never toml; the
        // re-emitted scope covers the whole base, so the whole-base gate skips
        // the splice and the fallback re-assembles the full graph.
        let mut late = node("solution", "component", "late-cmp");
        late.body = "the component the last scan never saw".to_string();
        late.out = vec![out_edge("implemented-by", TARGET)];
        apg::layers::write_node(&apg_root, &late).unwrap();
        repo.write(
            "a/a.go",
            "package a\n\n// Leaf is the edited leaf.\nfunc Leaf() int { return 11 }\n",
        );
        repo.commit_all("fallback: late spec row, source edit");
        assert!(
            reclaim_cached_units(&apg_root, &repo.root) > 0,
            "the fixture must reclaim the store's units for the unchanged files"
        );
        let fallback_log = scan(&[]);
        assert!(
            fallback_log.contains(
                "[load] full-load fallback: re-emitted file scope covers the whole base — \
                 skipping the splice"
            ),
            "the whole-base delta must take the full-load fallback: {fallback_log}"
        );
        assert!(
            fallback_log.contains("[load] full-load fallback: re-assembling the full graph"),
            "the whole-base gate must re-assemble the full graph: {fallback_log}"
        );
        assert!(
            !fallback_log.contains("[load] splice:")
                && !fallback_log.contains("full load skipped")
                && fallback_log.contains("[load] writing parquet load files"),
            "the whole-base delta must full-load, never splice: {fallback_log}"
        );
        assert!(
            fallback_log.contains("[scan] running go frontend")
                && fallback_log.contains("[scan] running md frontend")
                && fallback_log.contains("[scan] running json frontend")
                && fallback_log.contains("[scan] running misc frontend")
                && !fallback_log.contains("[scan] running toml frontend"),
            "every unit-less file is promoted, so the scan must spawn go, md, json (the changed \
             node file, emitting nothing) and misc, never toml: {fallback_log}"
        );
        let fallback = code_tables("fallback");

        // ---- (2) The warm replay: same tree, no seed, zero frontends --------
        std::fs::remove_file(&db).unwrap();
        let warm_log = scan(&[]);
        assert!(
            warm_log.contains("[scan] warm cache:")
                || warm_log.contains("[scan] incremental: 0 target file(s)"),
            "the unchanged tree must assemble from the warm fact store: {warm_log}"
        );
        assert!(
            warm_log.contains("[load] splice: no previous db.lbug to seed from — full load"),
            "the dropped seed must force the full load: {warm_log}"
        );
        assert!(
            !warm_log.contains("[scan] running "),
            "the warm replay must spawn zero frontends: {warm_log}"
        );
        let warm = code_tables("warm");

        // ---- (3) The reference: a --force rebuild of the same tree ----------
        let force_log = scan(&["--force"]);
        assert!(
            force_log.contains("[load] writing parquet load files")
                && !force_log.contains("full load skipped"),
            "the reference must be a from-scratch full rebuild: {force_log}"
        );
        let force = code_tables("--force");
        assert!(
            force["Module"].contains("go.scratch"),
            "the reference must carry the file-less module: {:?}",
            force["Module"]
        );

        // Per arm, per table: identical row sets, reported per table so the
        // failure names the arm, the table and the missing/extra FQN.
        for (arm, rows) in [("fallback", &fallback), ("warm", &warm)] {
            let mut diffs = Vec::new();
            for table in TABLES {
                diffs.extend(row_diff(
                    &rows[table],
                    &force[table],
                    &format!("{arm} {table}"),
                    &format!("--force {table}"),
                ));
            }
            assert!(
                diffs.is_empty(),
                "the {arm} reuse path must publish every code table row a --force rebuild \
                 publishes\n{}",
                diffs.join("\n")
            );
        }

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A large-unresolved fixture — 12k `UnresolvedCall`, 3k `UnresolvedUse`,
    /// 4.5k `UnresolvedTarget`, 6k `Function`, 1.5k `Struct` — whose targeted
    /// delta newly declares 20 of those targets (plus a wrong-kind pair).
    ///
    /// The cold scan fixes the store's recorded content key; the synthetic seed
    /// then replaces the local `db.lbug` (same key, no `File` row and no
    /// Function/Struct row for the FQNs the delta will declare). The CLI delta
    /// promotes every observed go file (`a/a.go` + the new `decl/targets.go`)
    /// into the target set, whose scope covers the whole base (0 `File` rows),
    /// so the scan takes the full-load fallback instead of
    /// the splice (`pipeline::whole_base_scope_takes_full_load`): asserted on
    /// the CLI scan's log and on the published DB (the synthetic seed rows are
    /// gone, the delta's declarations are real).
    ///
    /// The bounded unresolved-resolution regression — the SPLICE's per-target
    /// literal PK probes + delta-scoped GC, never the pre-fix per-target
    /// `UNWIND`-column cross-product that exhausts the spawned child's 128 MiB
    /// fixture buffer pool (`domain.constraint.db-splice-equivalence` via
    /// `pipeline::try_splice_build`) — is re-anchored on the direct
    /// seed/apply/resolve/publish splice path over the same synthetic large seed
    /// (`seed_unresolved_edges_resolve_to_newly_real_delta_fqns` shows that
    /// path). Asserted on the published DB: each newly-real Function gains its
    /// `Calls` edges and each newly-real Struct its `Uses` edges; the wrong-kind
    /// rows (UnresolvedCall onto a real Struct, UnresolvedUse onto a real
    /// Function) stay unresolved; the 20 resolved `UnresolvedTarget` rows are
    /// GC'd while the two wrong-kind and every untouched target row survive.
    ///
    /// Real `/tmp` git repo + spawned `apg` (the child inherits the `APG_DB_*`
    /// fixture overrides) + the real Go frontend + real `db.lbug` files, so this
    /// is `#[ignore]`d e2e (`global.constraint.test-tier-boundaries`).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/db.lbug/git); run via cargo test-e2e"]
    fn splice_is_taken_on_a_large_unresolved_fixture() {
        use apg::testutil::Repo;

        // The measured shape that exhausts the 128 MiB fixture buffer pool under
        // the pre-fix per-target `UNWIND` resolver.
        const FUNCS: usize = 6_000;
        const STRUCTS: usize = 1_500;
        const CALLS: usize = 12_000;
        const USES: usize = 3_000;
        const OTHER_TARGETS: usize = 4_478;
        const PER_TARGET: usize = 100;
        const RESOLVED: usize = 10;

        let repo = Repo::new("large-unresolved-splice");
        let home = sibling_home(&repo, "large-unresolved-splice");
        let home_s = home.to_str().unwrap();
        let db = repo.apg_root().join(".trans").join("db.lbug");

        // A cold scan of a tiny Go tree records the content-key baseline (the
        // store's recorded Scan row) the later delta is derived from.
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write(
            "a/a.go",
            "package a\n\n// Leaf is untouched.\nfunc Leaf() int { return 1 }\n",
        );
        repo.commit_all("fixture: baseline tree");
        let cold_err = String::from_utf8_lossy(&apg_ok(&repo.root, home_s, &["scan", "."]).stderr)
            .into_owned();
        assert!(
            cold_err.contains("[load] writing parquet load files")
                && !cold_err.contains("full load skipped"),
            "the cold scan must full-load: {cold_err}"
        );
        let content_key = scan_row_of(&db).2;
        assert!(
            !content_key.is_empty(),
            "the cold scan must record a content key"
        );

        // ---- The synthetic large-unresolved seed ---------------------------
        // Its Scan row keeps the cold content key (the seed guard's input) and it
        // carries NO Function/Struct row for the FQNs the delta will declare, so
        // they are `newly_real`.
        let resolved_fns: Vec<String> = (0..RESOLVED)
            .map(|i| format!("go.scratch/decl.TargetF{i}"))
            .collect();
        let resolved_structs: Vec<String> = (0..RESOLVED)
            .map(|i| format!("go.scratch/decl.TargetS{i}"))
            .collect();
        let wrong_struct = "go.scratch/decl.WrongStruct".to_string();
        let wrong_fn = "go.scratch/decl.WrongFn".to_string();
        let fn_names: Vec<String> = (0..FUNCS).map(|j| format!("go.big.src.F{j}")).collect();
        let struct_names: Vec<String> = (0..STRUCTS).map(|k| format!("go.big.ty.S{k}")).collect();
        let other_targets: Vec<String> = (0..OTHER_TARGETS)
            .map(|k| format!("big.other.T{k}"))
            .collect();

        let mut seed_graph = Graph::default();
        let target = |cat: &str| Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some(cat.to_string()),
            ..Node::default()
        };
        for (j, fqn) in fn_names.iter().enumerate() {
            seed_graph.nodes.insert(
                fqn.clone(),
                located(NodeKind::Function, &format!("/big/f{j}.go"), 1, 5),
            );
        }
        for (k, fqn) in struct_names.iter().enumerate() {
            seed_graph.nodes.insert(
                fqn.clone(),
                located(NodeKind::Struct, &format!("/big/s{k}.go"), 1, 5),
            );
        }
        for fqn in resolved_fns
            .iter()
            .chain(resolved_structs.iter())
            .chain([&wrong_struct, &wrong_fn])
            .chain(other_targets.iter())
        {
            seed_graph.nodes.insert(fqn.clone(), target("unknown"));
        }

        // The resolved targets: 100 seed `UnresolvedCall` per newly-real
        // Function and 100 seed `UnresolvedUse` per newly-real Struct.
        for (i, target_fqn) in resolved_fns.iter().enumerate() {
            for u in 0..PER_TARGET {
                seed_graph.unresolved_calls.insert((
                    fn_names[i * PER_TARGET + u].clone(),
                    target_fqn.clone(),
                    String::new(),
                ));
            }
        }
        for (i, target_fqn) in resolved_structs.iter().enumerate() {
            for u in 0..PER_TARGET {
                seed_graph
                    .unresolved_uses
                    .insert((fn_names[i * PER_TARGET + u].clone(), target_fqn.clone()));
            }
        }
        // The wrong-kind pair: an UnresolvedCall onto a newly-real STRUCT and an
        // UnresolvedUse onto a newly-real FUNCTION both stay unresolved.
        for u in 0..PER_TARGET {
            seed_graph.unresolved_calls.insert((
                fn_names[FUNCS - PER_TARGET + u].clone(),
                wrong_struct.clone(),
                String::new(),
            ));
            seed_graph.unresolved_uses.insert((
                fn_names[FUNCS - 2 * PER_TARGET + u].clone(),
                wrong_fn.clone(),
            ));
        }
        // The remaining edges name targets OUTSIDE `newly_real`: untouched.
        for k in 0..(CALLS - 11 * PER_TARGET) {
            seed_graph.unresolved_calls.insert((
                fn_names[k % FUNCS].clone(),
                other_targets[k % OTHER_TARGETS].clone(),
                String::new(),
            ));
        }
        for k in 0..(USES - 11 * PER_TARGET) {
            seed_graph.unresolved_uses.insert((
                fn_names[k % FUNCS].clone(),
                other_targets[(k * 7) % OTHER_TARGETS].clone(),
            ));
        }
        assert_eq!(
            seed_graph.unresolved_calls.len(),
            CALLS,
            "the fixture must carry exactly {CALLS} unresolved calls"
        );
        assert_eq!(
            seed_graph.unresolved_uses.len(),
            USES,
            "the fixture must carry exactly {USES} unresolved uses"
        );
        seed_graph.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("large-sha", &content_key, "2026-01-02T00:00:00Z"),
        );
        build_db(&db, &seed_graph);

        // ---- The delta: a new Go file declaring the 20 targets -------------
        let mut decl = String::from("package decl\n\n");
        for i in 0..RESOLVED {
            decl.push_str(&format!("func TargetF{i}() int {{ return {i} }}\n"));
        }
        for i in 0..RESOLVED {
            decl.push_str(&format!("type TargetS{i} struct {{ N int }}\n"));
        }
        decl.push_str("type WrongStruct struct { N int }\n\nfunc WrongFn() int { return 1 }\n");
        repo.write("decl/targets.go", &decl);
        repo.commit_all("fixture: declare the newly-real targets");

        // ---- The CLI delta must take the full-load fallback ----------------
        // The synthetic seed carries 0 `File` rows, so the re-emitted
        // `decl/targets.go` scope covers the whole base.
        let inc_err = String::from_utf8_lossy(&apg_ok(&repo.root, home_s, &["scan", "."]).stderr)
            .into_owned();
        assert!(
            inc_err.contains("[scan] incremental: 2 target file(s),"),
            "the committed new file must take the delta path with the whole go target set \
             (a/a.go + decl/targets.go): {inc_err}"
        );
        assert!(
            !inc_err.contains("unresolved re-resolution failed")
                && !inc_err.contains("Buffer manager exception"),
            "no buffer-pool blow-up is allowed: {inc_err}"
        );
        assert!(
            inc_err.contains(
                "[load] full-load fallback: re-emitted file scope covers the whole base — \
                 skipping the splice"
            ),
            "the whole-base delta must take the full-load fallback: {inc_err}"
        );
        assert!(
            !inc_err.contains("full load skipped") && !inc_err.contains("[load] splice:"),
            "the whole-base delta must not splice: {inc_err}"
        );
        assert!(
            inc_err.contains("[load] writing parquet load files"),
            "the fallback must run the ordinary full load: {inc_err}"
        );

        // The fallback publishes the re-assembled tree: the synthetic seed rows
        // are gone and the delta's declarations are the real code rows.
        let published = Database::new(&db, fixture_db_config().read_only(true)).unwrap();
        let conn = Connection::new(&published).unwrap();
        let count = |cypher: &str| -> i64 {
            let (_, rows) = query_rows(&conn, cypher).unwrap();
            rows.first()
                .and_then(|r| r.first())
                .and_then(|s| s.parse().ok())
                .unwrap_or(-1)
        };
        assert_eq!(
            count("MATCH (n:Function) WHERE n.fqn STARTS WITH 'go.big.' RETURN count(*)"),
            0,
            "the full-load fallback must drop the synthetic seed's Function rows"
        );
        assert_eq!(
            count("MATCH (n:Struct) WHERE n.fqn STARTS WITH 'go.big.' RETURN count(*)"),
            0,
            "the full-load fallback must drop the synthetic seed's Struct rows"
        );
        assert_eq!(
            count("MATCH (n:Function {fqn: 'go.scratch/decl.TargetF0'}) RETURN count(*)"),
            1,
            "the fallback must publish the delta's newly-real Function row"
        );
        assert_eq!(
            count("MATCH (n:Struct {fqn: 'go.scratch/decl.TargetS0'}) RETURN count(*)"),
            1,
            "the fallback must publish the delta's newly-real Struct row"
        );
        drop(conn);
        drop(published);

        // ---- The bounded unresolved-resolution regression ------------------
        // Re-anchored on the direct seed/apply/resolve/publish splice path over
        // the same synthetic large seed: the CLI delta above no longer splices.
        let mut direct = SeedFixture::new("large-unresolved-splice-direct");
        let direct_dir = direct.root.clone();
        let direct_db = direct.db_path();
        build_db(&direct_db, &seed_graph);
        direct.start();

        // The delta graph for `decl/targets.go`: the 20 resolved targets plus the
        // wrong-kind pair, located in the one target file.
        let mut delta = Graph::default();
        delta.nodes.insert(
            "go.scratch/decl".into(),
            Node {
                kind: NodeKind::Module,
                ..Node::default()
            },
        );
        delta.nodes.insert(
            "decl/targets.go".into(),
            located(NodeKind::File, "decl/targets.go", 1, 60),
        );
        delta
            .contains
            .insert(("go.scratch/decl".into(), "decl/targets.go".into()));
        for target_fqn in &resolved_fns {
            delta.nodes.insert(
                target_fqn.clone(),
                located(NodeKind::Function, "decl/targets.go", 1, 5),
            );
            delta
                .contains
                .insert(("decl/targets.go".into(), target_fqn.clone()));
        }
        for target_fqn in &resolved_structs {
            delta.nodes.insert(
                target_fqn.clone(),
                located(NodeKind::Struct, "decl/targets.go", 1, 5),
            );
            delta
                .contains
                .insert(("decl/targets.go".into(), target_fqn.clone()));
        }
        delta.nodes.insert(
            wrong_struct.clone(),
            located(NodeKind::Struct, "decl/targets.go", 1, 5),
        );
        delta
            .contains
            .insert(("decl/targets.go".into(), wrong_struct.clone()));
        delta.nodes.insert(
            wrong_fn.clone(),
            located(NodeKind::Function, "decl/targets.go", 1, 5),
        );
        delta
            .contains
            .insert(("decl/targets.go".into(), wrong_fn.clone()));
        delta.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("newsha", "newkey", "2026-01-02T00:00:00Z"),
        );

        // `newly_real` exactly as `try_splice_build` computes it: the delta
        // graph's real Function/Struct FQNs minus the previous scan's.
        let previous_code: BTreeSet<String> = seed_graph
            .nodes
            .iter()
            .filter(|(_, n)| matches!(n.kind, NodeKind::Function | NodeKind::Struct))
            .map(|(fqn, _)| fqn.clone())
            .collect();
        let newly_real: BTreeSet<String> = delta
            .nodes
            .iter()
            .filter(|(_, n)| {
                matches!(n.kind, NodeKind::Function | NodeKind::Struct)
                    && n.status.as_deref().is_none_or(str::is_empty)
            })
            .map(|(fqn, _)| fqn.clone())
            .filter(|fqn| !previous_code.contains(fqn))
            .collect();
        assert_eq!(
            newly_real.len(),
            2 * RESOLVED + 2,
            "`newly_real` must be the delta's new declarations: {newly_real:?}"
        );

        let seeded = seed_or_panic(&direct_db);
        let targets: BTreeSet<String> = ["decl/targets.go".to_string()].into_iter().collect();
        let removed: BTreeSet<String> = BTreeSet::new();
        seeded
            .apply(&SpliceDelta {
                graph: &delta,
                targets: &targets,
                removed_fqns: &removed,
                scan: ScanRow {
                    git_sha: Some("newsha".into()),
                    git_clean: Some(true),
                    content_key: Some("newkey".into()),
                    scanned_at: "2026-01-02T00:00:00Z".into(),
                },
            })
            .unwrap();
        {
            // The pipeline's post-apply, pre-publish step. A failure here fails
            // the test loudly rather than being swallowed into a fallback.
            let conn = seeded.conn().unwrap();
            apg::splice::unresolved::resolve_delta_unresolved(&conn, &newly_real).unwrap();
        }
        publish(seeded).unwrap();

        // ---- Correctness of the flipped / kept / GC'd rows -----------------
        let published = Database::new(&direct_db, fixture_db_config().read_only(true)).unwrap();
        let conn = Connection::new(&published).unwrap();
        let pairs = |cypher: &str| -> BTreeSet<(String, String)> {
            let (names, rows) = query_rows(&conn, cypher).unwrap();
            let a = column_index(&names, "a").unwrap();
            let b = column_index(&names, "b").unwrap();
            rows.iter().map(|r| (cell(r, a), cell(r, b))).collect()
        };
        let total = |table: &str| -> i64 {
            let (_, rows) =
                query_rows(&conn, &format!("MATCH ()-[r:{table}]->() RETURN count(*)")).unwrap();
            rows.first()
                .and_then(|r| r.first())
                .and_then(|s| s.parse().ok())
                .unwrap_or(-1)
        };

        let calls = pairs(
            "MATCH (a:Function)-[:Calls]->(b:Function) \
             WHERE b.fqn STARTS WITH 'go.scratch/decl.TargetF' RETURN a.fqn AS a, b.fqn AS b",
        );
        for target_fqn in &resolved_fns {
            let got = calls.iter().filter(|(_, b)| b == target_fqn).count();
            assert_eq!(
                got, PER_TARGET,
                "`{target_fqn}` must gain exactly {PER_TARGET} Calls edges: {calls:?}"
            );
        }
        let uses = pairs(
            "MATCH (a:Function)-[:Uses]->(b:Struct) \
             WHERE b.fqn STARTS WITH 'go.scratch/decl.TargetS' RETURN a.fqn AS a, b.fqn AS b",
        );
        for target_fqn in &resolved_structs {
            let got = uses.iter().filter(|(_, b)| b == target_fqn).count();
            assert_eq!(
                got, PER_TARGET,
                "`{target_fqn}` must gain exactly {PER_TARGET} Uses edges: {uses:?}"
            );
        }

        // The wrong-kind directions survive untouched.
        let kept_calls = pairs(&format!(
            "MATCH (a:Function)-[:UnresolvedCall]->(u:UnresolvedTarget {{fqn: '{wrong_struct}'}}) \
             RETURN a.fqn AS a, u.fqn AS b"
        ));
        assert_eq!(
            kept_calls.len(),
            PER_TARGET,
            "an UnresolvedCall onto a newly-real Struct must stay unresolved: {kept_calls:?}"
        );
        let kept_uses = pairs(&format!(
            "MATCH (a:Function)-[:UnresolvedUse]->(u:UnresolvedTarget {{fqn: '{wrong_fn}'}}) \
             RETURN a.fqn AS a, u.fqn AS b"
        ));
        assert_eq!(
            kept_uses.len(),
            PER_TARGET,
            "an UnresolvedUse onto a newly-real Function must stay unresolved: {kept_uses:?}"
        );

        // The 20 resolved target rows are GC'd; the wrong-kind and untouched
        // rows survive.
        let (_, rows) = query_rows(
            &conn,
            "MATCH (u:UnresolvedTarget) WHERE u.fqn STARTS WITH 'go.scratch/decl.Target' RETURN u.fqn",
        )
        .unwrap();
        assert!(
            rows.is_empty(),
            "the GC must remove every resolved target row: {rows:?}"
        );
        let (_, rows) = query_rows(&conn, "MATCH (u:UnresolvedTarget) RETURN count(*)").unwrap();
        let kept_targets: i64 = rows
            .first()
            .and_then(|r| r.first())
            .and_then(|s| s.parse().ok())
            .unwrap_or(-1);
        assert_eq!(
            kept_targets,
            (OTHER_TARGETS + 2) as i64,
            "only the two wrong-kind rows and every untouched target row survive the GC"
        );
        for target_fqn in [&wrong_struct, &wrong_fn] {
            let (_, rows) = query_rows(
                &conn,
                &format!("MATCH (u:UnresolvedTarget {{fqn: '{target_fqn}'}}) RETURN u.fqn"),
            )
            .unwrap();
            assert_eq!(
                rows.len(),
                1,
                "`{target_fqn}` stays unresolved and keeps its row"
            );
        }

        // The flipped rels are exactly the resolved halves of the seed's edges.
        assert_eq!(
            total("Calls"),
            (RESOLVED * PER_TARGET) as i64,
            "each flipped UnresolvedCall must become exactly one Calls edge"
        );
        assert_eq!(
            total("Uses"),
            (RESOLVED * PER_TARGET) as i64,
            "each flipped UnresolvedUse must become exactly one Uses edge"
        );
        assert_eq!(
            total("UnresolvedCall"),
            (CALLS - RESOLVED * PER_TARGET) as i64,
            "only the newly-real Function targets' UnresolvedCall rows may flip"
        );
        assert_eq!(
            total("UnresolvedUse"),
            (USES - RESOLVED * PER_TARGET) as i64,
            "only the newly-real Struct targets' UnresolvedUse rows may flip"
        );
        drop(conn);
        drop(published);

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&direct_dir);
    }

    /// The warm-cache code-FQN universe (`warm_universe`) and the cached-fact
    /// replay that assembles the warm graph publish EXACTLY the same `Module`,
    /// `File`, `Struct` and `Function` code identities — nothing missing,
    /// nothing extra — so the single-ingest refactor cannot split the
    /// `implemented-by` universe from the warm graph.
    ///
    /// The fixture is an in-process Go-shaped graph (no frontend, no process):
    /// a pure-intermediate `go.demo` Module with no `File` child (expressible
    /// only by the module scaffolding), two file-bearing modules below it, a
    /// Struct with a nested method-bearing Function and a top-level Function.
    /// Each file's fact unit and the language scaffolding are written through
    /// the production `FactStore` paths; the cached-fact replay then assembles
    /// the warm graph from an empty spool. The universe an `implemented-by`
    /// validation reads must equal both the replay's code nodes and the four
    /// code tables its assembled database publishes — a universe (or replay)
    /// that dropped the intermediate module, a package module or a nested unit
    /// would diverge.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch FactStore dir + db.lbug); run via cargo test-e2e"]
    fn warm_universe_equals_the_cached_fact_replay_code_nodes() {
        use apg::cache::{
            CacheKey, FactStore, FileFragment, FileIndex, Manifest, ModuleScaffolding,
            ScanConfigKey,
        };
        use apg::ingest::{IngestOptions, Reuse, ingest, ingest_with_reuse};
        use apg::schema::Record;

        let dir = scratch("warm-universe");
        let store_root = dir.join("facts");
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let opts = IngestOptions {
            blacklist: &[],
            language: "go",
            config: None,
            base: None,
            ignore: None,
            stamps: None,
        };

        // The reference graph. `demo` is a pure-intermediate module above two
        // package modules; `demo/core` carries a Struct with a nested method,
        // `demo/util` a top-level Function. Each file anchors a located node.
        let mut records = vec![Record::LangSwitch {
            language: "go".to_string(),
        }];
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
        records.push(Record::File {
            path: "pkg/a.go".to_string(),
            parent: "demo/core".to_string(),
            start_line: 1,
            end_line: 20,
        });
        records.push(Record::File {
            path: "pkg/b.go".to_string(),
            parent: "demo/util".to_string(),
            start_line: 1,
            end_line: 20,
        });
        records.push(Record::Struct {
            id: "s1".to_string(),
            parent: "demo/core".to_string(),
            name: "Core".to_string(),
            path: "pkg/a.go".to_string(),
            start: 0,
            end: 1,
            start_line: 1,
            end_line: 1,
        });
        records.push(Record::Function {
            id: "f1".to_string(),
            parent: "demo/core.Core".to_string(),
            name: "Method".to_string(),
            params: vec![],
            file: "pkg/a.go".to_string(),
            path: "pkg/a.go".to_string(),
            start: 0,
            end: 1,
            start_line: 1,
            end_line: 1,
        });
        records.push(Record::Function {
            id: "f2".to_string(),
            parent: "demo/util".to_string(),
            name: "Run".to_string(),
            params: vec![],
            file: "pkg/b.go".to_string(),
            path: "pkg/b.go".to_string(),
            start: 0,
            end: 1,
            start_line: 1,
            end_line: 1,
        });
        let (full, _) = ingest(records, &opts, None);

        // Record each unit and the language scaffolding through the production
        // `FactStore` paths, exactly as a writer scan does.
        let files = [("pkg/a.go", "oid-a"), ("pkg/b.go", "oid-b")];
        let observed: BTreeMap<String, String> = files
            .iter()
            .map(|(path, oid)| ((*path).to_string(), (*oid).to_string()))
            .collect();
        let index = FileIndex::build(&full);
        let scaffolding = ModuleScaffolding::extract(&full, Path::new("/x"));
        let digest = ModuleScaffolding::inputs_digest("go", &observed);
        let mut store = FactStore::at(store_root.clone());
        for (path, oid) in files {
            let frag = FileFragment::from_index(&index, path, path, oid, "go");
            store.put(&frag, "/x", &cache_key).unwrap();
        }
        store
            .put_scaffolding("go", &scaffolding["go"], &cache_key, &digest)
            .unwrap();
        store.save_index().unwrap();
        drop(store);

        // The universe `warm_universe` hands the `implemented-by` validation,
        // derived from the shared store's re-based facts + scaffolding.
        let manifest = Manifest {
            root: "/x".to_string(),
            entries: observed.clone(),
        };
        let langs: BTreeSet<String> = ["go".to_string()].into_iter().collect();
        let universe = apg::warm::warm_universe(&store_root, &cache_key, &manifest, &langs);

        // The cached-fact warm replay: an empty spool, every unit from the store.
        let replay_store = FactStore::at(store_root.clone()).load();
        let replay = ingest_with_reuse(
            Vec::<Record>::new(),
            &opts,
            Some(&Reuse {
                store: &replay_store,
                cache_key: &cache_key,
                files: files
                    .iter()
                    .map(|(p, oid)| ((*p).to_string(), "go".to_string(), (*oid).to_string()))
                    .collect(),
                reader_root: "/x".to_string(),
                skipped_langs: langs.clone(),
            }),
            None,
        )
        .0;
        drop(replay_store);

        // The replay's published `Module`/`File`/`Struct`/`Function` code
        // nodes — exactly the four kinds (and the no-`planned` rule) the warm
        // universe carries.
        let replayed: BTreeSet<String> = replay
            .nodes
            .iter()
            .filter(|(_, n)| {
                n.status.is_none()
                    && matches!(
                        n.kind,
                        NodeKind::Module | NodeKind::File | NodeKind::Struct | NodeKind::Function
                    )
            })
            .map(|(fqn, _)| fqn.clone())
            .collect();

        // The four code tables the assembled database publishes.
        let published_db = dir.join("db").join("db.lbug");
        std::fs::create_dir_all(published_db.parent().unwrap()).unwrap();
        build_db(&published_db, &replay);
        let published = Database::new(&published_db, fixture_db_config().read_only(true)).unwrap();
        let conn = Connection::new(&published).unwrap();
        let mut db_code: BTreeSet<String> = BTreeSet::new();
        for table in ["Module", "File", "Struct", "Function"] {
            let (names, rows) =
                query_rows(&conn, &format!("MATCH (n:{table}) RETURN n.fqn AS fqn")).unwrap();
            let i = column_index(&names, "fqn").unwrap();
            db_code.extend(rows.iter().map(|row| cell(row, i)));
        }
        drop(conn);
        drop(published);

        // The fixture must genuinely carry every split-sensitive shape, or an
        // equality over empty sets would pass vacuously.
        for fqn in [
            "go.demo",
            "go.demo/core",
            "go.demo/util",
            "go.demo/core.Core",
            "go.demo/core.Core.Method",
            "go.demo/util.Run",
            "pkg/a.go",
            "pkg/b.go",
        ] {
            assert!(
                replayed.contains(fqn),
                "the cached-fact replay must publish `{fqn}`: {replayed:?}"
            );
            assert!(
                universe.contains(fqn),
                "the warm universe must carry `{fqn}`: {universe:?}"
            );
        }

        // The guard: the two seams are identical — one ingest refactor that
        // split them would fail here with a named missing/extra identity.
        assert_eq!(
            universe, replayed,
            "warm_universe must equal exactly the cached-fact replay's code identities"
        );
        assert_eq!(
            universe, db_code,
            "warm_universe must equal the assembled database's four code tables"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A committed incremental scan of a markdown edit promotes both observed
    /// `md` files (`README.md` + `docs/guide.md`) into the target set and spawns
    /// only the `md` stream frontend (the misc `.gitignore` stream is skipped
    /// and its facts reused). The re-emitted Markdown set no longer covers the
    /// whole base count (the base also holds the misc `.gitignore`), so the scan
    /// takes the splice path (`[load] splice:` / `full load skipped`) — never
    /// the whole-base full-load fallback — and publishes a database equal to a
    /// `--force` full rebuild of the same tree on every table, completing no
    /// slower than that rebuild. A previous database whose `File` rows outnumber
    /// the re-emitted scope keeps the small-scope decision and still splices.
    ///
    /// Scratch `/tmp` git repo + candidate binary + real `db.lbug`/fact store:
    /// real I/O, so this is `#[ignore]`d e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug/git); run via cargo test-e2e"]
    fn whole_base_scope_delta_takes_the_full_load_and_matches_a_rebuild() {
        use apg::testutil::Repo;

        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost or
        /// duplicated row fails. The `Scan` row's wall-clock `scanned_at` and
        /// the rel properties encoding are normalised so the two arms compare
        /// semantics rather than storage detail.
        fn every_table_snapshot(path: &Path) -> BTreeMap<String, usize> {
            let db = Database::new(path, fixture_db_config().read_only(true)).unwrap();
            let conn = Connection::new(&db).unwrap();
            let (names, tables) =
                query_rows(&conn, "CALL show_tables() RETURN name, type").unwrap();
            let name_i = column_index(&names, "name").unwrap();
            let type_i = column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = cell(&table_row, name_i);
                let kind = cell(&table_row, type_i);
                let (tnames, trows) =
                    query_rows(&conn, &format!("CALL table_info('{table}') RETURN *")).unwrap();
                let prop_i = column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows.iter().map(|r| cell(r, prop_i)).collect();
                props.sort();
                let (_, rows) = if kind == "REL" {
                    let mut columns: Vec<String> = vec!["a.fqn".into(), "b.fqn".into()];
                    columns.extend(props.iter().map(|p| format!("r.`{p}`")));
                    query_rows(
                        &conn,
                        &format!("MATCH (a)-[r:{table}]->(b) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                } else {
                    let columns: Vec<String> = props.iter().map(|p| format!("n.`{p}`")).collect();
                    query_rows(
                        &conn,
                        &format!("MATCH (n:{table}) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                };
                for mut cells in rows {
                    if table == "Scan"
                        && let Some(i) = props.iter().position(|p| p == "scanned_at")
                    {
                        cells[i] = "<scanned-at>".to_string();
                    }
                    if kind == "REL"
                        && let Some(i) = props.iter().position(|p| p == "properties")
                    {
                        cells[2 + i] =
                            properties_json(&properties_from_json(&cells[2 + i]).unwrap());
                    }
                    *out.entry(format!("{kind}:{table}:{}", cells.join("|")))
                        .or_default() += 1;
                }
            }
            drop(conn);
            drop(db);
            out
        }

        // ---- (1) A one-file committed whole-base delta ----------------------
        let repo = Repo::new("whole-base-scope-delta");
        let home = sibling_home(&repo, "whole-base-scope-delta");
        let home_s = home.to_str().unwrap();
        let db = repo.apg_root().join(".trans").join("db.lbug");
        repo.write("README.md", "# scratch\n\nfirst document.\n");
        repo.write("docs/guide.md", "# guide\n\nsecond document.\n");
        repo.commit_all("fixture: whole-base markdown tree");

        let scan = |extra: &[&str]| -> (std::time::Duration, String) {
            let mut args = vec!["scan", "."];
            args.extend_from_slice(extra);
            let started = std::time::Instant::now();
            let out = apg_ok(&repo.root, home_s, &args);
            let wall = started.elapsed();
            (wall, String::from_utf8_lossy(&out.stderr).into_owned())
        };

        // The cold full scan: the database every later delta starts from.
        let (_, cold_log) = scan(&[]);
        assert!(
            cold_log.contains("[load] writing parquet load files")
                && !cold_log.contains("full load skipped"),
            "the cold scan must full-load: {cold_log}"
        );

        repo.write("README.md", "# scratch\n\nfirst document, edited.\n");
        repo.commit_all("whole-base delta: edit one markdown file");
        let (committed_wall, committed_log) = scan(&[]);
        assert!(
            committed_log.contains("[scan] incremental: 2 target file(s),"),
            "the committed markdown edit must take the delta path with the whole md target set \
             (README.md + docs/guide.md): {committed_log}"
        );
        assert!(
            committed_log.contains("[scan] running md frontend")
                && !committed_log.contains("[scan] running misc frontend"),
            "the markdown edit must spawn only the md frontend; the misc stream is \
             skipped and reused: {committed_log}"
        );
        assert!(
            committed_log.contains("[load] splice:") && committed_log.contains("full load skipped"),
            "the re-emitted md scope no longer covers the whole base, so the delta must splice: \
             {committed_log}"
        );
        assert!(
            !committed_log.contains("[load] full-load fallback")
                && !committed_log.contains("[load] writing parquet load files"),
            "the spliced delta must never take a full load: {committed_log}"
        );
        let spliced_db = every_table_snapshot(&db);

        // The reference: a `--force` full rebuild of the same tree.
        let (force_wall, force_log) = scan(&["--force"]);
        assert!(
            force_log.contains("[load] writing parquet load files")
                && !force_log.contains("full load skipped"),
            "the reference must be a from-scratch full rebuild: {force_log}"
        );
        let force_db = every_table_snapshot(&db);

        // Every table equal: every code, authored and transient node table and
        // every rel table, row for row with multiplicity.
        let mut discrepancies: Vec<String> = Vec::new();
        for (row, count) in &spliced_db {
            match force_db.get(row) {
                Some(other) if other == count => {}
                Some(other) => {
                    discrepancies.push(format!("count {row}: spliced {count}, --force {other}"))
                }
                None => discrepancies.push(format!("only spliced: {row} x{count}")),
            }
        }
        for (row, count) in &force_db {
            if !spliced_db.contains_key(row) {
                discrepancies.push(format!("only --force: {row} x{count}"));
            }
        }
        assert!(
            discrepancies.is_empty(),
            "the spliced delta must equal a --force full rebuild on every table; \
             {} discrepanc(ies):\n{}",
            discrepancies.len(),
            discrepancies.join("\n")
        );

        // The splice completes no slower than the `--force` rebuild. A
        // test-side noise bracket (2x the --force wall plus 1 s), not an exact
        // timing contract; the figures are printed for the gate report.
        let cap = force_wall * 2 + std::time::Duration::from_secs(1);
        eprintln!(
            "whole-base delta: committed_wall={} ms force_wall={} ms cap={} ms",
            committed_wall.as_millis(),
            force_wall.as_millis(),
            cap.as_millis()
        );
        assert!(
            committed_wall <= cap,
            "the spliced delta must complete no slower than a --force full \
             rebuild: committed {} ms, --force {} ms (noise bracket cap {} ms)",
            committed_wall.as_millis(),
            force_wall.as_millis(),
            cap.as_millis()
        );

        // ---- (2) A small-scope delta still splices --------------------------
        // The same md-only tree whose delta re-emits its two files, over a
        // previous database carrying eight ghost `File` rows, so the re-emitted
        // scope is below the base file count.
        let small = Repo::new("whole-base-scope-small");
        let small_home = sibling_home(&small, "whole-base-scope-small");
        let small_home_s = small_home.to_str().unwrap();
        let small_db = small.apg_root().join(".trans").join("db.lbug");
        small.write("README.md", "# scratch\n\nfirst document.\n");
        small.write("docs/guide.md", "# guide\n\nsecond document.\n");
        small.commit_all("fixture: small-scope markdown tree");
        let cold = apg_ok(&small.root, small_home_s, &["scan", "."]);
        let cold_log = String::from_utf8_lossy(&cold.stderr);
        assert!(
            cold_log.contains("[load] writing parquet load files")
                && !cold_log.contains("full load skipped"),
            "the small-scope fixture's cold scan must full-load: {cold_log}"
        );
        let content_key = scan_row_of(&small_db).2;
        assert!(
            !content_key.is_empty(),
            "the cold scan must record a content key"
        );

        let mut seed = Graph::default();
        for i in 0..8 {
            let rel = format!("ghost/f{i}.md");
            seed.nodes
                .insert(rel.clone(), located(NodeKind::File, &rel, 1, 10));
        }
        seed.nodes.insert(
            SCAN_HEAD.into(),
            scan_node("oldsha", &content_key, "2026-01-01T00:00:00Z"),
        );
        build_db(&small_db, &seed);

        small.write("README.md", "# scratch\n\nfirst document, edited.\n");
        small.commit_all("small-scope delta: edit one markdown file");
        let inc = apg_ok(&small.root, small_home_s, &["scan", "."]);
        let inc_log = String::from_utf8_lossy(&inc.stderr);
        assert!(
            inc_log.contains("[scan] incremental: 2 target file(s),"),
            "the committed markdown edit must take the delta path with the whole md target \
             set: {inc_log}"
        );
        assert!(
            inc_log.contains("[load] splice:") && inc_log.contains("full load skipped"),
            "the small-scope delta must still splice: {inc_log}"
        );
        assert!(
            !inc_log.contains("[load] full-load fallback")
                && !inc_log.contains("[load] writing parquet load files"),
            "a small-scope delta must never take the full load: {inc_log}"
        );
        // The delta graph landed as DML on the seed: both re-emitted `File`
        // rows are present in the published database.
        let published = Database::new(&small_db, fixture_db_config().read_only(true)).unwrap();
        let conn = Connection::new(&published).unwrap();
        let (names, rows) = query_rows(&conn, "MATCH (n:File) RETURN n.fqn AS fqn").unwrap();
        let fqn_i = column_index(&names, "fqn").unwrap();
        let files: BTreeSet<String> = rows.iter().map(|r| cell(r, fqn_i)).collect();
        drop(conn);
        drop(published);
        for rel in ["README.md", "docs/guide.md"] {
            assert!(
                files.contains(rel),
                "the splice must apply the delta's `{rel}` row: {files:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&small.root);
        let _ = std::fs::remove_dir_all(&small_home);
    }
}
