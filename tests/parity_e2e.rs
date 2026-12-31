//! e2e proof of life for the code-graph parity oracle over `db.lbug` snapshots:
//! a structural-stream-only scratch repo scanned on two independent paths reads
//! back as the same code graph, and a deliberate content change is reported as
//! a first difference naming the changed identity — so a vacuous oracle cannot
//! pass.
//!
//! The fixture carries only `.md`/`.yaml`/`.sh` content (no per-language source,
//! no Cargo manifest or `package.json`), so the scan needs only the bundled
//! structural frontend and this file therefore runs in the hermetic
//! `scripts/gate.sh --e2e` selection (it is intentionally not listed in
//! `HERMETIC_E2E_EXCLUDES`).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use apg::layers;
use apg::schema::Record;
use apg::specs::{LAYOUT, TRANS};
use apg::testutil::{CodeGraphSnapshot, Repo, out_edge, read_code_graph_snapshot, valid_model};
use common::ApgCommand;

/// The shell function the `sh` structural stream graphs from `scripts/run.sh` —
/// a real scanned code FQN the durable spec's `implemented-by` claim targets.
/// `main_e2e` pins the same rendering (`sh.run.sh.hello` for a root `run.sh`),
/// so the whole scan-path parity below can assert one identity rather than
/// probing for it.
const SCANNED_FQN: &str = "sh.scripts/run.sh.greet";
/// A code FQN no source declares: the transient plan's planned placeholder. It
/// sits in the `sh` stream's namespace so it is a well-formed structural code
/// identity, but no file names it.
const PLANNED_FQN: &str = "sh.scripts/future.sh.pending";
/// The durable Component the spec's `implemented-by` claim hangs off — the one
/// Component `valid_model` supplies.
const COMPONENT_FQN: &str = "solution.component.order-handler";
/// The transient plan's project name (its `.trans/plans/<project>.jsonl`).
const PLAN_PROJECT: &str = "parity";

/// Writes the structural-stream-only fixture and commits it. No code-language
/// source and no build manifest, so no per-language frontend can claim it.
fn structural_repo(tag: &str) -> Repo {
    let repo = Repo::new(tag);
    repo.write(
        "docs/guide.md",
        "# Guide\n\nA structural fixture.\n\n## Details\n\nMore text.\n",
    );
    repo.write("config/app.yaml", "name: demo\nitems:\n  - one\n  - two\n");
    repo.write(
        "scripts/run.sh",
        "#!/bin/sh\n\ngreet() {\n  echo hello\n}\n\ngreet\n",
    );
    repo.commit_all("structural fixture");
    repo
}

/// The fixture's derived code graph.
fn db_path(repo: &Repo) -> PathBuf {
    repo.root.join(LAYOUT).join(TRANS).join("db.lbug")
}

/// Scans `repo` with the candidate binary. `force` selects the true-rebuild
/// path (`--force` discards the derived database and re-runs every frontend)
/// rather than the write-through reuse path — the second independent scan
/// path this test compares against.
fn scan(repo: &Repo, force: bool) {
    let _ = scan_capturing(repo, force);
}

