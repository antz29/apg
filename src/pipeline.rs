//! The ingest → cleanup → DB-build pipeline: `run_pipeline` (assembly, fact
//! recording, and the DB-build dispatch) plus the splice dispatch.
//!
//! A rebuilding scan's database work (the splice seed/apply/publish or the full
//! load) runs on the worktree's live session's single connection
//! (`rebuild-scan`); the client assembles the graph, writes the parquet files
//! and computes the delta, and opens no lbug handle. A first scan, a
//! close-and-rebuild (a held `RebuildGuard`) and the hermetic fixture entry run
//! the in-process full-load/splice reference instead.
//!
//! A cohesive single-responsibility module: the ingested graph, the recorded
//! facts, and the derived `db.lbug` database.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use lbug::{Connection, Database, SystemConfig};

use crate::classify::gitignore::Gitignore;
use crate::cleanup::{CleanupOptions, cleanup};
use crate::logging::Log;
use crate::progress::Progress;
use crate::scan::temp_dir;
use crate::{cache, classify, graph, incremental, ingest, load, schema, session, splice, timing};

/// Whether a delta scan's re-emitted file scope covers the whole base, so the
/// splice would apply its delta graph as row DML for (nearly) every file and
/// the existing full-load fallback is cheaper.
///
/// `scope` is the effective re-emission scope (the prepared target set unioned
/// with every `File` node the delta graph carries) and `base_file_count` is the
/// previous database's file count. A non-empty scope at least as large as the
/// base takes the full load; a smaller scope splices. Pure over its two inputs
/// — no files, git or database.
pub(crate) fn whole_base_scope_takes_full_load(
    scope: &BTreeSet<String>,
    base_file_count: usize,
) -> bool {
    !scope.is_empty() && scope.len() >= base_file_count
}

/// Consumes the merged scanner JSONL stream, ingests it, and builds the derived
/// `db.lbug` database (SPEC §6) — a rebuilding scan's splice or full load runs
/// on the worktree's live session's single connection, the in-process reference
/// serving a first scan, a close-and-rebuild and the hermetic fixture entry.
///
/// `input` carries the incremental state when the scan is incremental: the
/// cached fact units to splice into the assembly and the store to record the
/// completed scan back into. `None` on the full path (and for the hermetic test
/// harness), where assembly is spool-only.
///
/// `progress` streams one symbol per admitted code node through the whole
/// assembly (the spool and, on the incremental path, the cached-fact splice);
/// the caller supplies the emitter, or `None` for a silent assembly.
///
/// Production always opens the derived database at the engine default (see
/// [`run_pipeline_with`]); an in-process caller that needs a different
/// `SystemConfig` calls that entry point directly.
///
/// `stamps` is the valid implementation-phase stamp evidence the ingest's
/// `PlanPhase.completion` projection derives its verdict over — the verdict is
/// derived from the phase's non-empty task set, every task `done` or
/// `cancelled`, this current `review:implementation-phase-<n>` stamp and zero
/// open Feedback reviewing the phase or its tasks; `None` — a caller with none
/// — stamps no phase complete.
///
/// Returns the recorded phase timings, except when the shared fact store is
/// held by another writer: that named contention error is propagated so the
/// scan exits non-zero instead of silently skipping the record.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pipeline(
    records: impl IntoIterator<Item = schema::Record>,
    blacklist: &[String],
    path_excludes: &[String],
    language: &str,
    config: Option<&classify::ApgConfig>,
    input: Option<&incremental::PipelineInput>,
    base: Option<&Path>,
    log: &mut Log,
    progress: Option<&mut Progress<'_>>,
    stamps: Option<&BTreeMap<u32, String>>,
) -> anyhow::Result<timing::PipelineTimings> {
    run_pipeline_with(
        records,
        blacklist,
        path_excludes,
        language,
        config,
        input,
        base,
        log,
        progress,
        None,
        stamps,
    )
}

/// [`run_pipeline`] with the derived database's engine config supplied by the
/// caller. `db_config` is applied at the full load's read-write
/// `Database::new("db.lbug", …)`; `None` is exactly `SystemConfig::default()`,
/// the engine default every production scan opens with. `stamps` is forwarded
/// to [`run_pipeline_impl`] unchanged.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pipeline_with(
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
    stamps: Option<&BTreeMap<u32, String>>,
) -> anyhow::Result<timing::PipelineTimings> {
    run_pipeline_impl(
        records,
        blacklist,
        path_excludes,
        language,
        config,
        input,
        base,
        log,
        progress,
        db_config,
        None,
        stamps,
    )
}

