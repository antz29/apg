//! The ingest → cleanup → DB-build pipeline: `run_pipeline_impl` (one
//! full-store assembly, fact recording, and the one full bulk load).
//!
//! A rebuilding scan's full bulk load runs on the worktree's live session's
//! single connection (`rebuild-scan`); the client assembles the graph and
//! writes the parquet files, and opens no lbug handle. A first scan, a
//! close-and-rebuild (a held `RebuildGuard`) and the hermetic fixture entry run
//! the in-process full-load reference instead.
//!
//! A cohesive single-responsibility module: the ingested graph, the recorded
//! facts, and the derived `db.lbug` database.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use lbug::{Connection, Database, SystemConfig};

use crate::classify::gitignore::Gitignore;
use crate::cleanup::{CleanupOptions, cleanup};
use crate::logging::Log;
use crate::progress::Progress;
use crate::scan::temp_dir;
use crate::{cache, classify, incremental, ingest, load, schema, session, timing};

/// The pipeline's one full-store-assembly entry point: `ingest_with_reuse` over
/// the emitted `records`, the stored reuse plan and the deferred spec/plan
/// `tail`, followed by the one full bulk load. `stamps` — the valid
/// implementation-phase stamp evidence — lands in every `IngestOptions` this
/// body builds, so the `PlanPhase.completion` verdict is projected on every
/// scan. Crate-visible so `cmd_scan` can pass a tail through this body.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pipeline_impl(
    records: impl IntoIterator<Item = schema::Record>,
    blacklist: &[String],
    path_excludes: &[String],
    language: &str,
    config: Option<&classify::ApgConfig>,
    input: Option<&incremental::PipelineInput>,
    base: Option<&Path>,
    log: &mut Log,
    progress: Option<&mut Progress<'_>>,
    db_config: Option<SystemConfig>,
    tail: Option<ingest::TailProvider<'_>>,
    stamps: Option<&BTreeMap<u32, String>>,
) -> anyhow::Result<timing::PipelineTimings> {
    // This function owns two reported phases. Ingest-assembly covers the
    // full-store assembly, cleanup, and the fact-store recording from entry to
    // the DB load below; db-load covers that load
    // (parquet/Database::new/create_schema/copy_from).
    let assembly_start = std::time::Instant::now();
    // Build the config `ignore` matcher ONCE from the list this function already
    // receives; an absent config or an empty list passes `None`, so a no-ignore
    // scan parses nothing.
    let ignore = config
        .filter(|cfg| !cfg.ignore.is_empty())
        .map(|cfg| Gitignore::parse(&cfg.ignore));
    let (mut graph, report) = {
        // The stored reuse plan's cached facts are spliced into the SAME
        // in-memory graph, so the assembly is the full fact-merged graph.
        let reuse_holder;
        let reuse = match input.and_then(|i| i.reuse.as_ref()) {
            Some(plan) => {
                reuse_holder = cache::FactStore::at(plan.store_root.clone()).load();
                Some(plan.reuse(&reuse_holder))
            }
            None => None,
        };
        let opts = ingest::IngestOptions {
            blacklist,
            language,
            config,
            base,
            ignore: ignore.as_ref(),
            stamps,
        };
        ingest::ingest_with_reuse(records, &opts, reuse.as_ref(), progress, tail)?
    };
    log.ln(&format!("Skipped {} blacklisted messages", report.skipped));
    if report.shadowed_modules > 0 {
        log.ln(&format!(
            "{} module(s) shadowed by a type of the same name (package/type collision; type wins)",
            report.shadowed_modules
        ));
    }
    if report.shadowed_functions > 0 {
        log.ln(&format!(
            "{} function(s) shadowed by a struct of the same FQN (struct wins)",
            report.shadowed_functions
        ));
    }
    for diagnostic in &report.diagnostics {
        log.ln(diagnostic);
    }

    let cleanup_report = cleanup(
        &mut graph,
        &CleanupOptions {
            user_excludes: path_excludes.to_vec(),
            language: language.to_string(),
            universe: BTreeSet::new(),
        },
    );
    log.ln(&format!(
        "cleanup: removed {} nodes, {} contains, {} calls, {} uses, {} unresolved calls, {} unresolved uses, {} span violations",
        cleanup_report.nodes_removed,
        cleanup_report.contains_removed,
        cleanup_report.calls_removed,
        cleanup_report.uses_removed,
        cleanup_report.unresolved_calls_removed,
        cleanup_report.unresolved_uses_removed,
        cleanup_report.span_violations_removed,
    ));

    // Record the just-assembled graph back into the shared
    // content-addressed store (manifest, scan record, per-file fact units, the
    // portable dep/signature/overload indexes). Recording is a best-effort
    // cache write — a failure downgrades the next scan to a full scan, never
    // the current graph.
    if let Some(input) = input
        && let Some(store_root) = &input.store_root
    {
        // `record` replaces each emitted language's fact set wholesale in its
        // one transaction from the complete graph — the scan driver calls it
        // alone and never a separate replacement transaction.
        match incremental::record(
            store_root,
            &input.cache_key,
            &input.scan_root,
            &graph,
            &input.manifest,
            &input.sha,
            &input.targets_rel,
            false,
        ) {
            Ok(()) => log.ln("[scan] content-addressed facts recorded"),
            Err(err) if crate::cache::store::is_contention(&err) => return Err(err),
            Err(e) => log.ln(&format!("[scan] fact recording skipped: {e:#}")),
        }
    }

    // Ingest-assembly ends here; the full DB load below is the db-load phase.
    let ingest_assembly = assembly_start.elapsed();
    let db_start = std::time::Instant::now();

    // `run_pipeline_impl` runs from inside `<apg_root>/.trans` (both `cmd_scan` and
    // the hermetic test harness chdir there), so the previous/next artifact is
    // `<apg_root>/.trans/db.lbug` (SPEC §6).
    let apg_root = std::env::current_dir()
        .ok()
        .and_then(|cwd| cwd.parent().map(Path::to_path_buf));

    // A scan REPLACES `db.lbug`: the blocking worktree lock is taken for its
    // previous-database read and the whole rebuild, so an in-flight durable
    // write closes first and a later reader, write, scan or merge waits for the
    // rebuild (the acquire waits, never `EAGAIN`). `cmd_scan` already holds this
    // lock across the scan and the acquire is reentrant within the process; the
    // hermetic harness, which calls the pipeline directly, takes it here. The
    // previous-database facts themselves are read read-only.
    let _lock = apg_root
        .as_deref()
        .map(crate::artifacts::acquire_spec_lock)
        .transpose()?;

    // Crash recovery: a previous database carrying pending state — a dirty row
    // or a pending-removal identity, which
    // `artifacts::db::db_has_pending_state` answers from a fail-closed read-only
    // open — is ahead of the last durable state. The derived index — `db.lbug`
    // with its `.wal`/`.shm` sidecars, the one artifact — is discarded inside
    // the full load (by the session's `rebuild-scan` `full`, or by the in-process
    // `discard_derived_index(".")` below) and rebuilt from the assembled graph
    // (`apg/layers/**` + the scanned code).
    let pending_state = apg_root
        .as_deref()
        .is_some_and(crate::artifacts::db::db_has_pending_state);
    if pending_state {
        log.ln(
            "[load] database carries pending state (a database left pending by the retired save model) — discarding it and rebuilding db.lbug from apg/layers/**",
        );
    }

    // ---- DB load -----------------------------------------------------------
    //
    // The session's held single connection performs a rebuilding scan's full
    // load (`rebuild-scan`): it discards the derived index and rebuilds from
    // the client-written parquet `load_dir` — and the session swaps its own
    // handle at publish. The client assembles the graph, writes the parquet
    // files, and opens no lbug handle.
    //
    // A hermetic fixture entry (its own in-process engine config `db_config`), a
    // first scan (no database for a session to serve yet), and a close-and-
    // rebuild (a held `RebuildGuard` whose session is drained and closed —
    // `--force`, merge, sync) run the in-process reference instead.
    let session_client = match apg_root.as_deref() {
        Some(root)
            if db_config.is_none()
                && !session::rebuild_guard_held(root)
                && root.join(crate::specs::TRANS).join("db.lbug").exists() =>
        {
            Some(session::Session::open(root)?)
        }
        _ => None,
    };

    // The ordinary scan summary: the work of THIS run.
    log.ln(&format!(
        "graph (full load): {} nodes, {} contain edges, {} calls edges, {} uses edges, {} unresolved calls, {} unresolved uses",
        graph.nodes.len(),
        graph.contains.len(),
        graph.calls.len(),
        graph.uses.len(),
        graph.unresolved_calls.len(),
        graph.unresolved_uses.len(),
    ));

    let dir = temp_dir();
    std::fs::create_dir_all(&dir).unwrap();
    log.ln("[load] writing parquet load files...");
    load::build_load_files(&graph, &dir).unwrap();
    log.ln("[load] parquet files written");

    if let Some(client) = session_client.as_ref() {
        // The session's `copy_from` resolves the load directory against the
        // session process's cwd, so the client sends the absolute path.
        let load_dir = match std::fs::canonicalize(&dir) {
            Ok(path) => path,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(err.into());
            }
        };
        let request = rebuild_scan_request(serde_json::json!({
            "mode": "full",
            "load_dir": load_dir.to_string_lossy(),
        }));
        let result = client.request(&request);
        let _ = std::fs::remove_dir_all(&dir);
        // A failed full load fails the scan with the session's message
        // (including a direct lock-order refusal the caller's fence retries).
        result?;
        log.ln("[load] db.lbug rebuilt on the session's held connection");
    } else {
        // cwd is `.trans`, so the derived index lives at "."; discard the
        // index and its sidecars (a leftover `db.lbug.wal` makes
        // `Database::new` panic) before rebuilding.
        session::discard_derived_index(Path::new("."));
        if std::path::Path::new("db.lbug").exists() {
            panic!(
                "db.lbug still exists (a previous run is still holding it?) — kill any stray apg/java processes and retry"
            );
        }
        log.ln("[load] Database::new...");
        let db = Database::new("db.lbug", db_config.unwrap_or_default()).unwrap();
        log.ln("[load] Database::new done");
        let conn = Connection::new(&db).unwrap();
        log.ln("[load] create_schema...");
        load::create_schema(&conn).unwrap();
        log.ln("[load] schema created");
        log.ln("[load] copy_from...");
        load::copy_from(&conn, &dir).unwrap();
        log.ln("[load] copy_from done");

        log.ln("[load] dropping db...");
        drop(conn);
        drop(db);
        log.ln("[load] db dropped");
        let _ = std::fs::remove_dir_all(&dir);
        log.ln("[load] temp dir removed");
    }
    Ok(timing::PipelineTimings {
        ingest_assembly,
        db_load: db_start.elapsed(),
    })
}

/// One `rebuild-scan` session request carrying its mode object; always
/// non-durable (the session drains its pending writes itself before rebuilding).
fn rebuild_scan_request(args: serde_json::Value) -> session::protocol::Request {
    session::protocol::Request {
        operation: "rebuild-scan".to_string(),
        args,
        caller: serde_json::Value::Null,
        durable: false,
    }
}