/// [`scan`] returning the child's captured stderr — the run log's stderr mirror
/// — so a caller can assert which scan path the binary took (the fast-path
/// line, or the streams the write-through selection spawned).
fn scan_capturing(repo: &Repo, force: bool) -> String {
    let mut args = vec!["scan", "."];
    if force {
        args.push("--force");
    }
    let out = ApgCommand::new(&args).cwd(&repo.root).output();
    assert!(
        out.status.success(),
        "scan {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Seeds the durable spec: the complete `valid_model` spine plus the one
/// `component —implemented-by→ <real scanned code FQN>` claim the test follows
/// across every scan path. Written one node file at a time through the pure
/// single-file writer (the writer `apg edge add` uses), with every in/out half
/// already paired by `valid_model`; the `implemented-by` target is code, so it
/// needs no in-file counterpart (SPEC §4.1 code endpoints are exempt).
fn seed_durable_spec(repo: &Repo) {
    let mut model = valid_model();
    let component = model
        .iter_mut()
        .find(|n| n.layer == "solution" && n.node_type == "component")
        .expect("valid_model must carry a solution Component");
    assert_eq!(
        format!(
            "{}.{}.{}",
            component.layer, component.node_type, component.name
        ),
        COMPONENT_FQN,
        "the fixture's Component must be the FQN the test follows"
    );
    component.out.push(out_edge("implemented-by", SCANNED_FQN));
    let apg_root = repo.apg_root();
    for node in &model {
        layers::write_node(&apg_root, node)
            .unwrap_or_else(|e| panic!("write layer node `{}`: {e:#}", node.name));
    }
}

/// Seeds the plans-tier transient file (`.trans/plans/<project>.jsonl`) with a
/// `Record::PlannedNode` placeholder row at a FQN no source declares.
fn seed_plan(repo: &Repo) {
    let records = [Record::PlannedNode {
        fqn: PLANNED_FQN.to_string(),
        kind: "struct".to_string(),
        name: "pending".to_string(),
        parent: String::new(),
    }];
    let path = apg::specs::plan_jsonl_path(&repo.apg_root(), PLAN_PROJECT);
    apg::specs::write_jsonl(&path, &records)
        .unwrap_or_else(|e| panic!("write plan store {}: {e:#}", path.display()));
}

/// One planned placeholder row read back from `db.lbug`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PlannedRow {
    fqn: String,
    status: String,
    path: String,
    start_line: i64,
}

/// The authored/planned graph rows a path's `db.lbug` carries that phase 2's
/// code snapshot does *not* export: the durable spec's Components and
/// `implemented-by` claims, plus the transient plan's planned placeholders.
/// Sorted so two paths compare deterministically and duplicates/drops/renames
/// are visible row for row.
#[derive(Debug, PartialEq, Eq)]
struct AuthoredRows {
    components: Vec<String>,
    implemented_by: Vec<(String, String)>,
    planned: Vec<PlannedRow>,
}

/// Reads the [`AuthoredRows`] out of the existing `db.lbug` at `db_path`.
fn authored_rows(db_path: &Path) -> AuthoredRows {
    let db = lbug::Database::new(db_path, apg::testutil::fixture_db_config().read_only(true))
        .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
    let conn = lbug::Connection::new(&db).expect("open connection");

    let mut components: Vec<String> = conn
        .query("MATCH (n:Component) RETURN n.fqn")
        .expect("query Components")
        .map(|row| row.first().map(|v| v.to_string()).unwrap_or_default())
        .collect();
    components.sort();

    let mut implemented_by: Vec<(String, String)> = conn
        .query("MATCH (c:Component)-[:SpecImplementedBy]->(n) RETURN c.fqn, n.fqn")
        .expect("query implemented-by claims")
        .map(|row| {
            let from = row.first().map(|v| v.to_string()).unwrap_or_default();
            let to = row.get(1).map(|v| v.to_string()).unwrap_or_default();
            (from, to)
        })
        .collect();
    implemented_by.sort();

    let mut planned: Vec<PlannedRow> = conn
        .query(
            "MATCH (n:Struct) WHERE n.status = 'planned' \
             RETURN n.fqn, n.status, n.path, n.start_line",
        )
        .expect("query planned placeholders")
        .map(|row| {
            let cell = |i: usize| row.get(i).map(|v| v.to_string()).unwrap_or_default();
            PlannedRow {
                fqn: cell(0),
                status: cell(1),
                path: cell(2),
                start_line: cell(3).parse().unwrap_or(-1),
            }
        })
        .collect();
    planned.sort();

    AuthoredRows {
        components,
        implemented_by,
        planned,
    }
}

/// Reads the fixture's code graph through the library snapshot reader.
fn snapshot(repo: &Repo) -> CodeGraphSnapshot {
    read_code_graph_snapshot(&db_path(repo)).unwrap_or_else(|e| panic!("read snapshot: {e:#}"))
}

/// The `db.lbug` sibling scan log (`apg/.trans/apg-frontend.log`, created from
/// the scan's `.trans` cwd). It records the installed language list and one
/// `running <lang> frontend...` line per spawned frontend, in `languages`
/// order — the stable, languages-ordered record this test reads back.
fn log_path(repo: &Repo) -> PathBuf {
    repo.root.join(LAYOUT).join(TRANS).join("apg-frontend.log")
}

/// Runs a forced scan of `repo` with an optional `APG_FRONTEND_POOL` bound set
/// on the child (the safe per-child env override — never `set_var` in the test
/// process) and returns the run log. `--force` is a true rebuild, so each run
/// spawns the present-file language set exactly once, not the whole installed
/// frontend set.
fn scan_pooled(repo: &Repo, pool: Option<&str>) -> String {
    let args = ["scan", ".", "--force"];
    let mut cmd = ApgCommand::new(&args).cwd(&repo.root);
    if let Some(bound) = pool {
        cmd = cmd.env("APG_FRONTEND_POOL", bound);
    }
    let out = cmd.output();
    assert!(
        out.status.success(),
        "scan {args:?} (pool {pool:?}) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read_to_string(log_path(repo))
        .unwrap_or_else(|e| panic!("read scan log {}: {e}", log_path(repo).display()))
}

/// The installed language list from the scan log's `Languages:` line.
fn declared_languages(log: &str) -> Vec<String> {
    log.lines()
        .find_map(|line| line.strip_prefix("Languages: "))
        .expect("the scan log must record the installed language list")
        .split(", ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// The languages spawned, from the log's `running <lang> frontend...` lines.
fn running_frontends(log: &str) -> Vec<String> {
    log.lines()
        .filter_map(|line| {
            line.strip_prefix("[scan] running ")
                .and_then(|rest| rest.strip_suffix(" frontend..."))
                .map(str::to_string)
        })
        .collect()
}

/// Asserts a `--force` scan spawned exactly the claim-driven target streams over
/// the fixture's filtered present file set (`present_files`): the installed
/// scanners' `--list-globs` claims are enumerated once (the same enumeration the
/// scan driver runs) and resolved against the filtered paths with the scan's own
/// claim precedence (code > agent > explicit structural > residual), so a forced
/// scan targets every stream in play — a stream whose claim owns at least one
/// present file — never the whole installed set, and runs each targeted stream
/// exactly once. Returns that expected spawned list in claim (installed) order.
fn assert_every_installed_frontend_ran(log: &str, present_files: &[&str]) -> Vec<String> {
    use std::collections::BTreeMap;

    let declared = declared_languages(log);
    assert!(
        !declared.is_empty(),
        "the scan log must name the installed frontends"
    );
    // One `--list-globs` enumeration per test process: the installed scanners'
    // declared claims, in the order the scan driver enumerates them.
    static CLAIMS: std::sync::OnceLock<Vec<apg::frontends::DeclaredStream>> =
        std::sync::OnceLock::new();
    let claims = CLAIMS.get_or_init(apg::frontends::declared_streams);
    assert!(
        !claims.is_empty(),
        "the installed scanners must declare claims through --list-globs: declared={declared:?}"
    );
    // The filtered present file set: the scan's built-in prunes are applied
    // before any claim glob matches (the fixture carries no config ignore list).
    let entries: BTreeMap<String, String> = present_files
        .iter()
        .map(|rel| ((*rel).to_string(), String::new()))
        .collect();
    let snapshot = apg::snapshot::Snapshot::filter(&entries, None, &|_| false);
    // A first or forced scan has no usable stored record in play: every stream
    // whose claim owns a present file targets, in claim order — the same
    // selection the scan driver's `TargetView` makes for these claims and this
    // snapshot.
    let view = apg::targeting::TargetView {
        streams: claims.clone(),
        snapshot,
        records: BTreeMap::new(),
        apg_version: env!("CARGO_PKG_VERSION").to_string(),
        config_digests: BTreeMap::new(),
    };
    let expected = view.target_streams();
    assert!(
        !expected.is_empty(),
        "the fixture must have at least one present-file claim stream: present_files={present_files:?}, declared={declared:?}"
    );
    for lang in &expected {
        assert!(
            declared.iter().any(|installed| installed == lang),
            "a targeted claim stream `{lang}` must be an installed language: declared={declared:?}, expected={expected:?}"
        );
    }
    let ran = running_frontends(log);
    let expected_set: BTreeSet<_> = expected.iter().cloned().collect();
    let ran_set: BTreeSet<_> = ran.iter().cloned().collect();
    assert_eq!(
        ran_set, expected_set,
        "a forced scan must spawn exactly the present-file claim streams: present_files={present_files:?}, expected={expected:?}, ran={ran:?}"
    );
    assert_eq!(
        ran.len(),
        expected.len(),
        "a forced scan runs each spawned claim stream exactly once: expected={expected:?}, ran={ran:?}"
    );
    expected
}

/// Asserts the run log's spawned `running <lang> frontend...` lines are exactly
/// the expected spawned set derived from the fixture's present-file languages
/// (`present_files` via [`apg::frontends::present_languages`], never the whole
/// installed set), each spawned language exactly once, **in installed
/// `Languages:` order** — the languages-ordered replay
/// [`apg::frontends::run_frontend_batches`] guarantees at every batch join,
/// whatever order the workers finished in — and returns that order.
fn assert_running_frontends_follow_languages_order(
    log: &str,
    present_files: &[&str],
) -> Vec<String> {
    let expected = assert_every_installed_frontend_ran(log, present_files);
    let ran = running_frontends(log);
    assert_eq!(
        ran, expected,
        "the run log must replay every spawned frontend exactly once in the installed `Languages:` order, never completion order: expected={expected:?}, ran={ran:?}"
    );
    expected
}

/// True when the snapshot holds any language-rooted symbol (Module/Struct/
/// Function) whose FQN sits under `lang`. The snapshot deliberately omits
/// `Language` roots (`implementation.note.parity-snapshot-omits-language-and-agent-nodes`),
/// so a declared language with no such symbol is one that ran and claimed
/// nothing — the "including an empty one" case.
fn has_language_symbols(snapshot: &CodeGraphSnapshot, lang: &str) -> bool {
    let dotted = format!("{lang}.");
    snapshot
        .nodes
        .iter()
        .any(|node| node.fqn == lang || node.fqn.starts_with(&dotted))
}

/// e2e tier -- real I/O: scratch `/tmp` git repo scanned by the built binary,
/// `db.lbug` opened read-only. The only entry point is the named guard
/// `cargo test-e2e` (= `cargo test e2e:: -- --ignored --test-threads=4`).
///
/// The later shared-store arm of this oracle compares a warm/shared-store
/// assembly against the cold one; per
/// `implementation.note.incremental-parity-oracle-limits` its foreign record
/// must be written AFTER the main cold scan, or the digest-blind scaffolding
/// lookup the oracle is meant to model is no longer exercised. That arm is not
/// implemented here.
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn two_scan_paths_of_a_structural_fixture_are_parity_equal_and_a_content_edit_differs() {
        let repo = structural_repo("parity-structural");

        // Path one: a cold scan of the fresh checkout.
        scan(&repo, false);
        let cold = snapshot(&repo);

        // Path two: an independent true rebuild of the same tree.
        scan(&repo, true);
        let forced = snapshot(&repo);

        assert!(
            !cold.nodes.is_empty(),
            "the fixture must graph nodes; got {:?}",
            cold.nodes
        );
        assert!(
            cold.edges.iter().any(|edge| edge.kind == "Contains"),
            "the fixture must graph containment edges"
        );
        assert!(
            cold.nodes
                .iter()
                .any(|node| node.label == "Struct" && node.fqn.contains("scripts/run.sh")),
            "the `.sh` function must graph as a Struct; got {:?}",
            cold.nodes
        );

        // Proof of life: both scan paths assemble the same code graph.
        assert_eq!(
            cold.first_difference(&forced),
            None,
            "two scan paths of the same tree must be parity-equal"
        );
        assert!(cold.matches(&forced));

        eprintln!(
            "parity proof of life: cold {} nodes / {} edges, forced {} nodes / {} edges",
            cold.nodes.len(),
            cold.edges.len(),
            forced.nodes.len(),
            forced.edges.len()
        );

        // Deliberate-difference negative control: rename the shell function so
        // the graph must change, and the comparator must name the old identity.
        repo.write(
            "scripts/run.sh",
            "#!/bin/sh\n\nsalute() {\n  echo hello\n}\n\nsalute\n",
        );
        repo.commit_all("rename greet to salute");
        scan(&repo, true);
        let changed = snapshot(&repo);

        let diff = cold
            .first_difference(&changed)
            .expect("a renamed shell function must be reported as a difference");
        assert!(
            diff.contains("greet"),
            "the first difference must name the changed identity: {diff}"
        );
        assert!(
            diff.contains("only in the first graph"),
            "the renamed node must be reported as present only in the first graph: {diff}"
        );
        assert!(!cold.matches(&changed));
        eprintln!("negative control difference: {diff}");

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: one scratch structural-only tree scanned twice
    /// through the frontend pool, once at its default bound and once pinned to a
    /// pool-of-one (`APG_FRONTEND_POOL=1` on the child). Both runs are forced
    /// true rebuilds, so both spawn only the fixture's present-file language
    /// frontends (`md`, `sh`, `yaml` and `misc`) exactly once, in installed
    /// `Languages:` order, and produce a complete graph; the two code graphs
    /// must be parity-equal.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn pooled_and_pool_of_one_scans_are_parity_equal_and_every_installed_frontend_runs() {
        let repo = structural_repo("parity-pool");
        let default_bound = apg::frontends::frontend_pool_bound(None);
        let pool_one_bound = apg::frontends::frontend_pool_bound(Some("1"));
        assert_eq!(
            pool_one_bound, 1,
            "APG_FRONTEND_POOL=1 must yield a pool-of-one"
        );

        // Pooled run: the default bound (`APG_FRONTEND_POOL` absent on the child).
        let pooled_log = scan_pooled(&repo, None);
        let pooled = snapshot(&repo);
        // Pool-of-one run: the same tree, forced again, the bound pinned to one.
        let serial_log = scan_pooled(&repo, Some("1"));
        let serial = snapshot(&repo);

        // The two runs assemble the same code graph.
        assert!(
            !pooled.nodes.is_empty(),
            "the pooled scan must graph nodes; got {:?}",
            pooled.nodes
        );
        assert_eq!(
            pooled.first_difference(&serial),
            None,
            "a pooled scan and a pool-of-one scan of the same tree must be parity-equal"
        );
        assert!(pooled.matches(&serial));

        // Both forced scans spawn the fixture's present-file language set, each
        // language exactly once, in installed `Languages:` order.
        let present_files = [
            "docs/guide.md",
            "config/app.yaml",
            "scripts/run.sh",
            ".gitignore",
        ];
        let pooled_langs =
            assert_running_frontends_follow_languages_order(&pooled_log, &present_files);
        let serial_langs =
            assert_running_frontends_follow_languages_order(&serial_log, &present_files);
        assert_eq!(
            pooled_langs,
            vec![
                "md".to_string(),
                "sh".to_string(),
                "yaml".to_string(),
                "misc".to_string()
            ],
            "a forced scan must spawn the fixture's present-file language set"
        );
        assert_eq!(
            pooled_langs, serial_langs,
            "both forced full scans must spawn the same present-file language set"
        );

        // The fixture's shell content really graphed ...
        assert!(
            pooled
                .nodes
                .iter()
                .any(|node| node.label == "Struct" && node.fqn.contains("scripts/run.sh")),
            "the `.sh` function must graph as a Struct; got {:?}",
            pooled.nodes
        );

        eprintln!(
            "pool parity: default bound {default_bound}, pool-of-one bound {pool_one_bound}, {} nodes / {} edges, present-file languages: {:?}",
            pooled.nodes.len(),
            pooled.edges.len(),
            pooled_langs,
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: one scratch structural tree rebuilt with `--force`
    /// once through a pool-of-one (`APG_FRONTEND_POOL=1`) and then repeatedly
    /// through concurrent bounds of two and four. Under the per-language spawn
    /// rule a forced scan spawns only the fixture's present-file language
    /// frontends (`md`, `sh`, `yaml`, `json` and `misc` — five languages, so
    /// bounds of two and four still partition them into several batches). The
    /// fixture's `md`, `sh` and `yaml` streams all produce nodes, and the
    /// markdown stream is deliberately the heaviest, so a batch's workers have
    /// unequal run times and the order they finish in can differ from the order
    /// the pool replays.
    ///
    /// Two properties are asserted:
    /// 1. **Completion-order independence of the graph** — every concurrent run
    ///    assembles exactly the pool-of-one code graph (`matches`, no first
    ///    difference), so the assembly never depends on which worker finished
    ///    first.
    /// 2. **The deterministic languages order is observed** — every run's log
    ///    replays the spawned present-file language set in the installed
    ///    `Languages:` order in its `running … frontend...` lines, and that
    ///    sequence is identical across all runs: a run-stable artifact,
    ///    independent of scheduler timing.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn pooled_scan_assembles_the_same_graph_whichever_frontend_finishes_first() {
        let repo = structural_repo("parity-order");

        // Uneven per-stream workload: 400 markdown sections make the `md` worker
        // materially heavier than its `sh` sibling, so the first batch's workers
        // can plausibly finish out of `languages` order.
        let mut doc = String::from("# Big guide\n\n");
        for n in 0..400 {
            doc.push_str(&format!("## Section {n}\n\ntext\n\n"));
        }
        repo.write("docs/big.md", &doc);
        repo.write("data/items.json", "{\n  \"items\": [\"one\", \"two\"]\n}\n");
        repo.commit_all("uneven markdown workload");

        // The reference graph and log: a forced full rebuild at a pool-of-one.
        let serial_log = scan_pooled(&repo, Some("1"));
        let serial = snapshot(&repo);
        let present_files = [
            "docs/guide.md",
            "config/app.yaml",
            "scripts/run.sh",
            "docs/big.md",
            "data/items.json",
            ".gitignore",
        ];
        let declared = assert_running_frontends_follow_languages_order(&serial_log, &present_files);
        assert_eq!(
            declared,
            vec![
                "md".to_string(),
                "sh".to_string(),
                "yaml".to_string(),
                "json".to_string(),
                "misc".to_string(),
            ],
            "a forced scan must spawn the fixture's present-file language set in installed `Languages:` order"
        );

        assert!(
            !serial.nodes.is_empty(),
            "the fixture must graph nodes; got {:?}",
            serial.nodes
        );
        // Several structural streams really run and produce nodes on this tree.
        for lang in ["md", "sh", "yaml"] {
            assert!(
                declared.iter().any(|l| l == lang),
                "the bundled structural scanner must list the `{lang}` stream: {declared:?}"
            );
            assert!(
                has_language_symbols(&serial, lang),
                "the `{lang}` stream must graph symbols on this fixture; nodes={:?}",
                serial.nodes
            );
        }
        // Bounds of two and four partition the spawned present-file language set
        // (five languages) into more than one batch, so concurrent workers really
        // run (not a single serial batch).
        assert!(
            declared.len() > 4,
            "a bounded pool of two or four must span several batches; spawned={declared:?}"
        );

        // Repeated concurrent runs at two bounds, each a full `--force` rebuild.
        for rep in 0..2 {
            for bound in ["2", "4"] {
                let log = scan_pooled(&repo, Some(bound));
                let graph = snapshot(&repo);

                assert_eq!(
                    graph.first_difference(&serial),
                    None,
                    "run {rep} at pool bound {bound} must assemble the pool-of-one graph"
                );
                assert!(
                    graph.matches(&serial),
                    "run {rep} at pool bound {bound} must assemble the pool-of-one graph"
                );

                let ran = assert_running_frontends_follow_languages_order(&log, &present_files);
                assert_eq!(
                    ran, declared,
                    "run {rep} at pool bound {bound} must replay the same languages order as the pool-of-one run"
                );

                eprintln!(
                    "completion-order run {rep} at pool bound {bound}: {} nodes / {} edges, untouched parity with the pool-of-one graph",
                    graph.nodes.len(),
                    graph.edges.len()
                );
            }
        }

        eprintln!(
            "completion-order independence: {} spawned present-file languages, producing streams md/sh/yaml/json/misc, graph {} nodes / {} edges stable across pool-of-one and bounds 2 and 4",
            declared.len(),
            serial.nodes.len(),
            serial.edges.len()
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: one scratch tree (structural content plus a
    /// present `infra/main.tf`) scanned through an ISOLATED frontends dir
    /// carrying the real bundled `structfrontend` beside a `terraformfrontend`
    /// stub. The stub declares its claim in `--list-globs` (language
    /// `terraform`, glob `*.tf`, residual false, triggers [], version `1.2.3`)
    /// and is the only scanner that can fail.
    ///
    /// The write-through failure model:
    /// 1. a clean scan records the `terraform` stream's record and fact set
    ///    beside the structural streams;
    /// 2. a changed tree with the stub exiting non-zero writes nothing for
    ///    `terraform` (its last successful record and fact set stay whole) and
    ///    keeps its partial output out of the graph, reports and skips the
    ///    failed scanner, exits non-zero naming it, emits the stale-language
    ///    warning naming the recorded `(apg_version, scanner_version, git_sha,
    ///    scanned_at)` beside the current values and the differing-file count,
    ///    and rebuilds `db.lbug` from the store with the stored `terraform`
    ///    facts while the other changed stream lands its update;
    /// 3. the next scan of the same tree targets and retries the failed
    ///    language (its stored file map still differs from the snapshot),
    ///    replaces its record and fact set wholesale, and no longer warns.
    ///
    /// The stub replaces a real per-language frontend, so the scenario spawns
    /// no language toolchain and runs in the hermetic `scripts/gate.sh --e2e`
    /// selection.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn a_failing_frontend_is_skipped_and_reported_while_the_remaining_languages_still_graph() {
        #[cfg(unix)]
        {
            use apg::cache::{FactStore, LanguageRecord, Manifest};
            use std::collections::BTreeMap;
            use std::os::unix::fs::PermissionsExt;

            // The stub stands in for the terraform scanner: `--list-globs`
            // declares its full claim; a scan run emits a terraform fact set
            // (ok1 / ok2) or emits a partial set and fails (fail, exit 7).
            let stub_script = r#"#!/bin/sh
if [ "$1" = "--list-globs" ]; then
  printf '%s\n' '{"streams":[{"language":"terraform","globs":["*.tf"],"residual":false,"triggers":[],"version":"1.2.3","direct-child":false}]}'
  exit 0
fi
mode="${APG_STUB_MODE:-ok1}"
case "$mode" in
  fail)
    printf '%s\n' '{"type":"module","fqn":"infra"}'
    printf '%s\n' '{"type":"struct","id":"t9","parent":"infra","name":"partial","path":"infra/main.tf","start":0,"end":24,"start_line":1,"end_line":3}'
    exit 7
    ;;
  ok2)
    printf '%s\n' '{"type":"module","fqn":"infra"}'
    printf '%s\n' '{"type":"file","path":"infra/main.tf","parent":"infra","start_line":1,"end_line":3}'
    printf '%s\n' '{"type":"struct","id":"t2","parent":"infra","name":"output","path":"infra/main.tf","start":0,"end":24,"start_line":1,"end_line":3}'
    exit 0
    ;;
  *)
    printf '%s\n' '{"type":"module","fqn":"infra"}'
    printf '%s\n' '{"type":"file","path":"infra/main.tf","parent":"infra","start_line":1,"end_line":3}'
    printf '%s\n' '{"type":"struct","id":"t1","parent":"infra","name":"variable","path":"infra/main.tf","start":0,"end":24,"start_line":1,"end_line":3}'
    exit 0
    ;;
esac
"#;

            let repo = structural_repo("parity-fail");
            // A present `.tf` file makes `terraform` a present-file language,
            // claimed by the stub's explicit `*.tf` claim.
            repo.write(
                "infra/main.tf",
                "variable \"name\" {\n  default = \"demo\"\n}\n",
            );
            repo.commit_all("present terraform source");

            // The isolated frontends dir: the real bundled structural scanner
            // (serving `md`/`sh`/`yaml`/`misc` on this fixture) plus a
            // `terraformfrontend` stub standing in for a per-language frontend.
            let staged_struct = common::apg_bin()
                .parent()
                .expect("apg binary has a parent")
                .join("frontends")
                .join("structfrontend");
            assert!(
                staged_struct.is_file(),
                "structfrontend is not staged at {} — run `cargo build` first",
                staged_struct.display()
            );
            let fe = std::env::temp_dir()
                .join(format!("apg-parity-fail-frontends-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&fe);
            std::fs::create_dir_all(&fe).unwrap();
            std::os::unix::fs::symlink(&staged_struct, fe.join("structfrontend"))
                .expect("symlink the staged structfrontend into the isolated frontends dir");
            let stub = fe.join("terraformfrontend");
            std::fs::write(&stub, stub_script).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

            let scan = |mode: &str| {
                common::ApgCommand::new(&["scan", "."])
                    .cwd(&repo.root)
                    .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                    .env("APG_STUB_MODE", mode)
                    .output()
            };
            let read_log = || {
                std::fs::read_to_string(log_path(&repo))
                    .unwrap_or_else(|e| panic!("read scan log {}: {e}", log_path(&repo).display()))
            };
            type Stream = (LanguageRecord, Vec<Record>);
            let stored_streams = || -> BTreeMap<String, Stream> {
                let store =
                    FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
                store
                    .language_records()
                    .expect("read the stored streams")
                    .into_iter()
                    .map(|(language, record, facts)| (language, (record, facts)))
                    .collect()
            };

            // 1. Clean reference scan: the stub answers --list-globs with its
            // claim and emits a terraform fact set; the stream's record and
            // fact set are written through to the store.
            let clean_out = scan("ok1");
            let clean_err = String::from_utf8_lossy(&clean_out.stderr).into_owned();
            assert!(
                clean_out.status.success(),
                "the clean reference scan must succeed: {clean_err}"
            );
            let clean_log = read_log();
            let mut clean_running = running_frontends(&clean_log);
            clean_running.sort();
            assert_eq!(
                clean_running,
                vec![
                    "md".to_string(),
                    "misc".to_string(),
                    "sh".to_string(),
                    "terraform".to_string(),
                    "yaml".to_string()
                ],
                "the first scan spawns the fixture's present-file claim streams: {clean_log}"
            );
            let clean = snapshot(&repo);
            assert!(
                !clean.nodes.is_empty(),
                "the clean reference must graph the fixture; got {:?}",
                clean.nodes
            );
            assert!(
                clean
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn == "terraform.infra.variable"),
                "the clean scan graphs the stub's terraform fact: {:?}",
                clean.nodes
            );
            let clean_head = repo.head_sha();
            let last = stored_streams();
            assert_eq!(
                last.keys().cloned().collect::<BTreeSet<_>>(),
                BTreeSet::from([
                    "md".to_string(),
                    "misc".to_string(),
                    "sh".to_string(),
                    "terraform".to_string(),
                    "yaml".to_string(),
                ]),
                "the clean scan records one whole set per present stream"
            );
            let (last_record, last_facts) = last["terraform"].clone();
            assert_eq!(last_record.apg_version, env!("CARGO_PKG_VERSION"));
            assert_eq!(last_record.scanner_version, "1.2.3");
            assert_eq!(last_record.git_sha, clean_head);
            assert!(
                !last_record.scanned_at.is_empty(),
                "the stored record carries the scan timestamp"
            );
            assert!(
                last_facts
                    .iter()
                    .any(|r| matches!(r, Record::Struct { name, .. } if name == "variable")),
                "the clean scan records the terraform fact set: {last_facts:?}"
            );

            // Changed tree: the terraform source changes (the stub will fail)
            // and the shell script changes (the `sh` stream must still land).
            repo.write(
                "infra/main.tf",
                "variable \"name\" {\n  default = \"changed\"\n}\n",
            );
            repo.write(
                "scripts/run.sh",
                "#!/bin/sh\n\nsalute() {\n  echo hello\n}\n\nsalute\n",
            );
            let changed_head = repo.commit_all("changed terraform and shell");
            assert_ne!(changed_head, clean_head);

            // 2. Failing run: the stub is installed and executable but exits
            // non-zero after partial output, so the pool reports and skips the
            // language; `sh` still updates and `db.lbug` rebuilds from the store.
            let out = scan("fail");
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            let log = read_log();
            let mut failing_running = running_frontends(&log);
            failing_running.sort();
            assert_eq!(
                failing_running,
                vec!["sh".to_string(), "terraform".to_string()],
                "the changed-tree scan targets the changed streams only: {log}"
            );
            assert!(
                !out.status.success(),
                "a failed scanner must exit non-zero (stale facts kept)"
            );
            assert!(
                stderr.contains("frontend(s) failed to scan (stale facts kept): terraform"),
                "the scan names the failed scanner: {stderr}"
            );
            assert!(
                stderr.contains("terraform frontend failed; skipping this language"),
                "the failing frontend is reported and skipped: {stderr}"
            );
            let expected_warning = format!(
                "[scan] WARNING: language `terraform` is stale — last successful scan: apg {}, scanner {}, sha {} ({}), 1 file(s) differ (0 added, 1 modified, 0 removed); current: apg {}, scanner 1.2.3, sha {}",
                last_record.apg_version,
                last_record.scanner_version,
                last_record.git_sha,
                last_record.scanned_at,
                env!("CARGO_PKG_VERSION"),
                changed_head,
            );
            assert!(
                stderr.contains(&expected_warning),
                "the stale-language warning names the recorded values beside the current values and the differing-file count: {stderr}"
            );
            assert!(
                log.contains(&expected_warning),
                "the stale-language warning is in the run log too: {log}"
            );

            // The store keeps the last successful record and fact set untouched
            // for the failed language, while the other changed stream landed.
            let after_fail = stored_streams();
            assert_eq!(
                after_fail["terraform"], last["terraform"],
                "a failed scanner writes nothing — the last successful record and fact set stay whole"
            );
            assert_ne!(
                after_fail["sh"], last["sh"],
                "the other changed stream's update landed in the store"
            );

            // db.lbug rebuilds from the store: the failed language's stored
            // facts are included, its partial output is excluded, and the other
            // languages' updates landed.
            let degraded = snapshot(&repo);
            assert!(
                degraded
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn == "terraform.infra.variable"),
                "db.lbug rebuilds from the store with the failed language's stored facts: {:?}",
                degraded.nodes
            );
            assert!(
                !degraded
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn == "terraform.infra.partial"),
                "the failed scanner's partial output never reaches db.lbug: {:?}",
                degraded.nodes
            );
            assert!(
                degraded
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn == "sh.scripts/run.sh.salute"),
                "the other changed language's update landed in db.lbug: {:?}",
                degraded.nodes
            );

            // 3. The next scan targets and retries the failed language: its
            // stored file map still differs from the snapshot, so it is spawned
            // alone, replaces its record and fact set wholesale, and the graph
            // rebuilds with the new facts.
            let retry_out = scan("ok2");
            let retry_err = String::from_utf8_lossy(&retry_out.stderr).into_owned();
            assert!(
                retry_out.status.success(),
                "the retry scan (clean stub) must succeed: {retry_err}"
            );
            let retry_log = read_log();
            assert_eq!(
                running_frontends(&retry_log),
                vec!["terraform".to_string()],
                "the next scan targets and retries only the failed language: {retry_log}"
            );
            assert!(
                !retry_err.contains("is stale"),
                "the retried stream is no longer stale: {retry_err}"
            );
            let manifest = Manifest::build(&repo.root);
            let main_oid = manifest
                .entries
                .get("infra/main.tf")
                .expect("infra/main.tf is a tracked file")
                .clone();
            let retried = stored_streams();
            let (retry_record, retry_facts) = &retried["terraform"];
            assert_eq!(
                retry_record.file_map,
                BTreeMap::from([("infra/main.tf".to_string(), main_oid)]),
                "the retry replaces the terraform record's file map"
            );
            assert_eq!(
                retry_record.git_sha, changed_head,
                "the retry records the current scan sha"
            );
            assert!(
                retry_facts
                    .iter()
                    .any(|r| matches!(r, Record::Struct { name, .. } if name == "output"))
                    && !retry_facts
                        .iter()
                        .any(|r| matches!(r, Record::Struct { name, .. } if name == "variable")),
                "the retry replaces the whole fact set: {retry_facts:?}"
            );
            let retried_graph = snapshot(&repo);
            assert!(
                retried_graph
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn == "terraform.infra.output"),
                "the retried facts assemble into db.lbug: {:?}",
                retried_graph.nodes
            );

            eprintln!(
                "write-through failure: terraform failed and stayed stale in the store ({} nodes / {} edges still rebuilt from the store); the next scan retried it alone and replaced its facts",
                degraded.nodes.len(),
                degraded.edges.len()
            );

            let _ = std::fs::remove_dir_all(&fe);
            let _ = std::fs::remove_dir_all(&repo.root);
        }
    }

    /// e2e tier -- real I/O: one scratch structural-only repo carries a durable
    /// spec that claims its real scanned shell function
    /// (`solution.component.order-handler —implemented-by→ sh.scripts/run.sh.greet`)
    /// and a transient plan that declares a placeholder at a code FQN no source
    /// declares (`sh.scripts/future.sh.pending`). The same tree is then reached
    /// through the write-through scan paths, each spawning only the target
    /// streams its claim-driven selection names:
    ///
    /// (a) a **cold/full** scan of the fixture — no previous database and no
    ///     stored stream record, so the scan targets the present-file claim
    ///     streams `md/sh/yaml/misc`: the `.gitignore` written and committed by
    ///     `Repo::new` is `misc`-claimed, beside `docs/guide.md` (`md`),
    ///     `scripts/run.sh` (`sh`) and `config/app.yaml` (`yaml`),
    /// (b) a targeted **changed-tree** scan — the shell file is rewritten (a
    ///     comment line) with every graph identity preserved; the committed
    ///     shell-only edit changes only the `sh` stream's stored file map, so
    ///     only the `sh` frontend spawns and replaces its record and fact set
    ///     wholesale while the skipped streams' facts are served from the
    ///     store,
    /// (c) an **unchanged-tree** re-scan of the final tree — no stored stream
    ///     record diverges, so zero frontends are spawned, yet the one scan
    ///     path still re-assembles the whole graph from every stored fact set
    ///     and rebuilds `db.lbug` (the full store assembly, no `fast-path`
    ///     line),
    /// (d) the reference: a `--force` full rebuild of the same final tree,
    ///     which spawns the present-file claim streams `md/sh/yaml/misc`.
    ///
    /// Every path must assemble the identical code graph under phase 2's oracle
    /// (`matches`, no first difference), and the durable Component / its
    /// `implemented-by` claim / the planned placeholder must be identical on
    /// every path: no path may duplicate, drop or rename an authored/planned
    /// row, the claim must resolve to the real scanned FQN, and the placeholder
    /// must stay `status: planned` with no code location (never a real code
    /// row) — proving the scanned universe and the spec/plan layer are
    /// graph-neutral on the cold, targeted and unchanged-tree paths alike.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn full_incremental_and_warm_scans_are_graph_neutral_for_the_spec_and_plan_layer() {
        let repo = structural_repo("parity-spec-plan");

        // The fixture: a durable spec claiming the real scanned shell function
        // plus a spine, and a transient plan declaring a not-yet-existing FQN.
        seed_durable_spec(&repo);
        seed_plan(&repo);
        repo.commit_all("durable spec + transient plan");
        assert!(
            repo.is_clean(),
            "the fixture tree must be clean before its first scan"
        );

        let present_files = [
            "docs/guide.md",
            "config/app.yaml",
            "scripts/run.sh",
            ".gitignore",
        ];

        // (a) Cold/full scan: no previous database or stored stream record, so
        //     the scan targets the fixture's present-file claim streams.
        let cold_stderr = scan_capturing(&repo, false);
        let cold = snapshot(&repo);
        let cold_authored = authored_rows(&db_path(&repo));
        let cold_spawned =
            assert_running_frontends_follow_languages_order(&cold_stderr, &present_files);
        assert_eq!(
            cold_spawned,
            vec![
                "md".to_string(),
                "sh".to_string(),
                "yaml".to_string(),
                "misc".to_string()
            ],
            "the cold full scan must spawn the fixture's present-file claim streams"
        );

        // The fixture really graphs the shell function the spec claims, and the
        // planned placeholder is present in the graph.
        assert!(
            cold.nodes
                .iter()
                .any(|node| node.label == "Struct" && node.fqn == SCANNED_FQN),
            "the `.sh` function `{SCANNED_FQN}` must graph as a Struct; got {:?}",
            cold.nodes
        );
        assert!(
            cold.nodes
                .iter()
                .any(|node| node.label == "Struct" && node.fqn == PLANNED_FQN),
            "the planned placeholder `{PLANNED_FQN}` must graph as a Struct; got {:?}",
            cold.nodes
        );

        // (b) Targeted changed-tree scan: rewrite the shell file's bytes while
        //     keeping every graph identity (the `greet` function, its file and
        //     containment all survive). A comment line changes the blob/oid but
        //     no FQN or edge, so only the `sh` stream targets.
        repo.write(
            "scripts/run.sh",
            "#!/bin/sh\n\n# greeting entry point\ngreet() {\n  echo hello\n}\n\ngreet\n",
        );
        repo.commit_all("comment-only structural edit");
        let targeted_stderr = scan_capturing(&repo, false);
        let targeted = snapshot(&repo);
        let targeted_authored = authored_rows(&db_path(&repo));
        assert_eq!(
            running_frontends(&targeted_stderr),
            vec!["sh".to_string()],
            "the changed-tree scan must spawn only the matching stream: {targeted_stderr}"
        );

        // (c) Unchanged-tree re-scan: no stored stream record diverges, so zero
        //     frontends spawn — yet the one scan path still re-assembles the
        //     whole graph from every stored fact set and rebuilds db.lbug (no
        //     fast-path reuse).
        let unchanged_stderr = scan_capturing(&repo, false);
        let unchanged = snapshot(&repo);
        let unchanged_authored = authored_rows(&db_path(&repo));
        assert!(
            !unchanged_stderr.contains("fast-path"),
            "the unchanged-tree scan must not report a fast path: {unchanged_stderr}"
        );
        assert!(
            running_frontends(&unchanged_stderr).is_empty(),
            "the unchanged-tree scan must spawn no frontend: {unchanged_stderr}"
        );
        assert!(
            unchanged_stderr.contains("graph (full load):")
                && unchanged_stderr.contains("[load] writing parquet load files")
                && unchanged_stderr
                    .contains("[load] db.lbug rebuilt on the session's held connection"),
            "the unchanged-tree scan must run the full store assembly and bulk load: {unchanged_stderr}"
        );

        // (d) Reference: a forced full rebuild of the same final tree.
        let forced_stderr = scan_capturing(&repo, true);
        let forced = snapshot(&repo);
        let forced_authored = authored_rows(&db_path(&repo));
        let forced_spawned =
            assert_running_frontends_follow_languages_order(&forced_stderr, &present_files);
        assert_eq!(
            forced_spawned,
            vec![
                "md".to_string(),
                "sh".to_string(),
                "yaml".to_string(),
                "misc".to_string()
            ],
            "the forced rebuild must spawn the fixture's present-file claim streams"
        );

        // One code graph on every path.
        for (name, graph) in [
            ("cold", &cold),
            ("targeted", &targeted),
            ("unchanged", &unchanged),
        ] {
            assert_eq!(
                graph.first_difference(&forced),
                None,
                "the {name} path must assemble the forced rebuild's code graph"
            );
            assert!(
                graph.matches(&forced),
                "the {name} path must assemble the forced rebuild's code graph"
            );
        }

        // The spec/plan layer is graph-neutral on every path: the same
        // Component, the same `implemented-by` claim at the real scanned FQN,
        // and the same single planned placeholder (no duplicate, drop or rename).
        let expected_planned = vec![PlannedRow {
            fqn: PLANNED_FQN.to_string(),
            status: "planned".to_string(),
            path: String::new(),
            start_line: 0,
        }];
        for (name, audit) in [
            ("cold", &cold_authored),
            ("targeted", &targeted_authored),
            ("unchanged", &unchanged_authored),
            ("forced", &forced_authored),
        ] {
            assert_eq!(
                audit.components,
                vec![COMPONENT_FQN.to_string()],
                "the {name} path must carry exactly the one authored Component"
            );
            assert_eq!(
                audit.implemented_by,
                vec![(COMPONENT_FQN.to_string(), SCANNED_FQN.to_string())],
                "the {name} path's `implemented-by` must resolve to the real scanned FQN"
            );
            assert_eq!(
                audit.planned, expected_planned,
                "the {name} path must carry exactly the one planned placeholder, still \
                 `status: planned` with no code location (never a real code row)"
            );
        }
        assert_eq!(
            cold_authored, forced_authored,
            "the cold path must be authored/planned-row-neutral against the reference"
        );
        assert_eq!(
            targeted_authored, forced_authored,
            "the targeted path must be authored/planned-row-neutral against the reference"
        );
        assert_eq!(
            unchanged_authored, forced_authored,
            "the unchanged-tree path must be authored/planned-row-neutral against the reference"
        );

        eprintln!(
            "spec/plan neutrality: cold {} nodes / {} edges, targeted {} / {}, unchanged {} / {}, \
             forced {} / {} — identical graphs; implemented-by {SCANNED_FQN} and planned {PLANNED_FQN} \
             carry on every path",
            cold.nodes.len(),
            cold.edges.len(),
            targeted.nodes.len(),
            targeted.edges.len(),
            unchanged.nodes.len(),
            unchanged.edges.len(),
            forced.nodes.len(),
            forced.edges.len(),
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: a multi-language structural + agent fixture
    /// (`md`, `sh`, `yaml`, `json`, `misc` and `.opencode/agents/*.md`). After a
    /// one-file shell edit (committed) the changed-tree scan spawns only the
    /// `sh` stream while the skipped streams' stored records and fact sets
    /// survive untouched and their rows remain in `db.lbug`; the changed-tree
    /// database then equals a `--force` rebuild of the same tree on every table,
    /// row for row with multiplicity, with only `Scan.scanned_at` (and the rel
    /// properties encoding) normalised.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_changed_tree_scan_equals_force_rebuild() {
        use apg::cache::{FactStore, LanguageRecord};
        use apg::schema::Record;

        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost or
        /// duplicated row fails. The `Scan` row's wall-clock `scanned_at` and
        /// the rel properties encoding are normalised so the two arms compare
        /// semantics rather than storage detail.
        fn every_table_snapshot(path: &Path) -> BTreeMap<String, usize> {
            let db = lbug::Database::new(path, apg::testutil::fixture_db_config().read_only(true))
                .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
            let conn = lbug::Connection::new(&db).expect("open connection");
            let text = |row: &[String], i: usize| row.get(i).cloned().unwrap_or_default();
            let (names, tables) =
                apg::artifacts::probe::query_rows(&conn, "CALL show_tables() RETURN name, type")
                    .expect("enumerate tables");
            let name_i = apg::artifacts::probe::column_index(&names, "name").unwrap();
            let type_i = apg::artifacts::probe::column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = text(&table_row, name_i);
                let kind = text(&table_row, type_i);
                let (tnames, trows) = apg::artifacts::probe::query_rows(
                    &conn,
                    &format!("CALL table_info('{table}') RETURN *"),
                )
                .unwrap();
                let prop_i = apg::artifacts::probe::column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows.iter().map(|r| text(r, prop_i)).collect();
                props.sort();
                let (_, rows) = if kind == "REL" {
                    let mut columns: Vec<String> = vec!["a.fqn".into(), "b.fqn".into()];
                    columns.extend(props.iter().map(|p| format!("r.`{p}`")));
                    apg::artifacts::probe::query_rows(
                        &conn,
                        &format!("MATCH (a)-[r:{table}]->(b) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                } else {
                    let columns: Vec<String> = props.iter().map(|p| format!("n.`{p}`")).collect();
                    apg::artifacts::probe::query_rows(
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
                        cells[2 + i] = apg::layers::properties_json(
                            &apg::layers::properties_from_json(&cells[2 + i]).unwrap(),
                        );
                    }
                    *out.entry(format!("{kind}:{table}:{}", cells.join("|")))
                        .or_default() += 1;
                }
            }
            out
        }

        let repo = structural_repo("parity-write-through");
        repo.write("data/items.json", "{\n  \"items\": [\"one\", \"two\"]\n}\n");
        repo.write(
            ".opencode/agents/implementer.md",
            "# Implementer\n\nCore implementation.\n",
        );
        repo.commit_all("json data and agent definition");

        let stored_streams = || -> BTreeMap<String, (LanguageRecord, Vec<Record>)> {
            let store =
                FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored per-stream records and fact sets")
                .into_iter()
                .map(|(language, record, facts)| (language, (record, facts)))
                .collect()
        };
        let db_fqns = |query: &str| -> BTreeSet<String> {
            let db = lbug::Database::new(
                db_path(&repo),
                apg::testutil::fixture_db_config().read_only(true),
            )
            .unwrap_or_else(|e| panic!("open {}: {e}", db_path(&repo).display()));
            let conn = lbug::Connection::new(&db).expect("open connection");
            let (_, rows) = apg::artifacts::probe::query_rows(&conn, query).unwrap();
            rows.into_iter()
                .filter_map(|row| row.into_iter().next())
                .collect()
        };
        let expected_present: Vec<String> = ["agent", "json", "md", "misc", "sh", "yaml"]
            .into_iter()
            .map(str::to_string)
            .collect();

        // Cold scan: one spawn per present-file claim stream.
        let cold_stderr = scan_capturing(&repo, false);
        let mut cold_spawns = running_frontends(&cold_stderr);
        cold_spawns.sort();
        assert_eq!(
            cold_spawns, expected_present,
            "the cold scan must spawn the fixture's present-file claim streams: {cold_stderr}"
        );
        let cold_languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        for lang in ["agent", "json", "md", "misc", "sh", "yaml"] {
            assert!(
                cold_languages.contains(lang),
                "the cold scan must publish the {lang} Language: {cold_languages:?}"
            );
        }
        let cold_agents = db_fqns("MATCH (n:Agent) RETURN n.fqn");
        assert!(
            cold_agents.contains("agent.implementer"),
            "the cold agent stream must graph its definition: {cold_agents:?}"
        );
        assert!(
            db_fqns("MATCH (n:Struct) RETURN n.fqn").contains(SCANNED_FQN),
            "the cold scan must graph {SCANNED_FQN}"
        );
        let cold = snapshot(&repo);
        for lang in ["md", "yaml"] {
            assert!(
                has_language_symbols(&cold, lang),
                "the cold {lang} stream must graph symbols; nodes={:?}",
                cold.nodes
            );
        }
        let cold_streams = stored_streams();
        assert_eq!(
            cold_streams.keys().cloned().collect::<BTreeSet<_>>(),
            expected_present.iter().cloned().collect::<BTreeSet<_>>(),
            "the cold scan records one record and fact set per present stream"
        );
        for lang in &expected_present {
            assert!(
                !cold_streams[lang].1.is_empty(),
                "the cold {lang} stream records a non-empty fact set"
            );
        }

        // A committed one-file edit changes only the shell stream's file map.
        repo.write(
            "scripts/run.sh",
            "#!/bin/sh\n\ngreet() {\n  echo hello\n}\n\nsalute() {\n  echo bye\n}\n\ngreet\nsalute\n",
        );
        repo.commit_all("one-file shell edit");

        // Changed-tree scan: only the sh stream spawns; the rest are skipped.
        let changed_stderr = scan_capturing(&repo, false);
        assert_eq!(
            running_frontends(&changed_stderr),
            vec!["sh".to_string()],
            "the one-file shell edit must spawn only the sh frontend: {changed_stderr}"
        );
        for skipped in ["agent", "json", "md", "misc", "yaml"] {
            assert!(
                !changed_stderr.contains(&format!("[scan] running {skipped} frontend...")),
                "the skipped {skipped} stream must not spawn: {changed_stderr}"
            );
        }
        assert!(
            db_fqns("MATCH (n:Struct) RETURN n.fqn").contains("sh.scripts/run.sh.salute"),
            "the edited shell stream must graph its new function"
        );
        // Skipped stream records and fact sets survive untouched in the store,
        // and their Language/Agent rows are still assembled into the graph.
        let changed_streams = stored_streams();
        for skipped in ["agent", "json", "md", "misc", "yaml"] {
            assert_eq!(
                changed_streams[skipped], cold_streams[skipped],
                "the skipped {skipped} stream's record and fact set must survive in the store"
            );
        }
        assert_ne!(
            changed_streams["sh"].0.file_map, cold_streams["sh"].0.file_map,
            "the edited sh stream's record must carry the new scripts/run.sh content OID"
        );
        let changed_languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        for lang in ["agent", "json", "md", "misc", "sh", "yaml"] {
            assert!(
                changed_languages.contains(lang),
                "the skipped {lang} Language must survive from the stored fact set: \
                 {changed_languages:?}"
            );
        }
        let changed_agents = db_fqns("MATCH (n:Agent) RETURN n.fqn");
        assert!(
            changed_agents.contains("agent.implementer"),
            "the skipped agent stream's definition must survive from the stored fact set: \
             {changed_agents:?}"
        );
        let changed = snapshot(&repo);
        for lang in ["md", "yaml"] {
            assert!(
                has_language_symbols(&changed, lang),
                "the skipped {lang} stream's stored facts must survive in the graph: {:?}",
                changed.nodes
            );
        }

        // Every table row of the changed-tree database equals a `--force`
        // rebuild of the same tree, multiplicity included.
        let targeted = every_table_snapshot(&db_path(&repo));
        assert!(
            !targeted.is_empty(),
            "the changed-tree database must carry rows"
        );
        let forced_stderr = scan_capturing(&repo, true);
        let mut forced_spawns = running_frontends(&forced_stderr);
        forced_spawns.sort();
        assert_eq!(
            forced_spawns, expected_present,
            "the forced rebuild must spawn the fixture's present-file claim streams: \
             {forced_stderr}"
        );
        let forced = every_table_snapshot(&db_path(&repo));
        let mut discrepancies: Vec<String> = Vec::new();
        for (row, count) in &targeted {
            match forced.get(row) {
                Some(other) if other == count => {}
                Some(other) => discrepancies.push(format!(
                    "count {row}: changed-tree {count}, --force {other}"
                )),
                None => discrepancies.push(format!("only changed-tree: {row} x{count}")),
            }
        }
        for (row, count) in &forced {
            if !targeted.contains_key(row) {
                discrepancies.push(format!("only --force: {row} x{count}"));
            }
        }
        assert!(
            discrepancies.is_empty(),
            "the changed-tree scan's database must equal a --force rebuild on every table; \
             {} discrepanc(ies):\n{}",
            discrepancies.len(),
            discrepancies.join("\n")
        );

        eprintln!(
            "write-through changed-tree parity: cold {} / changed {} / forced {} rows across \
             every table; skipped streams agent/json/md/misc/yaml came from stored fact sets",
            cold.nodes.len() + cold.edges.len(),
            targeted.values().sum::<usize>(),
            forced.values().sum::<usize>(),
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: a multi-language structural + agent fixture
    /// (`agent`, `json`, `md`, `misc`, `sh`, `yaml`). Each committed one-file edit
    /// spawns exactly the stream whose claim owns the edited file — never the
    /// whole installed set — while every other in-play stream is skipped and its
    /// record and fact set survive untouched in the store; the graph rows are
    /// re-assembled whole, with the edited stream's new rows beside the skipped
    /// streams' stored rows and no duplicate rows.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_one_file_edit_spawns_only_matching_streams() {
        use apg::cache::{FactStore, LanguageRecord};
        use apg::schema::Record;

        let repo = structural_repo("parity-write-through-spawn");
        repo.write("data/items.json", "{\n  \"items\": [\"one\", \"two\"]\n}\n");
        repo.write(
            ".opencode/agents/implementer.md",
            "# Implementer\n\nCore implementation.\n",
        );
        repo.commit_all("json data and agent definition");

        let stored_streams = || -> BTreeMap<String, (LanguageRecord, Vec<Record>)> {
            let store =
                FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored per-stream records and fact sets")
                .into_iter()
                .map(|(language, record, facts)| (language, (record, facts)))
                .collect()
        };
        let db_rows = |query: &str| -> Vec<Vec<String>> {
            let db = lbug::Database::new(
                db_path(&repo),
                apg::testutil::fixture_db_config().read_only(true),
            )
            .unwrap_or_else(|e| panic!("open {}: {e}", db_path(&repo).display()));
            let conn = lbug::Connection::new(&db).expect("open connection");
            let (_, rows) = apg::artifacts::probe::query_rows(&conn, query).unwrap();
            rows
        };
        let db_fqns = |query: &str| -> BTreeSet<String> {
            db_rows(query)
                .into_iter()
                .filter_map(|row| row.into_iter().next())
                .collect()
        };
        let assert_only_spawned = |stderr: &str, matched: &str| {
            assert_eq!(
                running_frontends(stderr),
                vec![matched.to_string()],
                "the one-file edit must spawn only the {matched} frontend: {stderr}"
            );
            let installed = declared_languages(stderr);
            assert!(
                installed.len() > 1,
                "the fixture must have more than one installed stream so `only {matched}` is \
                 not vacuous: installed={installed:?}, log={stderr}"
            );
            for lang in &installed {
                if lang != matched {
                    assert!(
                        !stderr.contains(&format!("[scan] running {lang} frontend...")),
                        "the skipped {lang} stream must not spawn: {stderr}"
                    );
                }
            }
        };
        let expected_present: Vec<String> = ["agent", "json", "md", "misc", "sh", "yaml"]
            .into_iter()
            .map(str::to_string)
            .collect();

        // Cold scan: every present stream spawns once and records its facts.
        let cold_stderr = scan_capturing(&repo, false);
        let mut cold_spawns = running_frontends(&cold_stderr);
        cold_spawns.sort();
        assert_eq!(
            cold_spawns, expected_present,
            "the cold scan must spawn the fixture's present-file claim streams: {cold_stderr}"
        );
        let cold_streams = stored_streams();
        assert_eq!(
            cold_streams.keys().cloned().collect::<BTreeSet<_>>(),
            expected_present.iter().cloned().collect::<BTreeSet<_>>(),
            "the cold scan records one record and fact set per present stream"
        );

        // One-file markdown edit: only `md` spawns; every other installed stream
        // is skipped.
        repo.write(
            "docs/guide.md",
            "# Guide\n\nA structural fixture.\n\n## Details\n\nMore text.\n\n## Appendix\n\nExtra.\n",
        );
        repo.commit_all("one-file markdown edit");
        let md_stderr = scan_capturing(&repo, false);
        assert_only_spawned(&md_stderr, "md");
        let md_streams = stored_streams();
        for skipped in ["agent", "json", "misc", "sh", "yaml"] {
            assert_eq!(
                md_streams[skipped], cold_streams[skipped],
                "the skipped {skipped} stream's record and fact set must survive in the store"
            );
        }
        assert_ne!(
            md_streams["md"].0.file_map, cold_streams["md"].0.file_map,
            "the edited md stream's record must carry the new docs/guide.md content OID"
        );
        // The graph is re-assembled whole: the edited stream's new row joins the
        // skipped streams' stored rows, each exactly once.
        let md_structs = db_fqns("MATCH (n:Struct) RETURN n.fqn");
        assert!(
            md_structs.contains("md.docs/guide.md.guide.appendix"),
            "the edited md stream must graph its new heading: {md_structs:?}"
        );
        let md_languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        for lang in &expected_present {
            assert!(
                md_languages.contains(lang),
                "the skipped {lang} Language must survive from the stored fact set: \
                 {md_languages:?}"
            );
            assert_eq!(
                db_rows(&format!(
                    "MATCH (n:Language) WHERE n.fqn = '{lang}' RETURN n.fqn"
                ))
                .len(),
                1,
                "the re-assembled graph must carry exactly one {lang} Language row"
            );
        }
        let files = db_fqns("MATCH (n:File) RETURN n.fqn");
        for path in [
            "docs/guide.md",
            "config/app.yaml",
            "scripts/run.sh",
            "data/items.json",
            ".opencode/agents/implementer.md",
        ] {
            assert!(
                files.contains(path),
                "the re-assembled graph must carry the {path} File row from its stream's \
                 facts: {files:?}"
            );
        }
        assert!(
            db_fqns("MATCH (n:Agent) RETURN n.fqn").contains("agent.implementer"),
            "the skipped agent stream's definition must survive from the stored fact set"
        );
        assert_eq!(
            db_rows(&format!(
                "MATCH (n:Struct) WHERE n.fqn = '{SCANNED_FQN}' RETURN n.fqn"
            ))
            .len(),
            1,
            "the skipped sh stream's stored symbol must appear exactly once"
        );

        // A second one-file edit, to another stream: only `sh` spawns this time;
        // `md` (just re-recorded) and the rest are skipped and served from the
        // store.
        repo.write(
            "scripts/run.sh",
            "#!/bin/sh\n\ngreet() {\n  echo hello\n}\n\nsalute() {\n  echo bye\n}\n\ngreet\nsalute\n",
        );
        repo.commit_all("one-file shell edit");
        let sh_stderr = scan_capturing(&repo, false);
        assert_only_spawned(&sh_stderr, "sh");
        let sh_streams = stored_streams();
        for skipped in ["agent", "json", "md", "misc", "yaml"] {
            assert_eq!(
                sh_streams[skipped], md_streams[skipped],
                "the skipped {skipped} stream's record and fact set must survive in the store"
            );
        }
        assert_ne!(
            sh_streams["sh"].0.file_map, md_streams["sh"].0.file_map,
            "the edited sh stream's record must carry the new scripts/run.sh content OID"
        );
        let sh_structs = db_fqns("MATCH (n:Struct) RETURN n.fqn");
        assert!(
            sh_structs.contains("sh.scripts/run.sh.salute"),
            "the edited shell stream must graph its new function"
        );
        assert!(
            sh_structs.contains("md.docs/guide.md.guide.appendix"),
            "the skipped md stream's stored facts must survive in the graph"
        );
        let sh_languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        for lang in &expected_present {
            assert!(
                sh_languages.contains(lang),
                "the {lang} Language must survive the second one-file edit: {sh_languages:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: a structural fixture (`md`, `sh`, `yaml`, `misc`).
    /// Each stored per-stream `file_map` is a path -> content-blob-OID map, so
    /// the file-map diff targets a stream on a content identity change even when
    /// its path set is unchanged; a same-content rewrite (identical bytes, same
    /// OID, touched mtime) does not target its stream on the file-map arm while
    /// another stream's content edit makes the scan run; and a skipped stream's
    /// stored `file_map` stays unchanged.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_file_map_diff_targets_content_identities() {
        use apg::cache::{FactStore, LanguageRecord, blob_oid_of_bytes};
        use apg::schema::Record;

        let repo = structural_repo("parity-write-through-filemap");
        let stored_streams = || -> BTreeMap<String, (LanguageRecord, Vec<Record>)> {
            let store =
                FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored per-stream records and fact sets")
                .into_iter()
                .map(|(language, record, facts)| (language, (record, facts)))
                .collect()
        };

        let md_path = "docs/guide.md";
        let sh_path = "scripts/run.sh";

        // Cold scan: every present-file claim stream records its path -> OID map.
        scan_capturing(&repo, false);
        let cold = stored_streams();
        let guide = std::fs::read_to_string(repo.root.join(md_path)).unwrap();
        let md_old = cold["md"].0.file_map.clone();
        assert_eq!(
            md_old.get(md_path).map(String::as_str),
            Some(blob_oid_of_bytes(guide.as_bytes()).as_str()),
            "the md record's file_map must map the owned path to its git content blob OID"
        );

        // Content-identity change with the path set unchanged: rewrite
        // `docs/guide.md` with different bytes. The diff compares OIDs, so the
        // owning `md` stream targets; every skipped stream's stored record and
        // file_map stay unchanged.
        let edited_guide = format!("{guide}\n## Appendix\n\nExtra.\n");
        repo.write(md_path, &edited_guide);
        repo.commit_all("content edit to docs/guide.md");
        let edit_stderr = scan_capturing(&repo, false);
        assert_eq!(
            running_frontends(&edit_stderr),
            vec!["md".to_string()],
            "the content edit must target the owning md stream even though its path set is \
             unchanged: {edit_stderr}"
        );
        let edited = stored_streams();
        let md_after_edit = edited["md"].0.file_map.clone();
        assert_eq!(
            md_after_edit.keys().cloned().collect::<BTreeSet<_>>(),
            md_old.keys().cloned().collect::<BTreeSet<_>>(),
            "the content edit must leave the md stream's path set unchanged"
        );
        assert_ne!(
            md_after_edit[md_path], md_old[md_path],
            "the content edit must change the stored file_map content OID for the path"
        );
        assert_eq!(
            md_after_edit[md_path],
            blob_oid_of_bytes(edited_guide.as_bytes()),
            "the stored file_map OID must be the edited content's git blob OID"
        );
        for (lang, stored) in &cold {
            if lang == "md" {
                continue;
            }
            assert_eq!(
                edited[lang], *stored,
                "the skipped {lang} stream's stored record, file_map and fact set must stay \
                 unchanged"
            );
        }

        // Same-content rewrite: write the identical bytes back to `docs/guide.md`
        // (mtime touched, content OID unchanged) and edit `scripts/run.sh` so the
        // scan runs instead of the unchanged-tree fast path. Only `sh` targets;
        // `md` is skipped on the file-map arm because its path -> OID map still
        // equals its stored one.
        let sh_edited = "#!/bin/sh\n\ngreet() {\n  echo hello\n}\n\nsalute() {\n  echo bye\n}\n\ngreet\nsalute\n";
        repo.write(md_path, &edited_guide);
        repo.write(sh_path, sh_edited);
        repo.commit_all("same-content md rewrite and sh content edit");
        let rewrite_stderr = scan_capturing(&repo, false);
        assert_eq!(
            running_frontends(&rewrite_stderr),
            vec!["sh".to_string()],
            "a same-content rewrite must not target its stream on the file-map arm: \
             {rewrite_stderr}"
        );
        let rewritten = stored_streams();
        assert_eq!(
            rewritten["md"].0.file_map, md_after_edit,
            "the same-content md rewrite must leave the stored md file_map unchanged"
        );
        assert_eq!(
            rewritten["md"], edited["md"],
            "the skipped md stream's stored record, file_map and fact set must stay unchanged"
        );
        assert_eq!(
            rewritten["md"].0.file_map[md_path],
            blob_oid_of_bytes(edited_guide.as_bytes()),
            "the same-content md rewrite must keep the stored content OID"
        );
        assert_ne!(
            rewritten["sh"].0.file_map, edited["sh"].0.file_map,
            "the sh content edit must change the stored sh file_map content OID"
        );
        assert_eq!(
            rewritten["sh"].0.file_map[sh_path],
            blob_oid_of_bytes(sh_edited.as_bytes()),
            "the sh stream's stored file_map OID must be the edited content's git blob OID"
        );
        for (lang, stored) in &edited {
            if lang == "sh" || lang == "md" {
                continue;
            }
            assert_eq!(
                rewritten[lang], *stored,
                "the untouched {lang} stream's stored record, file_map and fact set must stay \
                 unchanged"
            );
        }

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: one scratch tree (structural content plus a present
    /// `infra/main.tf`) scanned through an isolated frontends dir carrying the
    /// real bundled `structfrontend` beside a `terraformfrontend` stub whose
    /// `--list-globs` claim is `globs: ["*.tf"]` with `triggers: ["*.yaml"]`.
    /// A committed edit to `config/app.yaml` — a path owned by the `yaml`
    /// stream's facts, matching the stub's trigger list while the stub's own
    /// globbed `infra/main.tf` is unchanged — targets the stub stream beside
    /// the owning `yaml` stream, updates the stub's stored `trigger_map` while
    /// its `file_map` stays put, and leaves every other stream skipped from its
    /// stored fact set. A later non-trigger markdown edit leaves the stub
    /// stream skipped.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_trigger_change_targets_the_triggering_stream() {
        #[cfg(unix)]
        {
            use apg::cache::{FactStore, LanguageRecord, blob_oid_of_bytes};
            use apg::schema::Record;
            use std::collections::BTreeMap;
            use std::os::unix::fs::PermissionsExt;

            // The stub stands in for the terraform scanner: `--list-globs`
            // declares its full claim (globs `*.tf`, triggers `*.yaml`), and a
            // scan run emits one terraform fact (`variable`).
            let stub_script = r#"#!/bin/sh
if [ "$1" = "--list-globs" ]; then
  printf '%s\n' '{"streams":[{"language":"terraform","globs":["*.tf"],"residual":false,"triggers":["*.yaml"],"version":"1.2.3","direct-child":false}]}'
  exit 0
fi
printf '%s\n' '{"type":"module","fqn":"infra"}'
printf '%s\n' '{"type":"file","path":"infra/main.tf","parent":"infra","start_line":1,"end_line":3}'
printf '%s\n' '{"type":"struct","id":"t1","parent":"infra","name":"variable","path":"infra/main.tf","start":0,"end":24,"start_line":1,"end_line":3}'
exit 0
"#;

            let repo = structural_repo("parity-write-through-trigger");
            let tf_content = "variable \"name\" {\n  default = \"demo\"\n}\n";
            repo.write("infra/main.tf", tf_content);
            repo.commit_all("present terraform source");

            // The isolated frontends dir: the real bundled structural scanner
            // beside the `terraformfrontend` stub.
            let staged_struct = common::apg_bin()
                .parent()
                .expect("apg binary has a parent")
                .join("frontends")
                .join("structfrontend");
            assert!(
                staged_struct.is_file(),
                "structfrontend is not staged at {} — run `cargo build` first",
                staged_struct.display()
            );
            let fe = std::env::temp_dir().join(format!(
                "apg-parity-trigger-frontends-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&fe);
            std::fs::create_dir_all(&fe).unwrap();
            std::os::unix::fs::symlink(&staged_struct, fe.join("structfrontend"))
                .expect("symlink the staged structfrontend into the isolated frontends dir");
            let stub = fe.join("terraformfrontend");
            std::fs::write(&stub, stub_script).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

            let scan = || {
                let out = common::ApgCommand::new(&["scan", "."])
                    .cwd(&repo.root)
                    .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                    .output();
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                assert!(out.status.success(), "scan must succeed: {stderr}");
                stderr
            };
            type Stream = (LanguageRecord, Vec<Record>);
            let stored_streams = || -> BTreeMap<String, Stream> {
                let store =
                    FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
                store
                    .language_records()
                    .expect("read the stored per-stream records and fact sets")
                    .into_iter()
                    .map(|(language, record, facts)| (language, (record, facts)))
                    .collect()
            };
            let expected_present: Vec<String> = ["md", "misc", "sh", "terraform", "yaml"]
                .into_iter()
                .map(str::to_string)
                .collect();

            // Cold scan: every present-file claim stream spawns once and records
            // its file_map beside the stub's trigger baseline.
            let cold_stderr = scan();
            let mut cold_spawns = running_frontends(&cold_stderr);
            cold_spawns.sort();
            assert_eq!(
                cold_spawns, expected_present,
                "the cold scan must spawn the fixture's present-file claim streams: {cold_stderr}"
            );
            let cold_streams = stored_streams();
            assert_eq!(
                cold_streams.keys().cloned().collect::<BTreeSet<_>>(),
                expected_present.iter().cloned().collect::<BTreeSet<_>>(),
                "the cold scan records one record and fact set per present stream"
            );
            let (cold_terraform_record, cold_terraform_facts) = cold_streams["terraform"].clone();
            assert_eq!(
                cold_terraform_record.file_map,
                BTreeMap::from([(
                    "infra/main.tf".to_string(),
                    blob_oid_of_bytes(tf_content.as_bytes()),
                )]),
                "the stub stream's file_map holds only its globbed claim"
            );
            let app_yaml_old = std::fs::read_to_string(repo.root.join("config/app.yaml")).unwrap();
            assert_eq!(
                cold_terraform_record.trigger_map,
                BTreeMap::from([(
                    "config/app.yaml".to_string(),
                    blob_oid_of_bytes(app_yaml_old.as_bytes()),
                )]),
                "the stub stream's stored trigger_map holds the trigger path's content OID"
            );
            assert!(
                cold_streams["yaml"]
                    .0
                    .file_map
                    .contains_key("config/app.yaml"),
                "the trigger path is owned by the yaml stream's facts"
            );
            assert!(
                cold_terraform_facts
                    .iter()
                    .any(|r| matches!(r, Record::Struct { name, .. } if name == "variable")),
                "the cold scan records the stub's terraform fact set: {cold_terraform_facts:?}"
            );

            // A committed edit to the trigger path: the stub's own globbed
            // `infra/main.tf` is unchanged, but its trigger changed.
            let app_yaml_new = "name: demo\nitems:\n  - one\n  - two\n  - three\n";
            repo.write("config/app.yaml", app_yaml_new);
            let trigger_head = repo.commit_all("edit the yaml trigger path");

            let trigger_stderr = scan();
            let mut trigger_spawns = running_frontends(&trigger_stderr);
            trigger_spawns.sort();
            assert_eq!(
                trigger_spawns,
                vec!["terraform".to_string(), "yaml".to_string()],
                "the trigger edit spawns the triggering stub stream beside the owning yaml stream: \
                 {trigger_stderr}"
            );
            for skipped in ["md", "misc", "sh"] {
                assert!(
                    !trigger_stderr.contains(&format!("[scan] running {skipped} frontend...")),
                    "the skipped {skipped} stream must not spawn on the trigger edit: {trigger_stderr}"
                );
            }
            let triggered = stored_streams();
            let (terraform_record, terraform_facts) = &triggered["terraform"];
            assert_eq!(
                terraform_record.file_map, cold_terraform_record.file_map,
                "the stub stream's own globbed file is unchanged, so its file_map stays put"
            );
            assert_eq!(
                terraform_record.trigger_map,
                BTreeMap::from([(
                    "config/app.yaml".to_string(),
                    blob_oid_of_bytes(app_yaml_new.as_bytes()),
                )]),
                "the trigger edit updates the stub stream's stored trigger_map to the new OID"
            );
            assert_eq!(
                terraform_record.git_sha, trigger_head,
                "the triggered stream's record carries the current scan sha"
            );
            assert_eq!(
                terraform_facts, &cold_terraform_facts,
                "the triggered stub stream's re-run facts replace its fact set wholesale"
            );
            for skipped in ["md", "misc", "sh"] {
                assert_eq!(
                    triggered[skipped], cold_streams[skipped],
                    "the skipped {skipped} stream's record and fact set must survive untouched"
                );
            }
            assert_ne!(
                triggered["yaml"].0.file_map, cold_streams["yaml"].0.file_map,
                "the owning yaml stream's file_map records the edited trigger path"
            );
            let graph = snapshot(&repo);
            assert!(
                graph
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn == "terraform.infra.variable"),
                "the triggered stub stream's facts assemble into db.lbug: {:?}",
                graph.nodes
            );
            for lang in ["md", "sh"] {
                assert!(
                    has_language_symbols(&graph, lang),
                    "the skipped {lang} stream's stored facts must survive in the graph: {:?}",
                    graph.nodes
                );
            }

            // A later non-trigger edit leaves the stub stream skipped: only the
            // owning md stream spawns.
            repo.write(
                "docs/guide.md",
                "# Guide\n\nA structural fixture.\n\n## Details\n\nMore text.\n\n## Appendix\n\nExtra.\n",
            );
            repo.commit_all("non-trigger markdown edit");
            let md_stderr = scan();
            assert_eq!(
                running_frontends(&md_stderr),
                vec!["md".to_string()],
                "a non-trigger edit leaves the stub stream skipped: {md_stderr}"
            );
            let after_md = stored_streams();
            assert_eq!(
                after_md["terraform"], triggered["terraform"],
                "the stub stream stays untouched when no trigger path changed"
            );

            let _ = std::fs::remove_dir_all(&fe);
            let _ = std::fs::remove_dir_all(&repo.root);
        }
    }

    /// e2e tier -- real I/O: one scratch tree (structural content plus a present
    /// `infra/main.tf`) scanned through an isolated frontends dir carrying the
    /// real bundled `structfrontend` beside a `terraformfrontend` stub whose
    /// `--list-globs` claim is `globs: ["*.tf"]` with `triggers: []`. The stub
    /// stream's stored record (`scanner_version`, `config_digest`) alone drives
    /// targeting: rewriting the stub to declare scanner version `2.0.0` (its
    /// globbed file map and trigger baseline unchanged) targets the stub stream
    /// alone, and a committed `apg/config.json` `frontends.terraform` option
    /// change then targets the stub stream alone again, re-writing its store
    /// record to the new digest. Every unaffected stream stays skipped from its
    /// stored fact set.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_scanner_version_and_config_digest_target_their_streams() {
        #[cfg(unix)]
        {
            use apg::cache::{FactStore, LanguageRecord, blob_oid_of_bytes, digest_str};
            use apg::schema::Record;
            use std::collections::BTreeMap;
            use std::os::unix::fs::PermissionsExt;

            // The stub stands in for the terraform scanner: `--list-globs`
            // declares its full claim (globs `*.tf`, triggers `[]`, the given
            // scanner version), and a scan run emits one terraform fact.
            let stub_script = |version: &str| -> String {
                format!(
                    r#"#!/bin/sh
if [ "$1" = "--list-globs" ]; then
  printf '%s\n' '{{"streams":[{{"language":"terraform","globs":["*.tf"],"residual":false,"triggers":[],"version":"{version}","direct-child":false}}]}}'
  exit 0
fi
printf '%s\n' '{{"type":"module","fqn":"infra"}}'
printf '%s\n' '{{"type":"file","path":"infra/main.tf","parent":"infra","start_line":1,"end_line":3}}'
printf '%s\n' '{{"type":"struct","id":"t1","parent":"infra","name":"variable","path":"infra/main.tf","start":0,"end":24,"start_line":1,"end_line":3}}'
exit 0
"#
                )
            };

            let repo = structural_repo("parity-write-through-version-digest");
            let tf_content = "variable \"name\" {\n  default = \"demo\"\n}\n";
            repo.write("infra/main.tf", tf_content);
            repo.commit_all("present terraform source");

            // The isolated frontends dir: the real bundled structural scanner
            // beside the `terraformfrontend` stub.
            let staged_struct = common::apg_bin()
                .parent()
                .expect("apg binary has a parent")
                .join("frontends")
                .join("structfrontend");
            assert!(
                staged_struct.is_file(),
                "structfrontend is not staged at {} — run `cargo build` first",
                staged_struct.display()
            );
            let fe = std::env::temp_dir().join(format!(
                "apg-parity-version-digest-frontends-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&fe);
            std::fs::create_dir_all(&fe).unwrap();
            std::os::unix::fs::symlink(&staged_struct, fe.join("structfrontend"))
                .expect("symlink the staged structfrontend into the isolated frontends dir");
            let stub = fe.join("terraformfrontend");
            let write_stub = |version: &str| {
                std::fs::write(&stub, stub_script(version)).unwrap();
                std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            write_stub("1.2.3");

            let scan = || {
                let out = common::ApgCommand::new(&["scan", "."])
                    .cwd(&repo.root)
                    .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                    .output();
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                assert!(out.status.success(), "scan must succeed: {stderr}");
                stderr
            };
            type Stream = (LanguageRecord, Vec<Record>);
            let stored_streams = || -> BTreeMap<String, Stream> {
                let store =
                    FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
                store
                    .language_records()
                    .expect("read the stored per-stream records and fact sets")
                    .into_iter()
                    .map(|(language, record, facts)| (language, (record, facts)))
                    .collect()
            };
            let expected_present: Vec<String> = ["md", "misc", "sh", "terraform", "yaml"]
                .into_iter()
                .map(str::to_string)
                .collect();

            // Cold scan: every present-file claim stream spawns once and records
            // its baseline, the stub stream at scanner version 1.2.3 with the
            // empty frontends option digest.
            let cold_stderr = scan();
            let mut cold_spawns = running_frontends(&cold_stderr);
            cold_spawns.sort();
            assert_eq!(
                cold_spawns, expected_present,
                "the cold scan must spawn the fixture's present-file claim streams: {cold_stderr}"
            );
            let cold = stored_streams();
            assert_eq!(
                cold.keys().cloned().collect::<BTreeSet<_>>(),
                expected_present.iter().cloned().collect::<BTreeSet<_>>(),
                "the cold scan records one record and fact set per present stream"
            );
            let cold_tf = cold["terraform"].clone();
            assert_eq!(
                cold_tf.0.scanner_version, "1.2.3",
                "the cold stub stream records its declared scanner version"
            );
            let empty_digest = digest_str("frontend=terraform={}");
            assert_eq!(
                cold_tf.0.config_digest, empty_digest,
                "an absent frontends.terraform option map digests as the empty object"
            );
            assert_eq!(
                cold_tf.0.file_map,
                BTreeMap::from([(
                    "infra/main.tf".to_string(),
                    blob_oid_of_bytes(tf_content.as_bytes()),
                )]),
                "the stub stream's file_map holds only its globbed claim"
            );
            assert!(
                cold_tf.0.trigger_map.is_empty(),
                "the stub stream declares no triggers, so its trigger baseline is empty"
            );

            // (a) scanner version: rewrite the stub's claim to declare 2.0.0
            // with the same globs, triggers and facts. No repo file changed, so
            // the file map and trigger baseline still match; only the stored
            // scanner_version diverges.
            write_stub("2.0.0");
            let version_stderr = scan();
            assert_eq!(
                running_frontends(&version_stderr),
                vec!["terraform".to_string()],
                "a scanner_version mismatch alone must target the stub stream: {version_stderr}"
            );
            for skipped in ["md", "misc", "sh", "yaml"] {
                assert!(
                    !version_stderr.contains(&format!("[scan] running {skipped} frontend...")),
                    "the skipped {skipped} stream must not spawn on the scanner version change: \
                     {version_stderr}"
                );
            }
            let after_version = stored_streams();
            let (version_record, version_facts) = &after_version["terraform"];
            assert_eq!(
                version_record.scanner_version, "2.0.0",
                "the re-run stub stream records its new declared scanner version"
            );
            assert_eq!(
                version_record.file_map, cold_tf.0.file_map,
                "the scanner version change leaves the stub stream's file_map unchanged"
            );
            assert_eq!(
                version_record.trigger_map, cold_tf.0.trigger_map,
                "the scanner version change leaves the stub stream's trigger baseline unchanged"
            );
            assert_eq!(
                version_record.config_digest, cold_tf.0.config_digest,
                "the scanner version change leaves the stub stream's config digest unchanged"
            );
            assert_eq!(
                version_facts, &cold_tf.1,
                "the re-run stub stream's facts are unchanged"
            );
            for skipped in ["md", "misc", "sh", "yaml"] {
                assert_eq!(
                    after_version[skipped], cold[skipped],
                    "the skipped {skipped} stream's record and fact set must survive untouched"
                );
            }
            let graph = snapshot(&repo);
            assert!(
                graph
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn == "terraform.infra.variable"),
                "the re-run stub stream's facts assemble into db.lbug: {:?}",
                graph.nodes
            );
            for lang in ["md", "sh", "yaml"] {
                assert!(
                    has_language_symbols(&graph, lang),
                    "the skipped {lang} stream's stored facts must survive in the graph: {:?}",
                    graph.nodes
                );
            }

            // (b) config digest: change the stub stream's own
            // `frontends.terraform` option map in `apg/config.json` (preserving
            // every other key) and commit it. No stream-owned file changes, so
            // only the stub stream's config digest diverges.
            let config_path = repo.root.join("apg/config.json");
            let mut config: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
            config.as_object_mut().unwrap().insert(
                "frontends".to_string(),
                serde_json::json!({"terraform": {"mode": "strict"}}),
            );
            let mut config_text = serde_json::to_string_pretty(&config).unwrap();
            config_text.push('\n');
            std::fs::write(&config_path, config_text).unwrap();
            repo.commit_all("change the terraform frontend option map");

            let digest_stderr = scan();
            assert_eq!(
                running_frontends(&digest_stderr),
                vec!["terraform".to_string()],
                "a config_digest mismatch alone must target the stub stream: {digest_stderr}"
            );
            for skipped in ["md", "misc", "sh", "yaml"] {
                assert!(
                    !digest_stderr.contains(&format!("[scan] running {skipped} frontend...")),
                    "the skipped {skipped} stream must not spawn on the config change: \
                     {digest_stderr}"
                );
            }
            let after_config = stored_streams();
            let (config_record, config_facts) = &after_config["terraform"];
            let options = config
                .pointer("/frontends/terraform")
                .cloned()
                .expect("the fixture config must carry frontends.terraform");
            let expected_digest = digest_str(&format!(
                "frontend=terraform={}",
                serde_json::to_string(&options).unwrap()
            ));
            assert_ne!(
                expected_digest, cold_tf.0.config_digest,
                "the changed frontend option map must digest differently from the empty object"
            );
            assert_eq!(
                config_record.config_digest, expected_digest,
                "the re-run stub stream's record is re-written to the new config digest"
            );
            assert_eq!(
                config_record.scanner_version, "2.0.0",
                "the config change leaves the stub stream's scanner version unchanged"
            );
            assert_eq!(
                config_record.file_map, cold_tf.0.file_map,
                "the config change leaves the stub stream's file_map unchanged"
            );
            assert_eq!(
                config_record.trigger_map, cold_tf.0.trigger_map,
                "the config change leaves the stub stream's trigger baseline unchanged"
            );
            assert_eq!(
                config_facts, &cold_tf.1,
                "the re-run stub stream's facts are unchanged"
            );
            for skipped in ["md", "misc", "sh", "yaml"] {
                assert_eq!(
                    after_config[skipped], cold[skipped],
                    "the skipped {skipped} stream's record and fact set must survive untouched"
                );
            }
            let graph = snapshot(&repo);
            assert!(
                graph
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn == "terraform.infra.variable"),
                "the stub stream's facts assemble into db.lbug after the config change: {:?}",
                graph.nodes
            );
            for lang in ["md", "sh", "yaml"] {
                assert!(
                    has_language_symbols(&graph, lang),
                    "the skipped {lang} stream's stored facts must survive in the graph: {:?}",
                    graph.nodes
                );
            }

            let _ = std::fs::remove_dir_all(&fe);
            let _ = std::fs::remove_dir_all(&repo.root);
        }
    }

    /// e2e tier -- real I/O: a structural fixture (`md`, `misc`, `sh`, `yaml`).
    /// Rewriting one stored stream record's `apg_version` in the shared fact
    /// store (no repo file changed, so its file map, scanner version and config
    /// digest all still match) targets every in-play stream on the next
    /// unchanged-tree scan; the re-run streams re-record the current binary's
    /// `apg_version`, and a following unchanged-tree scan spawns no frontend
    /// and still assembles from the store (no `fast-path` line).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_apg_version_mismatch_targets_every_language() {
        use apg::cache::{FactStore, LanguageRecord};
        use apg::schema::Record;

        let repo = structural_repo("parity-write-through-apg-version");
        let stored_streams = || -> BTreeMap<String, (LanguageRecord, Vec<Record>)> {
            let store =
                FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored per-stream records and fact sets")
                .into_iter()
                .map(|(language, record, facts)| (language, (record, facts)))
                .collect()
        };
        let expected_present: Vec<String> = ["md", "misc", "sh", "yaml"]
            .into_iter()
            .map(str::to_string)
            .collect();

        // Cold scan: every present-file claim stream spawns once and records the
        // current binary's apg_version.
        let cold_stderr = scan_capturing(&repo, false);
        let mut cold_spawns = running_frontends(&cold_stderr);
        cold_spawns.sort();
        assert_eq!(
            cold_spawns, expected_present,
            "the cold scan must spawn the fixture's present-file claim streams: {cold_stderr}"
        );
        let cold = stored_streams();
        assert_eq!(
            cold.keys().cloned().collect::<BTreeSet<_>>(),
            expected_present.iter().cloned().collect::<BTreeSet<_>>(),
            "the cold scan records one record and fact set per present stream"
        );
        for lang in &expected_present {
            assert_eq!(
                cold[lang].0.apg_version,
                env!("CARGO_PKG_VERSION"),
                "the cold {lang} stream records the current binary's apg_version"
            );
        }

        // An unchanged tree with every stored record current spawns no frontend
        // and still assembles the graph from the store (no fast-path line).
        let baseline_stderr = scan_capturing(&repo, false);
        assert!(
            !baseline_stderr.contains("fast-path"),
            "an unchanged tree scan must not report a fast path: {baseline_stderr}"
        );
        assert!(
            running_frontends(&baseline_stderr).is_empty(),
            "the unchanged-tree scan must spawn no frontend: {baseline_stderr}"
        );
        assert!(
            baseline_stderr.contains("graph (full load):")
                && baseline_stderr.contains("[load] writing parquet load files")
                && baseline_stderr
                    .contains("[load] db.lbug rebuilt on the session's held connection"),
            "the unchanged-tree scan must run the full store assembly and bulk load: {baseline_stderr}"
        );

        // Simulate a stored record written by another apg version: rewrite one
        // stream's record apg_version in the shared fact store (its fact set is
        // written back unchanged, and no repo file changed, so the tree stays
        // fresh and no other target arm diverges).
        let victim = "sh";
        let (victim_record, victim_facts) = cold[victim].clone();
        let mut stale_record = victim_record.clone();
        stale_record.apg_version = "0.0.0-other".to_string();
        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
        store
            .replace_language(victim, &stale_record, &victim_facts)
            .expect("rewrite the stored record's apg_version");
        assert_eq!(
            stored_streams()[victim].0.apg_version,
            "0.0.0-other",
            "the rewritten stored record must carry the mismatched apg_version"
        );

        // Unchanged-tree scan: any stored record's apg_version mismatch targets
        // every in-play stream, even though no file changed.
        let mismatch_stderr = scan_capturing(&repo, false);
        let mut mismatch_spawns = running_frontends(&mismatch_stderr);
        mismatch_spawns.sort();
        assert_eq!(
            mismatch_spawns, expected_present,
            "an apg_version mismatch on any stored record must target every in-play stream: \
             {mismatch_stderr}"
        );
        assert!(
            !mismatch_stderr.contains("fast-path"),
            "a version mismatch must bypass the unchanged-tree fast path: {mismatch_stderr}"
        );

        // Every re-run stream re-records the current binary's apg_version with
        // its fact set unchanged.
        let after_mismatch = stored_streams();
        for lang in &expected_present {
            assert_eq!(
                after_mismatch[lang].0.apg_version,
                env!("CARGO_PKG_VERSION"),
                "the re-run {lang} stream re-records the current binary's apg_version"
            );
            assert_eq!(
                after_mismatch[lang].1, cold[lang].1,
                "the re-run {lang} stream's facts are unchanged"
            );
        }

        // Every record is current again: the following unchanged-tree scan
        // spawns no frontend and still assembles from the store (no fast-path line).
        let settled_stderr = scan_capturing(&repo, false);
        assert!(
            !settled_stderr.contains("fast-path"),
            "the settled unchanged tree scan must not report a fast path: {settled_stderr}"
        );
        assert!(
            running_frontends(&settled_stderr).is_empty(),
            "the settled unchanged-tree scan must spawn no frontend: {settled_stderr}"
        );
        assert!(
            settled_stderr.contains("graph (full load):")
                && settled_stderr.contains("[load] writing parquet load files")
                && settled_stderr
                    .contains("[load] db.lbug rebuilt on the session's held connection"),
            "the settled unchanged-tree scan must run the full store assembly and bulk load: {settled_stderr}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: a structural fixture (`md`, `misc`, `sh`, `yaml`)
    /// scanned cold to fill the shared fact store. Rewriting the store's
    /// recorded format marker to the previous `FACTS_FORMAT_VERSION` makes the
    /// next open discard the old store and rebuild it empty (no migration), so
    /// the next unchanged-tree scan sees no per-stream records, targets every
    /// present stream (all spawn), and repopulates the store at the current
    /// format; the settled unchanged-tree scan then spawns zero frontends and
    /// still assembles from the store (no `fast-path` line).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_fact_store_format_change_rebuilds_empty() {
        use apg::cache::{FACTS_DB, FACTS_FORMAT_VERSION, FactStore, LanguageRecord};
        use apg::schema::Record;
        use redb::{ConcurrencyMode, Database, ReadableDatabase, ReadableTable, TableDefinition};

        let repo = structural_repo("parity-write-through-format");
        let stored_streams = || -> BTreeMap<String, (LanguageRecord, Vec<Record>)> {
            let store =
                FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored per-stream records and fact sets")
                .into_iter()
                .map(|(language, record, facts)| (language, (record, facts)))
                .collect()
        };
        let expected_present: Vec<String> = ["md", "misc", "sh", "yaml"]
            .into_iter()
            .map(str::to_string)
            .collect();

        // Cold scan: every present-file claim stream spawns once and records a
        // per-stream record and fact set at the current format.
        let cold_stderr = scan_capturing(&repo, false);
        let mut cold_spawns = running_frontends(&cold_stderr);
        cold_spawns.sort();
        assert_eq!(
            cold_spawns, expected_present,
            "the cold scan must spawn the fixture's present-file claim streams: {cold_stderr}"
        );
        let cold = stored_streams();
        assert_eq!(
            cold.keys().cloned().collect::<BTreeSet<_>>(),
            expected_present.iter().cloned().collect::<BTreeSet<_>>(),
            "the cold scan records one record and fact set per present stream"
        );

        // Rewrite the store's recorded format marker to the previous version
        // through a direct redb open (no store API writes the marker).
        let store_root = FactStore::resolve(&repo.apg_root())
            .expect("resolve the shared fact store")
            .root;
        let db_path = store_root.join(FACTS_DB);
        let meta = TableDefinition::<&str, u32>::new("meta");
        let open_db = || {
            Database::builder()
                .set_concurrency_mode(ConcurrencyMode::MultiWriter)
                .set_check_integrity_on_open(true)
                .open(&db_path)
                .expect("open facts.db directly")
        };
        let recorded_format = || -> Option<u32> {
            let db = open_db();
            let txn = db.begin_read().expect("read transaction");
            let table = txn.open_table(meta).expect("open the meta table");
            table
                .get("format")
                .expect("read the format marker")
                .map(|value| value.value())
        };
        {
            let db = open_db();
            let txn = db.begin_write().expect("write transaction");
            txn.open_table(meta)
                .expect("open the meta table")
                .insert("format", FACTS_FORMAT_VERSION - 1)
                .expect("write the older format marker");
            txn.commit().expect("commit the older format marker");
        }
        assert_eq!(
            recorded_format(),
            Some(FACTS_FORMAT_VERSION - 1),
            "the store must record the older format marker"
        );

        // Opening the store discards the older-format store and rebuilds it
        // empty at the current format — no stored stream survives.
        {
            let store = FactStore::at(store_root.clone());
            assert!(
                store
                    .language_records()
                    .expect("read the rebuilt store")
                    .is_empty(),
                "opening an older-format store must rebuild it empty"
            );
            assert!(
                store.is_empty(),
                "the rebuilt store carries no stream record"
            );
        }
        assert_eq!(
            recorded_format(),
            Some(FACTS_FORMAT_VERSION),
            "the rebuilt store records the current format"
        );

        // Unchanged-tree scan: with no stored record every present stream
        // targets and spawns on the one scan path.
        let rebuild_stderr = scan_capturing(&repo, false);
        let mut rebuild_spawns = running_frontends(&rebuild_stderr);
        rebuild_spawns.sort();
        assert_eq!(
            rebuild_spawns, expected_present,
            "an empty store must target every present stream: {rebuild_stderr}"
        );
        assert!(
            !rebuild_stderr.contains("fast-path"),
            "a scan never reports a fast path: {rebuild_stderr}"
        );

        // The scan repopulates the store at the current format with the same
        // per-stream facts.
        let rebuilt = stored_streams();
        assert_eq!(
            rebuilt.keys().cloned().collect::<BTreeSet<_>>(),
            expected_present.iter().cloned().collect::<BTreeSet<_>>(),
            "the scan repopulates one record and fact set per present stream"
        );
        for lang in &expected_present {
            assert_eq!(
                rebuilt[lang].0.apg_version,
                env!("CARGO_PKG_VERSION"),
                "the repopulated {lang} stream records the current binary's apg_version"
            );
            assert_eq!(
                rebuilt[lang].1, cold[lang].1,
                "the repopulated {lang} stream's facts are unchanged"
            );
        }
        assert_eq!(
            recorded_format(),
            Some(FACTS_FORMAT_VERSION),
            "the repopulated store stays at the current format"
        );

        // Every record is current again: the following unchanged-tree scan
        // spawns no frontend and still assembles from the store (no fast-path
        // line).
        let settled_stderr = scan_capturing(&repo, false);
        assert!(
            !settled_stderr.contains("fast-path"),
            "the settled unchanged tree scan must not report a fast path: {settled_stderr}"
        );
        assert!(
            running_frontends(&settled_stderr).is_empty(),
            "the settled unchanged-tree scan must spawn no frontend: {settled_stderr}"
        );
        assert!(
            settled_stderr.contains("graph (full load):")
                && settled_stderr.contains("[load] writing parquet load files")
                && settled_stderr
                    .contains("[load] db.lbug rebuilt on the session's held connection"),
            "the settled unchanged-tree scan must run the full store assembly and bulk load: {settled_stderr}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: a structural fixture (`md`, `misc`, `sh`, `yaml`)
    /// scanned cold to fill the shared fact store, then a durable spec claiming
    /// the real scanned shell function (`sh.scripts/run.sh.greet`) and a plan
    /// store declaring a planned placeholder AT that same real code FQN
    /// (`apg/.trans/plan/planned.jsonl`, what `apg plan planned add` writes). A
    /// committed one-file markdown edit then runs a changed-tree scan that spawns
    /// only `md`: the skipped `sh` stream is assembled from its stored fact set
    /// as-is, and the stored declaration supersedes the planned placeholder — the
    /// code node stays real (status cleared, location filled), the planned row is
    /// gone, and the incident `implemented-by` edge resolves to the real node. The
    /// changed-tree database then equals a `--force` rebuild of the same tree on
    /// every table, row for row with multiplicity, with only `Scan.scanned_at`
    /// (and the rel properties encoding) normalised.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_planned_node_realizes_from_stored_facts_when_stream_skipped() {
        use apg::cache::{FactStore, LanguageRecord};
        use apg::schema::Record;

        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost or
        /// duplicated row fails. The `Scan` row's wall-clock `scanned_at` and
        /// the rel properties encoding are normalised so the two arms compare
        /// semantics rather than storage detail.
        fn every_table_snapshot(path: &Path) -> BTreeMap<String, usize> {
            let db = lbug::Database::new(path, apg::testutil::fixture_db_config().read_only(true))
                .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
            let conn = lbug::Connection::new(&db).expect("open connection");
            let text = |row: &[String], i: usize| row.get(i).cloned().unwrap_or_default();
            let (names, tables) =
                apg::artifacts::probe::query_rows(&conn, "CALL show_tables() RETURN name, type")
                    .expect("enumerate tables");
            let name_i = apg::artifacts::probe::column_index(&names, "name").unwrap();
            let type_i = apg::artifacts::probe::column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = text(&table_row, name_i);
                let kind = text(&table_row, type_i);
                let (tnames, trows) = apg::artifacts::probe::query_rows(
                    &conn,
                    &format!("CALL table_info('{table}') RETURN *"),
                )
                .unwrap();
                let prop_i = apg::artifacts::probe::column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows.iter().map(|r| text(r, prop_i)).collect();
                props.sort();
                let (_, rows) = if kind == "REL" {
                    let mut columns: Vec<String> = vec!["a.fqn".into(), "b.fqn".into()];
                    columns.extend(props.iter().map(|p| format!("r.`{p}`")));
                    apg::artifacts::probe::query_rows(
                        &conn,
                        &format!("MATCH (a)-[r:{table}]->(b) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                } else {
                    let columns: Vec<String> = props.iter().map(|p| format!("n.`{p}`")).collect();
                    apg::artifacts::probe::query_rows(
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
                        cells[2 + i] = apg::layers::properties_json(
                            &apg::layers::properties_from_json(&cells[2 + i]).unwrap(),
                        );
                    }
                    *out.entry(format!("{kind}:{table}:{}", cells.join("|")))
                        .or_default() += 1;
                }
            }
            out
        }

        let repo = structural_repo("parity-write-through-planned");
        let stored_streams = || -> BTreeMap<String, (LanguageRecord, Vec<Record>)> {
            let store =
                FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored per-stream records and fact sets")
                .into_iter()
                .map(|(language, record, facts)| (language, (record, facts)))
                .collect()
        };
        let db_rows = |query: &str| -> Vec<Vec<String>> {
            let db = lbug::Database::new(
                db_path(&repo),
                apg::testutil::fixture_db_config().read_only(true),
            )
            .unwrap_or_else(|e| panic!("open {}: {e}", db_path(&repo).display()));
            let conn = lbug::Connection::new(&db).expect("open connection");
            let (_, rows) = apg::artifacts::probe::query_rows(&conn, query).unwrap();
            rows
        };
        let expected_present: Vec<String> = ["md", "misc", "sh", "yaml"]
            .into_iter()
            .map(str::to_string)
            .collect();

        // Cold scan: every present-file claim stream spawns once and records its
        // fact set; the shell stream's stored facts carry the real declaration.
        let cold_stderr = scan_capturing(&repo, false);
        let mut cold_spawns = running_frontends(&cold_stderr);
        cold_spawns.sort();
        assert_eq!(
            cold_spawns, expected_present,
            "the cold scan must spawn the fixture's present-file claim streams: {cold_stderr}"
        );
        let cold_streams = stored_streams();
        assert_eq!(
            cold_streams.keys().cloned().collect::<BTreeSet<_>>(),
            expected_present.iter().cloned().collect::<BTreeSet<_>>(),
            "the cold scan records one record and fact set per present stream"
        );
        let cold_realized = db_rows(&format!(
            "MATCH (n:Struct) WHERE n.fqn = '{SCANNED_FQN}' \
             RETURN n.fqn, n.status, n.path, n.start_line, n.end_line"
        ));
        assert_eq!(
            cold_realized.len(),
            1,
            "the cold scan must graph exactly one Struct at {SCANNED_FQN}: {cold_realized:?}"
        );
        assert_eq!(
            cold_realized[0][2], "scripts/run.sh",
            "the cold sh stream's stored declaration must carry its path: {:?}",
            cold_realized[0]
        );
        assert!(
            cold_realized[0][3].trim().parse::<i64>().unwrap_or(0) > 0,
            "the cold sh stream's stored declaration must carry its start line: {:?}",
            cold_realized[0]
        );

        // Declare the durable spec (its `implemented-by` claims SCANNED_FQN) and
        // a planned node at the same real scanned FQN in the plan store — the
        // file `apg plan planned add` writes. The `apg/` layout is pruned from
        // every stream's filtered file map and `.trans/` is gitignored, so no
        // stream record or file map changes.
        seed_durable_spec(&repo);
        let planned_path = apg::specs::plan_store_dir(&repo.apg_root()).join("planned.jsonl");
        apg::specs::write_jsonl(
            &planned_path,
            &[Record::PlannedNode {
                fqn: SCANNED_FQN.to_string(),
                kind: "struct".to_string(),
                name: "greet".to_string(),
                parent: String::new(),
            }],
        )
        .unwrap_or_else(|e| panic!("write plan store {}: {e:#}", planned_path.display()));
        repo.commit_all("durable spec + planned node at the real scanned FQN");

        // A committed one-file markdown edit changes only the `md` stream's file
        // map; the `sh` stream holding the planned FQN is skipped.
        repo.write(
            "docs/guide.md",
            "# Guide\n\nA structural fixture.\n\n## Details\n\nMore text.\n\n## Appendix\n\nExtra.\n",
        );
        repo.commit_all("one-file markdown edit");

        let changed_stderr = scan_capturing(&repo, false);
        assert_eq!(
            running_frontends(&changed_stderr),
            vec!["md".to_string()],
            "the one-file markdown edit must spawn only the md frontend: {changed_stderr}"
        );
        assert!(
            !changed_stderr.contains("[scan] running sh frontend..."),
            "the skipped sh stream must not spawn: {changed_stderr}"
        );
        let changed_streams = stored_streams();
        assert_eq!(
            changed_streams["sh"], cold_streams["sh"],
            "the skipped sh stream's record and fact set must survive untouched in the store"
        );

        // The skipped sh stream's stored declaration supersedes the planned
        // placeholder at its FQN: one real Struct row, status cleared and its
        // location filled.
        let realized = db_rows(&format!(
            "MATCH (n:Struct) WHERE n.fqn = '{SCANNED_FQN}' \
             RETURN n.fqn, n.status, n.path, n.start_line, n.end_line"
        ));
        assert_eq!(
            realized.len(),
            1,
            "exactly one Struct row at {SCANNED_FQN}: {realized:?}"
        );
        let row = &realized[0];
        assert_eq!(row[0], SCANNED_FQN);
        assert!(
            row[1].is_empty(),
            "the stored declaration must clear status (a planned placeholder would leave \
             `planned`): {row:?}"
        );
        assert_eq!(
            row[2], "scripts/run.sh",
            "the stored declaration must fill the node's path: {row:?}"
        );
        let start_line: i64 = row[3].trim().parse().unwrap_or(0);
        let end_line: i64 = row[4].trim().parse().unwrap_or(0);
        assert!(
            start_line > 0 && end_line >= start_line,
            "the stored declaration must fill the node's location: {row:?}"
        );

        // The planned row is gone (never a still-planned row at the FQN), and the
        // Component's `implemented-by` claim re-points to the real located node.
        let audit = authored_rows(&db_path(&repo));
        assert_eq!(
            audit.components,
            vec![COMPONENT_FQN.to_string()],
            "the graph must carry exactly the one authored Component"
        );
        assert!(
            audit.planned.is_empty(),
            "the planned placeholder at {SCANNED_FQN} must be gone/obsolete after realization: \
             {:?}",
            audit.planned
        );
        assert_eq!(
            audit.implemented_by,
            vec![(COMPONENT_FQN.to_string(), SCANNED_FQN.to_string())],
            "the `implemented-by` edge must resolve to the real scanned FQN"
        );
        let edge_target = db_rows(&format!(
            "MATCH (c:Component)-[:SpecImplementedBy]->(n:Struct) WHERE c.fqn = '{COMPONENT_FQN}' \
             RETURN n.fqn, n.status, n.path, n.start_line"
        ));
        assert_eq!(
            edge_target.len(),
            1,
            "the implemented-by edge must point at the one real Struct row: {edge_target:?}"
        );
        assert_eq!(edge_target[0][0], SCANNED_FQN);
        assert!(
            edge_target[0][1].is_empty(),
            "the implemented-by endpoint must be the real (not planned) node: {:?}",
            edge_target[0]
        );
        assert_eq!(edge_target[0][2], "scripts/run.sh");
        assert!(
            edge_target[0][3].trim().parse::<i64>().unwrap_or(0) > 0,
            "the implemented-by endpoint must carry the real location: {:?}",
            edge_target[0]
        );

        // Every table row of the changed-tree database equals a `--force`
        // rebuild of the same tree, multiplicity included.
        let targeted = every_table_snapshot(&db_path(&repo));
        assert!(
            !targeted.is_empty(),
            "the changed-tree database must carry rows"
        );
        let forced_stderr = scan_capturing(&repo, true);
        let mut forced_spawns = running_frontends(&forced_stderr);
        forced_spawns.sort();
        assert_eq!(
            forced_spawns, expected_present,
            "the forced rebuild must spawn the fixture's present-file claim streams: \
             {forced_stderr}"
        );
        let forced = every_table_snapshot(&db_path(&repo));
        let mut discrepancies: Vec<String> = Vec::new();
        for (row, count) in &targeted {
            match forced.get(row) {
                Some(other) if other == count => {}
                Some(other) => discrepancies.push(format!(
                    "count {row}: changed-tree {count}, --force {other}"
                )),
                None => discrepancies.push(format!("only changed-tree: {row} x{count}")),
            }
        }
        for (row, count) in &forced {
            if !targeted.contains_key(row) {
                discrepancies.push(format!("only --force: {row} x{count}"));
            }
        }
        assert!(
            discrepancies.is_empty(),
            "the changed-tree scan's database must equal a --force rebuild on every table; \
             {} discrepanc(ies):\n{}",
            discrepancies.len(),
            discrepancies.join("\n")
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }

    /// e2e tier -- real I/O: a structural fixture (`md`, `sh`, `yaml`, `misc`)
    /// cold-scanned to fill the shared fact store. Adding `config/app.yaml` to
    /// the committed `apg/config.json` `ignore` list removes that path from the
    /// filtered snapshot, so the owning `yaml` stream's current file map loses
    /// it: only `yaml` targets through the file-map diff (the ignore list is
    /// not part of any stream's `config_digest`, so no config-drift branch
    /// targets every stream), its re-run replaces its fact set wholesale, the
    /// ignored file's `File` FQN departs from the graph, and every unrelated
    /// stream stays skipped from its stored fact set.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + shared fact store); run via cargo test-e2e"]
    fn write_through_ignore_change_targets_via_filtered_file_map() {
        use apg::cache::{FactStore, LanguageRecord, blob_oid_of_bytes};
        use apg::schema::Record;

        let repo = structural_repo("parity-write-through-ignore");
        let stored_streams = || -> BTreeMap<String, (LanguageRecord, Vec<Record>)> {
            let store =
                FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored per-stream records and fact sets")
                .into_iter()
                .map(|(language, record, facts)| (language, (record, facts)))
                .collect()
        };
        let expected_present: Vec<String> = ["md", "misc", "sh", "yaml"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let ignored_path = "config/app.yaml";

        // Cold scan: every present stream records its facts, and the yaml
        // stream's file map holds its only owned path at its content OID.
        let cold_stderr = scan_capturing(&repo, false);
        let mut cold_spawns = running_frontends(&cold_stderr);
        cold_spawns.sort();
        assert_eq!(
            cold_spawns, expected_present,
            "the cold scan must spawn the fixture's present-file claim streams: {cold_stderr}"
        );
        let cold = stored_streams();
        let app_yaml = std::fs::read_to_string(repo.root.join(ignored_path))
            .unwrap_or_else(|e| panic!("read {ignored_path}: {e}"));
        assert_eq!(
            cold["yaml"]
                .0
                .file_map
                .get(ignored_path)
                .map(String::as_str),
            Some(blob_oid_of_bytes(app_yaml.as_bytes()).as_str()),
            "the cold yaml file_map must hold {ignored_path} at its content OID"
        );
        let cold_yaml = cold["yaml"].clone();
        assert!(
            cold_yaml.1.iter().any(
                |record| matches!(record, Record::File { path, .. } if path.ends_with(ignored_path))
            ),
            "the cold yaml fact set must carry the File record for {ignored_path}: {:?}",
            cold_yaml.1
        );
        let cold_graph = snapshot(&repo);
        assert!(
            cold_graph
                .nodes
                .iter()
                .any(|node| node.label == "File" && node.fqn == ignored_path),
            "the cold graph must carry the File node for {ignored_path}: {:?}",
            cold_graph.nodes
        );

        // Add the path to the committed `ignore` list; the commit moves the
        // freshness key so the scan runs rather than the unchanged-tree fast path.
        let config_path = repo.root.join("apg/config.json");
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        config
            .as_object_mut()
            .unwrap()
            .insert("ignore".to_string(), serde_json::json!([ignored_path]));
        let mut config_text = serde_json::to_string_pretty(&config).unwrap();
        config_text.push('\n');
        std::fs::write(&config_path, config_text).unwrap();
        repo.commit_all("add config/app.yaml to the scan ignore list");

        let ignore_stderr = scan_capturing(&repo, false);
        assert!(
            !ignore_stderr.contains("[scan] fast-path:"),
            "the committed config change must run the scan, not the fast path: {ignore_stderr}"
        );
        assert_eq!(
            running_frontends(&ignore_stderr),
            vec!["yaml".to_string()],
            "the ignore-list edit must target only the stream that lost the ignored path: \
             {ignore_stderr}"
        );
        for skipped in ["md", "misc", "sh"] {
            assert!(
                !ignore_stderr.contains(&format!("[scan] running {skipped} frontend...")),
                "the unchanged {skipped} stream must stay skipped from its stored fact set: \
                 {ignore_stderr}"
            );
        }

        // The yaml stream targets through the filtered snapshot's file-map diff
        // — its config digest is untouched — and its wholesale replacement drops
        // the ignored path from the stored record and fact set.
        let after = stored_streams();
        assert_eq!(
            after["yaml"].0.config_digest, cold_yaml.0.config_digest,
            "the global ignore list is not a stream config digest — the yaml target came from \
             the filtered snapshot file-map diff"
        );
        assert!(
            after["yaml"].0.file_map.is_empty(),
            "the yaml stream owned only {ignored_path}, so its filtered file map is now empty: {:?}",
            after["yaml"].0.file_map
        );
        assert!(
            !after["yaml"].1.iter().any(
                |record| matches!(record, Record::File { path, .. } if path.ends_with(ignored_path))
            ),
            "the re-run yaml fact set must no longer carry the File record for {ignored_path}: {:?}",
            after["yaml"].1
        );
        for skipped in ["md", "misc", "sh"] {
            assert_eq!(
                after[skipped], cold[skipped],
                "the skipped {skipped} stream's record and fact set must survive untouched"
            );
        }

        // The ignored file's File FQN departs from the graph; the kept File FQNs
        // of the skipped streams survive.
        let graph = snapshot(&repo);
        assert!(
            !graph
                .nodes
                .iter()
                .any(|node| node.label == "File" && node.fqn == ignored_path),
            "the ignored file's File FQN must depart from the graph: {:?}",
            graph.nodes
        );
        for kept in [".gitignore", "docs/guide.md", "scripts/run.sh"] {
            assert!(
                graph
                    .nodes
                    .iter()
                    .any(|node| node.label == "File" && node.fqn == kept),
                "the kept {kept} File FQN must remain in the graph: {:?}",
                graph.nodes
            );
        }

        let _ = std::fs::remove_dir_all(&repo.root);
    }
}
