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

use std::collections::BTreeSet;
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
/// rather than the fast/incremental reuse path — the second independent scan
/// path this test compares against.
fn scan(repo: &Repo, force: bool) {
    let _ = scan_capturing(repo, force);
}

/// [`scan`] returning the child's captured stderr — the run log's stderr mirror
/// — so a caller can assert which scan path the binary took (`[scan]
/// incremental:` vs `[scan] warm cache:`).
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

/// Deletes the fixture's derived database (and its `.wal`/`.shm` sidecars) so
/// the next scan cannot take the unchanged-tree fast path — it instead runs the
/// one full-store assembly from the shared fact store's recorded scan row,
/// spawning no frontend.
fn discard_db(repo: &Repo) {
    let db = db_path(repo);
    for suffix in ["", ".wal", ".shm"] {
        let mut path = db.as_os_str().to_owned();
        path.push(suffix);
        let _ = std::fs::remove_file(path);
    }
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

/// Asserts a `--force` scan spawned exactly the installed frontends whose
/// language has a present file in the fixture (`present_files` — the fixture's
/// present tracked paths): under the per-language spawn rule a forced scan
/// spawns only the present-file languages, never the whole installed set, and
/// runs each spawned language exactly once. Returns that expected spawned list
/// in the installed `Languages:` order.
fn assert_every_installed_frontend_ran(log: &str, present_files: &[&str]) -> Vec<String> {
    let declared = declared_languages(log);
    assert!(
        !declared.is_empty(),
        "the scan log must name the installed frontends"
    );
    let present_rel: Vec<String> = present_files.iter().map(|rel| (*rel).to_string()).collect();
    let present = apg::frontends::present_languages(present_rel.iter());
    let expected: Vec<String> = declared
        .iter()
        .filter(|lang| present.contains(apg::frontends::language_bucket(lang)))
        .cloned()
        .collect();
    assert!(
        !expected.is_empty(),
        "the fixture must have at least one present-file language: present_files={present_files:?}, declared={declared:?}"
    );
    let ran = running_frontends(log);
    let expected_set: BTreeSet<_> = expected.iter().cloned().collect();
    let ran_set: BTreeSet<_> = ran.iter().cloned().collect();
    assert_eq!(
        ran_set, expected_set,
        "a forced scan must spawn exactly the present-file language frontends: present_files={present_files:?}, expected={expected:?}, ran={ran:?}"
    );
    assert_eq!(
        ran.len(),
        expected.len(),
        "a forced scan runs each spawned language frontend exactly once: expected={expected:?}, ran={ran:?}"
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
    /// present `infra/main.tf`) scanned twice through an ISOLATED frontends dir
    /// carrying the real bundled `structfrontend` beside a `terraformfrontend`
    /// stub. The `.tf` file makes `terraform` a present-file language, so both
    /// `--force` scans spawn the present-file language set
    /// (`md`/`sh`/`yaml`/`misc`/`terraform`, each exactly once) — the structural
    /// streams served by `structfrontend`, `terraform` by the stub. The stub
    /// first exits zero (an empty, harmless frontend — the clean reference),
    /// then exits non-zero (a failing one). The failing run reports and skips
    /// `terraform`, still writes the same `md`/`sh`/`yaml`/`misc` graph as the
    /// clean reference, and contributes no `terraform` code — so one frontend's
    /// failure degrades the graph instead of aborting or emptying it.
    ///
    /// The stub replaces a real per-language frontend, so the scenario spawns
    /// no language toolchain and runs in the hermetic `scripts/gate.sh --e2e`
    /// selection. Both scans are `--force` true rebuilds.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary); run via cargo test-e2e"]
    fn a_failing_frontend_is_skipped_and_reported_while_the_remaining_languages_still_graph() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let repo = structural_repo("parity-fail");
            // A present `.tf` file makes `terraform` a present-file language,
            // so a `--force` scan spawns it (under the stub) alongside the
            // structural streams.
            repo.write(
                "infra/main.tf",
                "variable \"name\" {\n  default = \"demo\"\n}\n",
            );
            repo.commit_all("present terraform source");

            // The isolated frontends dir: the real bundled structural scanner
            // (serving `md`/`sh`/`yaml`/`misc` on this fixture) plus a
            // `terraformfrontend` stub standing in for a per-language frontend.
            // Terraform probes no tool at scan time, and the stub's exit code is
            // the only difference between the clean and failing runs.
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
            let write_stub = |body: &str| {
                std::fs::write(&stub, body).unwrap();
                std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            let scan = || {
                common::ApgCommand::new(&["scan", ".", "--force"])
                    .cwd(&repo.root)
                    .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                    .output()
            };
            let present_files = [
                "docs/guide.md",
                "config/app.yaml",
                "scripts/run.sh",
                "infra/main.tf",
                ".gitignore",
            ];
            let read_log = || {
                std::fs::read_to_string(log_path(&repo))
                    .unwrap_or_else(|e| panic!("read scan log {}: {e}", log_path(&repo).display()))
            };
            let assert_spawned_present_file_set = |log: &str| {
                let expected = assert_every_installed_frontend_ran(log, &present_files);
                let mut expected_sorted = expected.clone();
                expected_sorted.sort();
                assert_eq!(
                    expected_sorted,
                    vec![
                        "md".to_string(),
                        "misc".to_string(),
                        "sh".to_string(),
                        "terraform".to_string(),
                        "yaml".to_string()
                    ],
                    "a forced scan must spawn the present-file language set md/sh/yaml/misc/terraform"
                );
                expected
            };

            // Clean reference: the stub exits zero and claims nothing, so the
            // scan succeeds and graphs the structural fixture only.
            write_stub("#!/bin/sh\nexit 0\n");
            let clean_out = scan();
            assert!(
                clean_out.status.success(),
                "the clean reference scan (a successful, empty terraform stub) must succeed: {}",
                String::from_utf8_lossy(&clean_out.stderr)
            );
            let clean_log = read_log();
            assert_spawned_present_file_set(&clean_log);
            let clean = snapshot(&repo);
            assert!(
                !clean.nodes.is_empty(),
                "the clean reference must graph the structural fixture; got {:?}",
                clean.nodes
            );
            assert!(
                !has_language_symbols(&clean, "terraform"),
                "the empty terraform stub claims no code; got {:?}",
                clean.nodes
            );

            // Failing run: the stub is installed and executable but exits
            // non-zero, so the pool reports and skips the language.
            write_stub(
                "#!/bin/sh\necho 'deliberate parity-fail: terraform frontend exits non-zero' >&2\nexit 7\n",
            );
            let out = scan();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let log = read_log();
            assert_spawned_present_file_set(&log);

            // The failure is reported and skipped: the log's skip line names it.
            assert!(
                log.contains("terraform frontend failed; skipping this language"),
                "the run log must report the failing language as skipped:\n{log}"
            );
            // The pipeline still ran to completion past the failure (it removed
            // its spool dir) — a skip, not an abort.
            assert!(
                log.contains("[scan] spool temp dir removed"),
                "the scan must run to completion past a failed frontend:\n{log}"
            );

            // The remaining streams still graph the partial `db.lbug`.
            let degraded = snapshot(&repo);
            assert!(
                !degraded.nodes.is_empty(),
                "the partial graph must still hold the remaining streams' nodes; got {:?}",
                degraded.nodes
            );
            for lang in ["md", "sh", "yaml"] {
                assert!(
                    has_language_symbols(&degraded, lang),
                    "the `{lang}` stream must still graph despite the failed frontend; nodes={:?}",
                    degraded.nodes
                );
            }
            assert!(
                degraded
                    .nodes
                    .iter()
                    .any(|node| node.label == "Struct" && node.fqn.contains("scripts/run.sh")),
                "the `.sh` function must graph in the partial graph; got {:?}",
                degraded.nodes
            );
            assert!(
                degraded.edges.iter().any(|edge| edge.kind == "Contains"),
                "the partial graph must still hold containment edges"
            );
            // The failure leaves every other stream's graph untouched: the
            // degraded graph equals the clean reference exactly.
            assert_eq!(
                degraded.first_difference(&clean),
                None,
                "a failed `terraform` frontend must not perturb the remaining streams' graph"
            );
            assert!(degraded.matches(&clean));
            // The failed language contributes no code of its own.
            assert!(
                !has_language_symbols(&degraded, "terraform"),
                "the failed `terraform` language must contribute no code; got {:?}",
                degraded.nodes
            );

            // The failure is surfaced to the caller after the partial graph is
            // written: the scan reports the failed language rather than
            // pretending the run was whole.
            assert!(
                !out.status.success(),
                "a failed frontend must surface as a scan failure (partial graph written)"
            );
            assert!(
                stderr.contains("partial graph written") && stderr.contains("terraform"),
                "the failure report must name the failed language and the partial graph:\n{stderr}"
            );

            eprintln!(
                "failing-frontend skip: terraform reported and skipped; {} nodes / {} edges still graphed from md/sh/yaml/misc, matching the clean reference exactly",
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
    /// through three independent scan paths, each spawning only the frontends
    /// its per-language selection names:
    ///
    /// (a) a **cold/full** scan of the fixture — no previous database, so the
    ///     scan spawns the present-file languages `md/sh/yaml/misc`: the
    ///     `.gitignore` written and committed by `Repo::new` is `misc`-claimed,
    ///     beside `docs/guide.md` (`md`), `scripts/run.sh` (`sh`) and
    ///     `config/app.yaml` (`yaml`),
    /// (b) a post-edit **incremental** scan — the shell file is rewritten (a
    ///     comment line) with every graph identity preserved, and a normal
    ///     `apg scan` runs the one full-store assembly; the committed
    ///     shell-only edit spawns only the `sh` frontend (the `sh` frontend
    ///     self-walks and re-emits its whole stream),
    /// (c) a **warm** scan of the unchanged final tree — the local derived
    ///     database is discarded first so the unchanged-tree fast path cannot
    ///     answer; the shared fact store's complete row drives the one
    ///     full-store assembly (its reuse plan replayed), spawning no frontend,
    ///     and the reference is a `--force` full rebuild of the same final tree,
    ///     which likewise spawns the present-file languages `md/sh/yaml/misc`.
    /// Every path runs the one full-store assembly and the one full bulk load;
    /// only the frontend spawn selection differs. The forced rebuild runs before
    /// the warm arm because it records the complete scaffold row the warm probe
    /// reads; execution order is not the path's identity — each arm is selected
    /// by the binary, and the assertions below prove which path each one took.
    ///
    /// Every path must assemble the identical code graph under phase 2's oracle
    /// (`matches`, no first difference), and the durable Component / its
    /// `implemented-by` claim / the planned placeholder must be identical on
    /// every path: no path may duplicate, drop or rename an authored/planned
    /// row, the claim must resolve to the real scanned FQN, and the placeholder
    /// must stay `status: planned` with no code location (never a real code
    /// row) — proving the scanned universe and the spec/plan layer are
    /// graph-neutral on the full, incremental and warm paths alike.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo scanned by the candidate binary, db.lbug + redb fact store); run via cargo test-e2e"]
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

        // (a) Cold/full scan: no previous database, so the scan takes the full
        //     path and spawns the present-file languages md/sh/yaml/misc.
        let full_stderr = scan_capturing(&repo, false);
        let full = snapshot(&repo);
        let full_authored = authored_rows(&db_path(&repo));
        assert!(
            !full_stderr.contains("[scan] warm cache"),
            "the first scan must not take the warm path: {full_stderr}"
        );
        assert!(
            !full_stderr.contains("[scan] incremental:"),
            "the first scan must be a full scan, not an incremental one: {full_stderr}"
        );

        // The fixture really graphs the shell function the spec claims, and the
        // planned placeholder is present in the graph.
        assert!(
            full.nodes
                .iter()
                .any(|node| node.label == "Struct" && node.fqn == SCANNED_FQN),
            "the `.sh` function `{SCANNED_FQN}` must graph as a Struct; got {:?}",
            full.nodes
        );
        assert!(
            full.nodes
                .iter()
                .any(|node| node.label == "Struct" && node.fqn == PLANNED_FQN),
            "the planned placeholder `{PLANNED_FQN}` must graph as a Struct; got {:?}",
            full.nodes
        );

        // (b) Post-edit incremental: rewrite the shell file's bytes while keeping
        //     every graph identity (the `greet` function, its file and
        //     containment all survive); the one full-store assembly runs over the
        //     emitted stream and the store's cached facts. A comment line changes
        //     the blob/oid but no FQN or edge.
        repo.write(
            "scripts/run.sh",
            "#!/bin/sh\n\n# greeting entry point\ngreet() {\n  echo hello\n}\n\ngreet\n",
        );
        repo.commit_all("comment-only structural edit");
        let incremental_stderr = scan_capturing(&repo, false);
        let incremental = snapshot(&repo);
        let incremental_authored = authored_rows(&db_path(&repo));
        assert!(
            incremental_stderr.contains("[scan] incremental:"),
            "the post-edit scan must log the incremental scan counts: {incremental_stderr}"
        );

        // (c) Reference: a forced full rebuild of the same final tree. Run it
        //     before the warm arm: a forced scan records a COMPLETE row (every
        //     language's scaffolding under the final file-set digest), which the
        //     warm probe below reads.
        scan(&repo, true);
        let forced = snapshot(&repo);
        let forced_authored = authored_rows(&db_path(&repo));

        // (d) Warm scan of the unchanged final tree: discard the local derived
        //     database so the fast path cannot answer; the shared store's
        //     complete row for this tree drives the one full-store assembly
        //     (reuse plan replayed, no frontend spawned) with the same deferred
        //     tail as every other path.
        discard_db(&repo);
        let warm_stderr = scan_capturing(&repo, false);
        let warm = snapshot(&repo);
        let warm_authored = authored_rows(&db_path(&repo));
        assert!(
            warm_stderr.contains("[scan] warm cache"),
            "the unchanged-tree scan must take the warm path: {warm_stderr}"
        );
        assert!(
            !warm_stderr.contains("[scan] running"),
            "the warm scan must spawn no frontend: {warm_stderr}"
        );

        // One code graph on every path.
        for (name, graph) in [
            ("full", &full),
            ("incremental", &incremental),
            ("warm", &warm),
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
            ("full", &full_authored),
            ("incremental", &incremental_authored),
            ("warm", &warm_authored),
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
            full_authored, forced_authored,
            "the full path must be authored/planned-row-neutral against the reference"
        );
        assert_eq!(
            incremental_authored, forced_authored,
            "the incremental path must be authored/planned-row-neutral against the reference"
        );
        assert_eq!(
            warm_authored, forced_authored,
            "the warm path must be authored/planned-row-neutral against the reference"
        );

        eprintln!(
            "spec/plan neutrality: full {} nodes / {} edges, incremental {} / {}, warm {} / {}, \
             forced {} / {} — identical graphs; implemented-by {SCANNED_FQN} and planned {PLANNED_FQN} \
             carry on every path",
            full.nodes.len(),
            full.edges.len(),
            incremental.nodes.len(),
            incremental.edges.len(),
            warm.nodes.len(),
            warm.edges.len(),
            forced.nodes.len(),
            forced.edges.len(),
        );

        let _ = std::fs::remove_dir_all(&repo.root);
    }
}