/// The pipeline body shared by [`run_pipeline`] and [`run_pipeline_with`]: the
/// full-scan and delta ingest calls carry the deferred spec/plan `tail`, while
/// the warm-reuse path has no tail variant and replays its cached facts
/// unchanged. `stamps` — the valid implementation-phase stamp evidence — lands
/// in every `IngestOptions` this body builds, so the warm, delta and full ingest
/// paths all project the same `PlanPhase.completion` verdict. Crate-visible so
/// `cmd_scan` can pass a tail through the same body;
/// [`run_pipeline`] and [`run_pipeline_with`] forward their caller's stamp
/// evidence and pass `None` for the tail.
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
    // This function owns two reported phases. Ingest-assembly
    // covers the ingestor passes, cleanup, and the fact-store recording from
    // entry to the DB dispatch below; db-load covers that dispatch (splice OR
    // parquet/Database::new/create_schema/copy_from).
    let assembly_start = std::time::Instant::now();
    // The assembly dispatch: `warm` is the cached-fact splice,
    // `delta` the target-only delta graph, and everything else the full scan.
    let warm = input.is_some_and(|i| i.warm);
    let delta = !warm && input.is_some_and(|i| i.reuse.is_some());
    // Build the config `ignore` matcher ONCE from the list this function already
    // receives; an absent config or an empty list passes `None`, so a no-ignore
    // scan parses nothing. Both ingest-assembly option sets below borrow it.
    let ignore = config
        .filter(|cfg| !cfg.ignore.is_empty())
        .map(|cfg| Gitignore::parse(&cfg.ignore));
    // The incremental path's target-only spool, materialised here ONCE. It
    // survives the whole function because the full re-assembly fallback
    // replays it; the delta ingest only borrows it.
    let mut delta_spool: Vec<schema::Record> = Vec::new();
    // The authored spec/plan tail batch the delta ingest consumes, captured so
    // the full-load fallback can apply the SAME records: `ingest_with_reuse`
    // has no tail variant, so without this the fallback would publish a graph
    // missing every authored row the delta tail resolved. It stays empty when
    // no tail is passed or no delta ingest runs.
    let captured_tail: Rc<RefCell<Option<Vec<schema::Record>>>> = Rc::new(RefCell::new(None));
    let (mut graph, report) = {
        // Stream the scanner JSONL straight into the ingestor. On the WARM path
        // the target-only spool is ingested here and the unaffected files'
        // cached fact units are spliced into the SAME in-memory graph
        // The incremental path must NOT splice: the
        // unaffected facts stay in the seed `db.lbug` and land as splice DML.
        let reuse_holder;
        let reuse = match input.and_then(|i| i.reuse.as_ref()).filter(|_| warm) {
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
        if warm {
            ingest::ingest_with_reuse(records, &opts, reuse.as_ref(), progress)
        } else if delta {
            delta_spool = records.into_iter().collect();
            // Re-emit the captured Agent roster: the agent frontend is skipped
            // for an unchanged `.opencode/agents/`, so without these records the
            // universe-aware cleanup below prunes every Task→Agent `AssignedTo`
            // row (the far endpoint is absent), the assembled authored digest
            // stops matching the seed's own, and `seed_checked` refuses with
            // `UnrepresentedAuthored` on every incremental scan. The tree-side
            // digest re-emits the same roster (`splice::seed`'s record stream).
            //
            // Only when the target set is NON-empty: a zero-target incremental
            // scan runs every frontend unfiltered (an empty target list means
            // "no filter"), so the agent frontend already emits the full roster
            // itself and is each Agent identity's one source. Re-emitting it
            // here would stream those identities twice; the ingestor admits a
            // same-source repeat once (dropping it), so the double-feed is
            // redundant, and the roster keeps a single emitter.
            //
            // Carry only the UNCHANGED definitions: the agent frontend re-emits
            // a CHANGED definition into the target spool, where it is already
            // that FQN's one source (a stale repeat from the same definition
            // path is withheld so it cannot be the record admitted first), and
            // emits nothing for a DELETED one (a stale record would resurrect a
            // ghost Agent the splice's disappear-by-path removal cannot
            // detach). Both cases are in `targets_rel`.
            if let Some(input) = input
                && !input.targets_rel.is_empty()
                && let Some(previous) = input.previous.as_ref()
            {
                delta_spool.extend(
                    previous
                        .agents
                        .iter()
                        .filter(|record| match record {
                            schema::Record::Agent { path, .. } => !input.targets_rel.contains(path),
                            _ => true,
                        })
                        .cloned(),
                );
            }
            // Record the batch the delta tail produces so the full-load
            // fallback can re-apply it, then hand the SAME records to the delta
            // ingest unchanged.
            let tail: Option<ingest::TailProvider<'_>> = tail.map(|provider| {
                let captured = Rc::clone(&captured_tail);
                Box::new(
                    move |universe: &ingest::ScannedUniverse| -> anyhow::Result<Vec<schema::Record>> {
                        let records = provider(universe)?;
                        *captured.borrow_mut() = Some(records.clone());
                        Ok(records)
                    },
                ) as ingest::TailProvider<'_>
            });
            ingest::ingest_delta_with_tail(
                delta_spool.iter().cloned(),
                &opts,
                input.and_then(|i| i.previous.as_ref()),
                progress,
                tail,
            )?
        } else {
            ingest::ingest_with_tail(records, &opts, progress, tail)?
        }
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

    // The delta graph carries only the target files' nodes, so its cleanup must
    // recognise the far endpoints that still live in the seed `db.lbug` —
    // `previous.scanned` ∪ `previous.planned`. The warm and
    // full paths' graphs are not delta-shaped, so they keep the empty universe.
    let universe: BTreeSet<String> = if delta {
        input
            .and_then(|i| i.previous.as_ref())
            .map(|previous| previous.scanned.union(&previous.planned).cloned().collect())
            .unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    let cleanup_report = cleanup(
        &mut graph,
        &CleanupOptions {
            user_excludes: path_excludes.to_vec(),
            language: language.to_string(),
            universe,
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

    // The effective re-emission scope on the delta path: the prepared target set
    // (changed ∪ cascade ∪ removed) kept only for the languages the
    // per-language spawn verdict (`should_spawn_language` — the SAME verdict that
    // drove the frontend spawns and `skipped_langs`) spawns, UNION every file
    // the delta graph carries (each spawned language's emitted File scope).
    // The frontends self-walk, so a spawned language emits its WHOLE stream —
    // every one of its files, not just the changed targets — and the splice and
    // the fact record must apply/overwrite all of them (an unchanged caller's
    // cross-file resolution and an FQN collision re-render are fresh facts). A
    // skipped language emits nothing, so its files stay out of the scope and its
    // seed rows/units survive untouched. `language` is the joined
    // installed-language set; the comparison goes through `language_bucket` so a
    // `js` scan id and a `ts` target name the same language. `None` on the
    // warm/full paths, which keep their own target semantics.
    let effective_targets: Option<BTreeSet<String>> = if delta {
        let targets = input.map(|i| i.targets_rel.clone()).unwrap_or_default();
        let target_languages = crate::frontends::changed_languages(&targets);
        let spawned: BTreeSet<&str> = language
            .split(',')
            .filter(|lang| {
                !lang.is_empty()
                    && crate::frontends::should_spawn_language(lang, &target_languages, warm)
            })
            .map(crate::frontends::language_bucket)
            .collect();
        let in_scope = |path: &str| {
            spawned.contains(crate::frontends::language_bucket(incremental::language_of(
                path,
            )))
        };
        let mut scope: BTreeSet<String> = targets.into_iter().filter(|rel| in_scope(rel)).collect();
        for (fqn, node) in &graph.nodes {
            if node.kind == graph::NodeKind::File {
                scope.insert(fqn.clone());
            }
        }
        Some(scope)
    } else {
        None
    };

    // Record the just-assembled graph back into the shared
    // content-addressed store (manifest, scan record, per-file fact units, the
    // portable dep/signature/overload indexes). Recording is a best-effort
    // cache write — a failure downgrades the next scan to a full scan, never
    // the current graph.
    if let Some(input) = input
        && let Some(store_root) = &input.store_root
    {
        // A full scan (`warm == false`, not delta, empty effective target set)
        // holds the complete scaffolding, so it REPLACES each language's record
        // immediately before `record` observes it — `record`'s full-scan
        // `is_none()` guard then keeps the fresh row. The warm path ran no
        // frontend and must not persist its replay, and the delta path (even
        // with `effective_targets == Some(∅)`) is a delta merge, so neither
        // replaces here.
        let record_targets = match effective_targets.as_ref() {
            Some(scope) if !scope.is_empty() => scope,
            _ => &input.targets_rel,
        };
        if !warm
            && !delta
            && record_targets.is_empty()
            && let Err(e) = incremental::replace_scaffolding(
                store_root,
                &input.cache_key,
                &input.scan_root,
                &graph,
                &input.manifest,
            )
        {
            // A failed replacement never commits, so recording on top of it
            // would hand the next scan a poisoned baseline: skip the whole
            // recording (contention still propagates), falling the next scan
            // back to a full scan.
            if crate::cache::store::is_contention(&e) {
                return Err(e);
            }
            log.ln(&format!(
                "[scan] scaffolding replacement skipped: {e:#} — facts not recorded"
            ));
        } else {
            match incremental::record(
                store_root,
                &input.cache_key,
                &input.scan_root,
                &graph,
                &input.manifest,
                &input.sha,
                // The SAME effective re-emission scope that drove the splice,
                // threaded through — never re-derived. Empty on a full scan, so
                // `record` keeps its full-scan behaviour; `delta` picks the arm.
                record_targets,
                delta,
            ) {
                Ok(()) => log.ln("[scan] content-addressed facts recorded"),
                Err(err) if crate::cache::store::is_contention(&err) => return Err(err),
                Err(e) => log.ln(&format!("[scan] fact recording skipped: {e:#}")),
            }
        }
    }

    // Ingest-assembly ends here; the DB build dispatch below is the db-load
    // phase.
    let ingest_assembly = assembly_start.elapsed();
    let db_start = std::time::Instant::now();

    // `run_pipeline` runs from inside `<apg_root>/.trans` (both `cmd_scan` and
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
    // open — is ahead of the last durable state and must never seed the
    // `db.lbug`-reuse (splice-seed) fast path. The derived index — `db.lbug`
    // with its `.wal`/`.shm` sidecars, the one artifact — is discarded inside
    // the full load (by the session's `rebuild-scan` `full`, or by the in-process
    // `discard_derived_index(".")` below) and the full load rebuilds it from the
    // assembled graph (`apg/layers/**` + the scanned code) rather than seeding
    // the splice from a database ahead of the durable state.
    //
    // Equivalently, this verdict IS the `db.lbug`-reuse (splice-seed) fast path
    // being disabled: `force_full_load` short-circuits the `try_splice_build`
    // reuse branch below (which would otherwise seed the new DB from the
    // previous `db.lbug` via `input.reuse`) and the shared discard removes the
    // index plus its `.wal`/`.shm` sidecars, so no stale seed survives to poison
    // the rebuild.
    let pending_state = apg_root
        .as_deref()
        .is_some_and(crate::artifacts::db::db_has_pending_state);
    let force_full_load = pending_state;
    if pending_state {
        // The derived index is discarded inside the full load itself — on the
        // session (`rebuild-scan` `full`, with the old handle dropped) or by
        // the in-process `discard_derived_index(".")` below.
        log.ln(
            "[load] database carries pending state (a database left pending by the retired save model) — discarding it and rebuilding db.lbug from apg/layers/**",
        );
    }

    // ---- DB build dispatch --------------------------------------------------
    //
    // The session's held single connection performs a rebuilding scan's database
    // work (`rebuild-scan`): the splice gates the seed, clones and applies the
    // delta and publishes the copy, while the full load discards the derived
    // index and rebuilds from the client-written parquet `load_dir` — and the
    // session swaps its own handle at publish. The client assembles the graph,
    // writes the parquet files and computes the delta, and opens no lbug handle.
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

    // On the incremental path the previous `db.lbug` already holds every
    // unaffected row, so seed a copy of it, apply the delta as DML
    // (`splice`), and publish the database atomically instead of rebuilding
    // from scratch. The existing full load (remove + create_schema + copy_from)
    // stays the correctness reference and runs whenever the splice is ineligible
    // or fails mid-sequence. `input.reuse` is `Some`
    // exactly on the incremental path (it is `None` on every correctness
    // full-scan fallback), and the effective target scope / `removed_fqns` are
    // the SAME sets that drive the fact record.
    // The whole-base-scope gate: an incremental scan whose re-emitted file scope
    // covers (nearly) the whole base would apply the delta graph as row DML for
    // every file, so the existing full-load fallback below is cheaper. The base
    // file count is the previous database's `File` rows, carried by
    // `input.previous` (`kinds` maps every code FQN to its label's kind).
    let whole_base_scope = delta
        && !force_full_load
        && input.is_some_and(|input| {
            let scope = effective_targets.as_ref().unwrap_or(&input.targets_rel);
            let base_file_count = input.previous.as_ref().map_or(0, |previous| {
                previous
                    .kinds
                    .values()
                    .filter(|kind| kind.as_str() == "file")
                    .count()
            });
            whole_base_scope_takes_full_load(scope, base_file_count)
        });
    if whole_base_scope {
        log.ln(
            "[load] full-load fallback: re-emitted file scope covers the whole base — skipping the splice",
        );
    }
    let mut splice_report: Option<splice::SpliceReport> = None;
    let mut spliced = false;
    if let (Some(input), Some(apg_root)) = (input, apg_root.as_deref())
        && !force_full_load
        && !whole_base_scope
    {
        let targets = effective_targets.as_ref().unwrap_or(&input.targets_rel);
        if let Some(client) = session_client.as_ref() {
            if let Some(delta) = splice_delta_wire(&graph, input, targets, apg_root, log) {
                let request = rebuild_scan_request(serde_json::json!({
                    "mode": "splice",
                    "delta": delta,
                }));
                match client.request(&request) {
                    Ok(responses) => {
                        spliced = true;
                        splice_report = responses
                            .into_iter()
                            .next()
                            .and_then(|response| response.result)
                            .and_then(|value| serde_json::from_value(value).ok());
                        if splice_report.is_none() {
                            // An already-running older session answers the bare
                            // pre-report `ok` shape; log the bare splice line.
                            log.ln(
                                "[load] splice: delta upserted on the session's held connection; full load skipped",
                            );
                        }
                    }
                    Err(err) if is_lock_order_refusal(&err) => return Err(err),
                    Err(err) => {
                        // A splice the session refused or failed is the
                        // fallback signal: re-assemble the full graph and send
                        // the `full` request.
                        log.ln(&format!(
                            "[load] splice: {err} — falling back to the full load"
                        ));
                    }
                }
            }
        } else {
            splice_report = try_splice_build(&graph, input, targets, apg_root, log)?;
            spliced = splice_report.is_some();
        }
    }
    // The graph this run actually loads: the splice branch publishes the seeded
    // copy; a full-load branch loads the assembled `graph`, or — on a delta
    // scan whose splice was declined or failed — the full graph re-assembled
    // from the buffered spool and unchanged-file reuse.
    let mut full_graph: Option<graph::Graph> = None;
    if spliced {
        if let Some(report) = &splice_report {
            log.ln(&format!(
                "[load] splice: {} node(s) upserted, {} deleted, {} rel(s) re-inserted, {} unresolved GC'd, scan row refreshed: {}; database total: {} node(s); full load skipped",
                report.nodes_upserted,
                report.nodes_deleted,
                report.edges_merged,
                report.unresolved_gc,
                report.scan_refreshed,
                report.database_total,
            ));
        }
        // Publish (the publish narrows it to one artifact):
        // the target state flips ONE artifact — the database — atomically, so
        // the assembled full in-memory graph lands as `db.lbug` alone, with
        // no export argument left to carry.
    } else if delta {
        // EVERY full-load branch of the incremental path must
        // load the FULL graph. `graph` is the target-only delta graph above, so
        // re-assemble the full graph from the buffered spool plus the
        // unchanged-file reuse plan — covering both causes: the splice refused
        // or failing (the session's `error` reply, or `try_splice_build`
        // declining) and `force_full_load` short-circuiting the splice entirely.
        log.ln(
            "[load] full-load fallback: re-assembling the full graph (buffered spool + unchanged-file reuse) — the delta graph is never loaded",
        );
        let plan = input
            .and_then(|i| i.reuse.as_ref())
            .expect("an incremental delta scan always carries a reuse plan");
        let holder = cache::FactStore::at(plan.store_root.clone()).load();
        let reuse = plan.reuse(&holder);
        let opts = ingest::IngestOptions {
            blacklist,
            language,
            config,
            base,
            ignore: ignore.as_ref(),
            stamps,
        };
        // The fallback re-assembles the FULL graph, so it must carry the
        // authored spec/plan rows the delta tail produced — the same records a
        // splice applies as DML or a full scan chains after the scanner stream.
        // Applied only here, in the branch mutually exclusive with a successful
        // splice, so nothing double-inserts.
        if let Some(authored) = captured_tail.borrow_mut().take() {
            delta_spool.extend(authored);
        }
        let (mut assembled, assembled_report) =
            ingest::ingest_with_reuse(delta_spool.iter().cloned(), &opts, Some(&reuse), None);
        for diagnostic in &assembled_report.diagnostics {
            log.ln(diagnostic);
        }
        // The ORDINARY cleanup: this is the full graph, not a delta-shaped
        // one, so none of the seed-universe pruning applies.
        cleanup(
            &mut assembled,
            &CleanupOptions {
                user_excludes: path_excludes.to_vec(),
                language: language.to_string(),
                universe: BTreeSet::new(),
            },
        );
        full_graph = Some(assembled);
    }

    // The ordinary scan summary, named by the load path: this is the work of
    // THIS run, distinct from the whole-database total a delta/splice run
    // prints beside its splice counts above. A full-load fallback reports the
    // re-assembled full graph it actually loads, never the delta graph.
    let loaded = full_graph.as_ref().unwrap_or(&graph);
    let load_path = if spliced {
        "delta"
    } else if full_graph.is_some() {
        "full-load fallback"
    } else if warm {
        "warm replay"
    } else {
        "full load"
    };
    log.ln(&format!(
        "graph ({load_path}): {} nodes, {} contain edges, {} calls edges, {} uses edges, {} unresolved calls, {} unresolved uses",
        loaded.nodes.len(),
        loaded.contains.len(),
        loaded.calls.len(),
        loaded.uses.len(),
        loaded.unresolved_calls.len(),
        loaded.unresolved_uses.len(),
    ));

    if !spliced {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        log.ln("[load] writing parquet load files...");
        load::build_load_files(loaded, &dir).unwrap();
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
    }
    Ok(timing::PipelineTimings {
        ingest_assembly,
        db_load: db_start.elapsed(),
    })
}

/// The DB-build dispatch: try to seed the working
/// `db.lbug` from the previous scan and apply the delta as DML, then
/// publish `db.lbug` atomically (`splice::publish`).
///
/// Returns the splice report on success; `Ok(None)` on any ineligibility or
/// mid-sequence failure, in which case the caller runs the existing full load
/// (the correctness reference) and the previous `db.lbug` is left in place.
/// A seed fallback carrying a [`crate::session::LockOrderRefusal`] propagates
/// as `Err` with the direct refusal (no outer context) so the caller's fence
/// can release `specs.lock`, re-ensure the session and retry. This function
/// never panics: a failure is a logged fallback.
///
/// `graph` is the **target-only delta graph** (`ingest::ingest_delta`): the
/// re-emitted target files' units, the ingested `scan_meta`/authored/transient
/// rows, and the cross-cut rels whose far endpoint lives only in the seed. The
/// unaffected code stays in the seed `db.lbug` and lands only as splice DML.
/// `input` carries the removed set; `targets_rel` is the effective delete scope
/// (prepared targets ∪ the delta graph's own emitted files), threaded from
/// `run_pipeline_with` — never re-derived here.
///
/// The seed is EQUIVALENCE-GUARDED: the delta/manifest are
/// shared across worktrees while `db.lbug` is local, so the splice is refused
/// unless this worktree's seed was built from the same tree content the shared
/// [`incremental::Prepared::recorded_content_key`] names — see
/// [`splice::seed_checked`]. A refusal is a full load (the correctness
/// reference), never a published DB that diverges from a rebuild.
pub fn try_splice_build(
    graph: &graph::Graph,
    input: &incremental::PipelineInput,
    targets_rel: &BTreeSet<String>,
    apg_root: &Path,
    log: &mut Log,
) -> anyhow::Result<Option<splice::SpliceReport>> {
    // Eligibility: the incremental path (a delta/manifest exists)
    // with a previous DB to seed from. A full-scan fallback must never splice —
    // it has no target/removed set and its graph is the full universe.
    if input.reuse.is_none() {
        return Ok(None);
    }
    let db = splice::db_path(apg_root);
    if !db.exists() {
        log.ln("[load] splice: no previous db.lbug to seed from — full load");
        return Ok(None);
    }
    // The seed is a WHOLE-FILE copy, so a previous DB that was not
    // checkpointed/closed cleanly (a leftover WAL/SHM sidecar) could lose its
    // unflushed rows in the copy. Fall back to the full load rather than
    // publish an incomplete database (the checkpoint guard).
    for suffix in [".wal", ".shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", db.display()));
        if sidecar.exists() {
            log.ln(&format!(
                "[load] splice: previous db.lbug has a {suffix} sidecar (not cleanly closed) — full load"
            ));
            return Ok(None);
        }
    }
    // The delta refreshes the single Scan row; without the ingested scan_meta
    // there is nothing to write, so fall back rather than publish a bogus head.
    let Some(scan) = scan_row_from_graph(graph) else {
        log.ln("[load] splice: delta graph carries no Scan row — full load");
        return Ok(None);
    };
    // The delete scope is the effective re-emission set the caller threaded in:
    // the prepared targets (changed ∪ cascade ∪ removed) UNION every file the
    // delta graph carries (each spawned self-walking language emits its whole
    // stream — see `run_pipeline_with`). The delta graph carries repo-relative
    // File identities; the absolute spelling is also included so a graph built
    // from absolute fixture paths matches.
    let targets: BTreeSet<String> = targets_rel
        .iter()
        .flat_map(|rel| [rel.clone(), incremental::absolute(&input.scan_root, rel)])
        .collect();

    // The content key guards cross-worktree drift; the assembled authored
    // identity additionally requires the seed DB to represent the delta
    // graph's authored/transient rows (the splice writes none), so a
    // spec-only change-set is refused here and the full load runs. The captured
    // snapshot resolves an authored→code edge whose target lives only in the
    // seed, so a delta graph's digest equals `seed_authored_identity(previous)`
    // when the spec is unchanged.
    let assembled_authored =
        splice::assembled_authored_identity_with_previous(graph, input.previous.as_ref());
    let seeded = match splice::seed_checked(
        &db,
        input.recorded_content_key.as_deref(),
        &assembled_authored,
    ) {
        splice::SeedDecision::Seed(seeded) => seeded,
        splice::SeedDecision::FullLoad(splice::SeedFallback::LockOrder(refusal)) => {
            return Err(anyhow::Error::new(refusal.clone()));
        }
        splice::SeedDecision::FullLoad(reason) => {
            log.ln(&format!("[load] splice: {} — full load", reason.describe()));
            return Ok(None);
        }
    };

    let delta = splice::SpliceDelta {
        graph,
        targets: &targets,
        removed_fqns: &input.removed_fqns,
        scan,
    };
    // The delta's own new declarations can make an unresolved target named by
    // an UNCHANGED (seed-resident) file real: those seed edges are never
    // re-emitted, so the seeded copy would keep an unresolved edge into a
    // symbol that now exists unless it is flipped after the delta lands.
    let previous_scanned = input.previous.as_ref().map(|p| &p.scanned);
    let newly_real: BTreeSet<String> = graph
        .nodes
        .iter()
        .filter(|(fqn, node)| {
            matches!(
                node.kind,
                graph::NodeKind::Function | graph::NodeKind::Struct
            ) && node.status.as_deref().is_none_or(str::is_empty)
                && previous_scanned.is_none_or(|scanned| !scanned.contains(*fqn))
        })
        .map(|(fqn, _)| fqn.clone())
        .collect();
    let report = match seeded.apply(&delta) {
        Ok(report) => report,
        Err(e) => {
            // A mid-sequence failure leaves the seeded COPY partially mutated;
            // discard it and hand the caller to the full load. The previous DB
            // was only ever read, so it is untouched.
            log.ln(&format!(
                "[load] splice: delta application failed ({e:#}) — discarding seed, full load"
            ));
            let _ = seeded.discard();
            return Ok(None);
        }
    };
    if let Err(e) = seeded
        .conn()
        .and_then(|conn| splice::unresolved::resolve_delta_unresolved(&conn, &newly_real))
    {
        log.ln(&format!(
            "[load] splice: unresolved re-resolution failed ({e:#}) — discarding seed, full load"
        ));
        let _ = seeded.discard();
        return Ok(None);
    }

    match splice::publish(seeded) {
        Ok(()) => Ok(Some(report)),
        Err(e) => {
            // A reported `publish` failure leaves the single published database
            // at its previous bytes, with no second target to roll back.
            log.ln(&format!(
                "[load] splice: publish failed ({e:#}) — falling back to the full load"
            ));
            Ok(None)
        }
    }
}

/// The `ScanRow` the splice refreshes, read from the delta graph's single
/// `Scan` node (the ingested `scan_meta`). `None` when the graph carries no
/// scan_meta, which makes the splice ineligible.
pub(crate) fn scan_row_from_graph(graph: &graph::Graph) -> Option<splice::ScanRow> {
    let node = graph.nodes.get(schema::SCAN_HEAD)?;
    Some(splice::ScanRow {
        git_sha: node.git_sha.clone(),
        git_clean: node.git_clean,
        content_key: node.content_key.clone(),
        scanned_at: node.scanned_at.clone().unwrap_or_default(),
    })
}

/// Builds the client-side `rebuild-scan` wire delta from the same values the
/// in-process [`try_splice_build`] computes, or `None` when the splice is
/// ineligible (no reuse plan, no previous database, no `Scan` row in the delta
/// graph, or a node the wire cannot encode). The session gates the seed itself
/// (`recorded_scan`, `schema_compatible`, `authored_digest`) over its held
/// handle; no `.wal`/`.shm` sidecar stat happens here because the live session
/// handle keeps the sidecars beside `db.lbug`, and `swap_handle` checkpoints
/// and closes it before the seed clone.
fn splice_delta_wire(
    graph: &graph::Graph,
    input: &incremental::PipelineInput,
    targets_rel: &BTreeSet<String>,
    apg_root: &Path,
    log: &mut Log,
) -> Option<session::protocol::SpliceDeltaWire> {
    input.reuse.as_ref()?;
    let db = splice::db_path(apg_root);
    if !db.exists() {
        log.ln("[load] splice: no previous db.lbug to seed from — full load");
        return None;
    }
    let Some(scan) = scan_row_from_graph(graph) else {
        log.ln("[load] splice: delta graph carries no Scan row — full load");
        return None;
    };
    let targets: BTreeSet<String> = targets_rel
        .iter()
        .flat_map(|rel| [rel.clone(), incremental::absolute(&input.scan_root, rel)])
        .collect();
    let assembled_authored =
        splice::assembled_authored_identity_with_previous(graph, input.previous.as_ref());
    let previous_scanned = input.previous.as_ref().map(|p| &p.scanned);
    let newly_real: BTreeSet<String> = graph
        .nodes
        .iter()
        .filter(|(fqn, node)| {
            matches!(
                node.kind,
                graph::NodeKind::Function | graph::NodeKind::Struct
            ) && node.status.as_deref().is_none_or(str::is_empty)
                && previous_scanned.is_none_or(|scanned| !scanned.contains(*fqn))
        })
        .map(|(fqn, _)| fqn.clone())
        .collect();
    let mut nodes = std::collections::HashMap::with_capacity(graph.nodes.len());
    for (fqn, node) in &graph.nodes {
        match serde_json::to_value(node) {
            Ok(value) => {
                nodes.insert(fqn.clone(), value);
            }
            Err(err) => {
                log.ln(&format!(
                    "[load] splice: delta node `{fqn}` cannot be encoded for the session ({err}) — full load"
                ));
                return None;
            }
        }
    }
    let uses_properties = graph
        .edge_properties
        .iter()
        .filter(|((kind, _, _), _)| *kind == "uses")
        .map(|((_, from, to), properties)| (from.clone(), to.clone(), properties.clone()))
        .collect();
    Some(session::protocol::SpliceDeltaWire {
        nodes,
        contains: graph.contains.clone(),
        calls: graph.calls.clone(),
        uses: graph.uses.clone(),
        unresolved_calls: graph.unresolved_calls.clone(),
        unresolved_uses: graph.unresolved_uses.clone(),
        uses_properties,
        targets,
        removed_fqns: input.removed_fqns.clone(),
        git_sha: scan.git_sha,
        git_clean: scan.git_clean,
        content_key: scan.content_key,
        scanned_at: scan.scanned_at,
        newly_real,
        expected_content_key: input.recorded_content_key.clone(),
        assembled_authored,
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

/// Whether `err` is the distinguished direct [`session::LockOrderRefusal`] (the
/// fence's retry signal) rather than a session failure: it is propagated
/// unchanged so the caller's fence can release `specs.lock`, re-ensure the
/// session and retry.
fn is_lock_order_refusal(err: &anyhow::Error) -> bool {
    err.chain()
        .next()
        .and_then(|source| source.downcast_ref::<session::LockOrderRefusal>())
        .is_some()
}

#[cfg(test)]
mod tests;
