//! The `apg scan` orchestration: the scan temp dir and the write-through
//! `cmd_scan` pipeline driver.
//!
//! Claim enumeration/validation, the filtered snapshot, target-stream
//! selection, the spawn loop, the per-stream fact-store write, and the
//! store-driven pipeline dispatch all live here.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, IsTerminal};
use std::path::{Path, PathBuf};

use crate::frontends::{
    FrontendHandoff, available_languages, frontend_pool_bound_from_env, run_frontend_batches,
};
use crate::git::state::StatusSource;
use crate::logging::{Log, emit_timing};
use crate::{
    artifacts, cache, classify, find_or_create_apg_root, git, ingest, layers, progress, schema,
    session, snapshot, specs, targeting, timing, version_gate,
};

pub fn temp_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("apg-load-{}-{nanos}", std::process::id()))
}

/// `apg scan [dir] [options]`: the write-through scan driver. It enumerates
/// every installed scanner's `--list-globs` claim, validates the claims, builds
/// the filtered snapshot and the pure `TargetView`, spawns only target streams
/// through the pool, writes each clean stream's record and standard fact set
/// through `FactStore::replace_language` in one transaction, warns on stale
/// streams, prunes feedback whose target departed the base tree, and runs the
/// store-driven pipeline (which writes the derived `db.lbug` and
/// `apg-frontend.log` into the project's `.apg` directory). A `scan_meta`
/// control record carries the git state the scan ran under (recorded as the
/// DB's `Scan` row).
///
/// A non-force rebuilding scan over an existing `db.lbug` routes its database
/// work (the full load) to the worktree's live session as one
/// exclusive `rebuild-scan` request on the session's single connection: the
/// fence below ensures that live session (discovering it or lazily starting it
/// through the session channel) before taking `specs.lock`, and on a direct
/// `LockOrderRefusal` from the pipeline drops `specs.lock`, re-ensures the
/// session and re-runs the fenced body from the top. A first scan (no
/// `db.lbug`), a `--force` rebuild and a close-and-rebuild under a held
/// `RebuildGuard` run the in-process reference instead, and the client opens
/// no lbug handle on any path.
///
/// A `--force` scan takes `RebuildGuard::acquire(&apg_root)` before the fence,
/// so the worktree's live session is drained and closed under `session.lock`
/// before `specs.lock` is taken; the fence's ensure ping is skipped while the
/// guard is held, the force branch discards the derived index inside the
/// fence, and `session.lock` is released after the fence has dropped
/// `specs.lock`. A guard refusal propagates before any scan work.
pub(crate) fn cmd_scan(args: &[String]) -> anyhow::Result<()> {
    // Per-phase timing: `scan_start` is taken before any work so the
    // startup/overhead phase spans argument parsing onward.
    let scan_start = std::time::Instant::now();
    let mut no_progress = false;
    let mut force = false;
    let mut durable = false;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        // `--durable` is a read-side barrier request (boolean, default false):
        // bare, with an optional `true`/`false` value, or `--durable=<v>`.
        if arg == "--durable" {
            durable = true;
            i += 1;
            match args.get(i).map(String::as_str) {
                Some(v) if v.eq_ignore_ascii_case("true") => i += 1,
                Some(v) if v.eq_ignore_ascii_case("false") => {
                    durable = false;
                    i += 1;
                }
                _ => {}
            }
            continue;
        }
        if let Some(value) = arg.strip_prefix("--durable=") {
            durable = !matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no");
            i += 1;
            continue;
        }
        match arg {
            "--no-progress" => {
                no_progress = true;
            }
            "--force" => {
                force = true;
            }
            _ => positional.push(args[i].clone()),
        }
        i += 1;
    }

    let project_dir = if positional.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(&positional[0])
    };
    let project_dir = project_dir.canonicalize()?;

    // The checkout-independent identity base (`requirements.requirement.
    // repo-relative-file-identity`): the git toplevel, or the scan root when
    // the tree is not a git repository. Every scanner path is rendered
    // repo-relative against it, so `apg scan <repo>` and `apg scan
    // <repo>/subdir` mint the same File identity and two worktrees agree.
    let identity_base = git::repo_rel(&project_dir);
    let identity_base_string = identity_base.to_string_lossy().into_owned();

    // One gitignore oracle for the whole scan: the ingestor asks "is this path
    // ignored?" per record, and re-discovering the repository and re-reading
    // the index each time would dominate the run. Held for the rest of
    // `cmd_scan` so the base-set walk and the pipeline's ingest all consult
    // the one probe — bound to a NAMED guard, because `let _ =` would drop it
    // immediately and silently fall back to the per-call oracle.
    let _probe_guard = git::ScanProbeGuard::install(git::IgnoreProbe::new(&identity_base));

    // The ONE recursion-enabled git status capture for the whole scan: taken
    // here, before the freshness probe, it feeds the git state below (the
    // freshness/content-key fold and the scan_meta record) and the filtered
    // snapshot later, so a successful scan path never walks git status twice.
    // `git::git_state` remains the standalone reference.
    let status_repo = git2::Repository::discover(&project_dir).ok();
    let status_sha = status_repo.as_ref().and_then(crate::git::state::head_sha);
    let status_collection = status_repo
        .as_ref()
        .and_then(|repo| git::RepoStatusSource::scan(repo).capture());

    // The git state this scan runs under (repo HEAD sha + tree cleanliness),
    // recorded as the scan_meta control record and the DB's Scan node so later
    // spec/plan/review mutations can refuse to run against a stale DB. Folded
    // from the one collection above, reproducing `git::git_state`'s fail-closed
    // shapes exactly (no repo / unborn HEAD ⇒ no sha; a failed status walk ⇒
    // sha but not clean and no verifiable content key).
    let git_state = match (
        status_repo.as_ref(),
        status_sha.as_ref(),
        status_collection.as_ref(),
    ) {
        (Some(repo), Some(sha), Some(collection)) => {
            git::git_state_from(repo, sha.clone(), collection)
        }
        (_, Some(sha), None) => git::GitState {
            sha: Some(sha.clone()),
            clean: false,
            content_key: None,
        },
        _ => git::GitState {
            sha: None,
            clean: false,
            content_key: None,
        },
    };
    drop(status_repo);

    // R10 version gate: `apg scan` is a layout-touching op, so the repo must
    // carry a versioned layout — `apg init` is the layout entry/upgrade act
    // that writes the binary version into apg/config.json. A missing version
    // (pre-versioning layout) or a major/minor mismatch in either direction
    // blocks with upgrade guidance; the gate never warns. The gate runs
    // BEFORE find_or_create below so a refusal never leaves a stray,
    // unversioned layout behind.
    let gate_root =
        specs::find_apg_root(&project_dir).unwrap_or_else(|| project_dir.join(specs::LAYOUT));
    version_gate::require_layout_version(&gate_root, "re-run `apg scan`")?;

    // Resolve the committed `apg/` layout root, then run the pipeline from
    // inside its gitignored `.trans/` so db.lbug and apg-frontend.log land
    // there (the committed `apg/` data — config,
    // specs, notes — stays in the root).
    let apg_root = find_or_create_apg_root(&project_dir);
    // `--durable` sends a durable read-side barrier before the scan's database
    // work: it waits behind every earlier pending write's durable step and
    // performs no write step of its own. A first scan (no `db.lbug`) has no
    // session and sends no request.
    if durable && apg_root.join(specs::TRANS).join("db.lbug").exists() {
        let barrier = session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": "RETURN 1 AS ok" }),
            caller: serde_json::Value::Null,
            durable: true,
        };
        for response in session::request(&apg_root, &barrier)? {
            if response.status == "error" {
                anyhow::bail!(
                    "{}",
                    response
                        .error
                        .unwrap_or_else(|| "durable barrier failed".to_string())
                );
            }
        }
    }
    // A rebuilding scan replaces the worktree database. For a non-force scan
    // over an existing `db.lbug` the database work (the full load) is
    // routed to the worktree's live session as one exclusive `rebuild-scan`
    // request on its single connection — the session swaps its held handle at
    // publish and the client opens no lbug handle. The fence therefore ensures
    // the live session through the session channel before taking `specs.lock`
    // (discover, or lazily start it via `session::request` with a cheap query,
    // taking and dropping `session.lock` with no `specs.lock` held), then holds
    // `specs.lock` across the whole body — the fast path included — so an
    // in-flight durable write's critical section (node files, commit,
    // projection) closes first and a staleness-gated reader (plan verify, a
    // mutation) waits for this rebuild instead of judging a half-rebuilt DB. A
    // direct `LockOrderRefusal` from a read inside the body (the pipeline's
    // `rebuild-scan` request included) drops `specs.lock`, re-ensures the
    // session and re-runs the body from the top. A first scan (no `db.lbug`),
    // a `--force` rebuild and any body under a held `RebuildGuard` run the
    // in-process pipeline reference; under a held guard the fence skips its
    // ensure ping (the session is intentionally closed).
    // A `--force` scan closes the worktree's live session first: the rebuild
    // guard takes `session.lock` and drains/closes the session before the
    // fence takes `specs.lock` (the guard refuses under any held `specs.lock`,
    // so it sits outside the fence; a reentrant acquire under a caller-held
    // guard shares the held lock). Declared before the fence result so it
    // drops last: the fence releases `specs.lock`, then the guard releases
    // `session.lock`. The fence skips its ensure ping while the guard is held.
    let _rebuild_guard = if force {
        Some(session::RebuildGuard::acquire(&apg_root)?)
    } else {
        None
    };
    session::with_session_before_spec_lock(&apg_root, || -> anyhow::Result<()> {
        let mut timing = timing::TimingReport::new();
        let trans_dir = apg_root.join(specs::TRANS);
        std::fs::create_dir_all(&trans_dir)?;
        std::env::set_current_dir(&trans_dir)?;

        let mut log = Log::new();
        log.ln(&format!("Project: {}", project_dir.display()));
        // Staleness of the pre-scan DB vs the tree (STALE/FRESH/N-A): the scan is
        // whole-base, so there is no module selection to compare.
        log.ln(&git::staleness_line(&apg_root, &git_state));
        if force {
            log.ln("[scan] forced rebuild (--force) — full scan");
        }

        // `--force` is a TRUE REBUILD: discard the derived index through the ONE
        // shared deletion mechanism, so the freshness fast path below cannot reuse
        // the old DB and finds no database.
        // Run after the verdict above, which is therefore the honest pre-force
        // state, and before the fast-path probe. The shared fact store
        // (`<git-common-dir>/apg`, holding `facts.db` and the `facts.lock` writer
        // gate) lives outside `.trans` and is never removed here; `apg/layers/**`
        // and the scanned sources are never touched.
        if force {
            session::discard_derived_index(&trans_dir);
        }

        // The fast path (scan-freshness): when the pre-scan DB's recorded content
        // identity matches the tree exactly, the existing DB is reusable and every
        // language frontend is skipped — reuse the DB and return BEFORE any
        // frontend spawn or DB rebuild. The predicate is content identity (never
        // mtime) and is the same rule `is_stale`/`staleness_line` use, so the
        // printed verdict and the fast-path decision can never disagree. The gate
        // additionally requires that no stored stream record diverges: an
        // unchanged tree whose stored stream record differs (a failed scanner's
        // old `file_map`, a scanner/apg version or config digest mismatch, a
        // trigger change) targets that stream and retries it rather than
        // short-circuiting. The divergence gate needs the claims, the filtered
        // snapshot and the store records, so they are computed before the
        // fast-path decision and reused by the write-through path below. A stale
        // tree falls through to the full pipeline below, and a `--force` scan has
        // already discarded the DB, so the force override always rebuilds.
        let fresh = matches!(
            git::freshness_differences_with_result(&apg_root, &git_state)?,
            git::FreshnessSnapshot::Fresh { .. }
        );

        let available = available_languages();

        let config = classify::ApgConfig::load(&project_dir);

        // The config `ignore` list is wired ONCE here: one matcher the snapshot
        // and claim-precedence warning consult, and one tree walk turning the
        // patterns into the concrete repo-relative paths every frontend's
        // exclude tail carries.
        let ignore = config
            .as_ref()
            .filter(|cfg| !cfg.ignore.is_empty())
            .map(|cfg| classify::gitignore::Gitignore::parse(&cfg.ignore));
        let ignore_paths = config
            .as_ref()
            .map(|cfg| classify::gitignore::expand_ignored_paths(&cfg.ignore, &identity_base))
            .unwrap_or_default();

        // Enumerate every installed scanner's declared claim (`--list-globs`),
        // then validate them: a duplicate language id refuses the scan naming
        // the clashing scanners; an overlapping explicit claim is reported as a
        // visible conflict line, never a silent double claim.
        let claims = crate::frontends::declared_streams();
        let claim_reports =
            crate::frontends::validate_claims(&claims).map_err(|err| anyhow::anyhow!("{err}"))?;

        // The filtered current-tree snapshot: the repo-relative path -> content
        // OID map for the ignore-scoped base set, built from the one captured
        // status collection with the built-in prunes and the config `ignore` list
        // applied before any claim glob matches against it.
        let checkout_ignored = |rel: &str| {
            git::with_current_probe(|probe| probe.is_some_and(|p| p.is_ignored(Path::new(rel))))
        };
        // The scan root's path relative to the identity base (`None` when the
        // scan is rooted at the whole repository): only paths under it are a
        // restricted scan's own, so an out-of-root departure is not treated as
        // departed.
        let scan_prefix = project_dir
            .strip_prefix(&identity_base)
            .ok()
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .filter(|rel| !rel.is_empty());
        let snapshot = {
            let manifest = match status_collection.as_ref() {
                Some(collection) => cache::Manifest::from_status(&identity_base, collection),
                None => cache::Manifest::build(&identity_base),
            };
            snapshot::Snapshot::filter(&manifest.entries, ignore.as_ref(), &checkout_ignored)
        };

        // Resolve every snapshot path's owning claim stream once: the targeting
        // decision, leftover warnings, stream records and stale verdicts all
        // derive from this single path -> stream resolution.
        let stream_maps = snapshot.stream_maps(&claims);

        // The shared fact store's writer gate: a scan that finds another process
        // writing it waits the bounded budget and then fails, naming the
        // contention, before any frontend runs. The gate is released as soon as
        // this probe's open returns — it is never held across a frontend. A
        // genuinely unavailable store (not a git repository, unreadable) falls
        // back to feeding the scanned records straight to the pipeline.
        let store = match cache::FactStore::resolve(&apg_root) {
            Ok(store) => Some(store),
            Err(err) if cache::store::is_contention(&err) => return Err(err),
            Err(_) => None,
        };

        // Every stored stream's record metadata: the targeting view's stored
        // half and the feedback prune's previous-emission baseline. The fact
        // sets stay unread here — they are read below, after the fast-path
        // check and before any frontend write, only for the streams whose
        // stored file map lost a path — so the unchanged-tree fast path pays
        // no fact deserialization.
        let stored: Vec<(String, cache::LanguageRecord)> = match store.as_ref() {
            Some(store) => store.language_record_metas()?,
            None => Vec::new(),
        };
        let mut target_records: BTreeMap<String, targeting::TargetRecord> = BTreeMap::new();
        let mut stored_snapshot: BTreeMap<String, snapshot::StoredRecord> = BTreeMap::new();
        for (language, record) in &stored {
            target_records.insert(
                language.clone(),
                targeting::TargetRecord {
                    apg_version: record.apg_version.clone(),
                    scanner_version: record.scanner_version.clone(),
                    config_digest: record.config_digest.clone(),
                    file_map: record.file_map.clone(),
                    trigger_map: record.trigger_map.clone(),
                },
            );
            stored_snapshot.insert(
                language.clone(),
                snapshot::StoredRecord {
                    apg_version: record.apg_version.clone(),
                    scanner_version: record.scanner_version.clone(),
                    git_sha: record.git_sha.clone(),
                    scanned_at: record.scanned_at.clone(),
                    file_map: record.file_map.clone(),
                    trigger_map: record.trigger_map.clone(),
                },
            );
        }

        // The current `config_digest` for a stream: the digest of that stream's
        // own effective frontend options (`frontend=<id>=<json>`, `{}` when
        // absent), never the global `ignore` list, which reaches targeting through
        // the filtered snapshot and file map.
        let config_digest = |lang: &str| -> String {
            let options = config
                .as_ref()
                .and_then(|cfg| cfg.frontends.get(lang))
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let json = serde_json::to_string(&options).unwrap_or_else(|_| "{}".to_string());
            cache::digest_str(&format!("frontend={lang}={json}"))
        };
        let config_digests: BTreeMap<String, String> = claims
            .iter()
            .map(|stream| (stream.language.clone(), config_digest(&stream.language)))
            .collect();
        let mut view = targeting::TargetView {
            streams: claims.clone(),
            snapshot: snapshot.clone(),
            records: target_records,
            apg_version: env!("CARGO_PKG_VERSION").to_string(),
            config_digests,
        };
        if force {
            // `--force` bypasses reuse: mark the stored baseline version-stale so
            // every in-play stream targets, present files and stored-only streams
            // alike.
            view.apg_version = format!("{}+force", view.apg_version);
        }
        let selected = view.target_streams_with(&stream_maps);

        // Take the fast-path return only when the tree is fresh AND no stream in
        // play targets on a diverging stored record.
        if fresh && selected.is_empty() {
            log.ln(
                "[scan] fast-path: tree unchanged since the recorded scan — reusing db.lbug (frontends skipped)",
            );
            // The whole-tree fast path runs no frontend and
            // rebuilds nothing, so all the elapsed time is startup/overhead and the
            // frontend phase is reported `frontend-skipped` (with ingest-assembly
            // and db-load at zero, every phase key still present).
            timing.record(timing::Phase::Startup, scan_start.elapsed());
            timing.mark_frontend_skipped();
            emit_timing(&mut log, &timing);
            return Ok(());
        }

        // The prune of `global.constraint.feedback-follows-its-target`: removed
        // paths are the stored file-map entries the current snapshot no longer
        // holds, and the previous-emission baseline of the streams whose stored
        // file map lost one is read here — before any frontend write replaces a
        // stream's facts wholesale. An unchanged tree loses no path (the fast
        // path above already returned), so no fact set is read for it.
        let mut removed_paths: BTreeSet<String> = BTreeSet::new();
        for (_language, record) in &stored {
            for path in record.file_map.keys() {
                let in_scope = match &scan_prefix {
                    None => true,
                    Some(prefix) => path.starts_with(&format!("{prefix}/")),
                };
                if in_scope && !snapshot.files.contains_key(path) {
                    removed_paths.insert(path.clone());
                }
            }
        }
        let mut previous_stream_facts: Vec<(String, Vec<schema::Record>)> = Vec::new();
        if let Some(store) = store.as_ref() {
            let mut bases: Option<BTreeMap<String, String>> = None;
            for (language, record) in &stored {
                if !record
                    .file_map
                    .keys()
                    .any(|path| removed_paths.contains(path))
                {
                    continue;
                }
                if bases.is_none() {
                    bases = Some(store.language_identity_bases()?.into_iter().collect());
                }
                let mut facts = store.language_facts(language)?;
                if let Some(recorded) = bases
                    .as_ref()
                    .and_then(|bases| bases.get(language))
                    .filter(|base| !base.is_empty())
                {
                    ingest::reanchor_facts(&mut facts, Path::new(recorded), &identity_base);
                }
                previous_stream_facts.push((language.clone(), facts));
            }
        }

        // The valid implementation-phase stamp evidence, read once for this
        // worktree: the pipeline's ingest below folds its `PlanPhase.completion`
        // column over it — the verdict is derived from a non-empty task set, every
        // task `done` or `cancelled`, this valid stamp and zero open Feedback — so
        // a re-scan publishes the stamp-derived verdict on every path.
        let stamps = artifacts::stamp::gate::implementation_phase_stamps(&apg_root)?;

        if available.is_empty() {
            panic!(
                "No scanner frontends found. Install one via brew (e.g. `brew install antz29/apg/apg-go`), the curl installer (e.g. `install.sh go`), set APG_FRONTEND_DIR, or rebuild with the required toolchain."
            );
        }

        // The installed enumeration line: every installed language id in
        // `available_languages` order. The write-through driver then enumerates
        // the installed scanners' claims (`--list-globs`) to select target
        // streams.
        let languages: Vec<String> = available;
        log.ln(&format!("Languages: {}", languages.join(", ")));
        for report in &claim_reports {
            log.ln(&format!("[scan] claim conflict: {report}"));
        }

        // Claim-precedence leftovers: resolve the filtered snapshot's base set
        // against the installed claims through the phase-1 claim resolution. The
        // base set feeds ONLY this warning: the frontends self-walk, so no file
        // list travels to them, and a residual-`*`-only file stays a graphed
        // `misc` File.
        let (mut wildcard_only, mut unclaimed) = (0usize, 0usize);
        for rel in snapshot.files.keys() {
            let owner = stream_maps
                .owners
                .get(rel)
                .copied()
                .unwrap_or(crate::frontends::ClaimOwner::Unclaimed);
            if owner.is_silent() {
                continue;
            }
            match owner {
                crate::frontends::ClaimOwner::Residual => {
                    wildcard_only += 1;
                    log.ln(&format!(
                    "[scan] warning: `{rel}` is claimed only by the structural residual `*` (graphed as a misc File)"
                ));
                }
                crate::frontends::ClaimOwner::Unclaimed => {
                    unclaimed += 1;
                    log.ln(&format!(
                        "[scan] warning: `{rel}` is claimed by no installed frontend"
                    ));
                }
                _ => {}
            }
        }
        if wildcard_only > 0 || unclaimed > 0 {
            log.ln(&format!(
            "[scan] claim leftovers: {wildcard_only} file(s) claimed only by the structural residual `*`, {unclaimed} claimed by no installed frontend"
        ));
        }

        // The cache-dir hand-off on every language's argv: the checkout's
        // per-worktree toolchain cache root (`<checkout>/apg/.trans/cache`),
        // never the shared fact-store root. Outside a git repository there is no
        // store and the hand-off stays unset.
        let mut handoff = FrontendHandoff::default();
        if store.is_some() {
            handoff.cache_dir = Some(cache::cache_root(&apg_root));
        }

        // Each frontend's stderr (progress + compiler diagnostics) is spooled to a
        // per-language temp file, then folded into the log file. On a non-zero
        // exit the tail is also reported to the terminal (SPEC 0.9.1 R1).
        log.ln("Frontend progress -> apg-frontend.log");

        // Startup/overhead ends where the frontend work begins.
        timing.record(timing::Phase::Startup, scan_start.elapsed());
        let frontend_start = std::time::Instant::now();

        // Drain each target frontend's stdout to a temp file (spooled to disk,
        // never buffered in memory). A failing frontend is reported and skipped,
        // not fatal: the remaining streams still land and a graph is rebuilt from
        // the store, and a non-zero exit is aggregated at the end of the run.
        let tmp = temp_dir();
        std::fs::create_dir_all(&tmp).unwrap();
        let multi = languages.len() > 1;
        let mut failed: Vec<String> = Vec::new();
        // The pool's concurrency bound.
        let frontend_bound = frontend_pool_bound_from_env();
        let scanned_at = git::now_iso8601();
        // On the no-store fallback the clean streams' facts travel to the
        // pipeline as records; with a store they are already written through.
        let mut fallback_records: Vec<schema::Record> = Vec::new();

        if !selected.is_empty() {
            // Run only the target streams through the pool, in target order (the
            // claims' installed order); each `FrontendRun` carries the spawn's own
            // elapsed time, measured inside its worker.
            let runs = run_frontend_batches(
                &selected,
                frontend_bound,
                &identity_base,
                &ignore_paths,
                multi,
                &handoff,
                &tmp,
                1,
                config.as_ref().map(|c| &c.frontends),
                &mut log,
            )?;
            for (lang, run) in runs {
                timing.frontend_entries.push((lang.clone(), run.elapsed));
                let Some(spool) = run.spool else {
                    failed.push(lang);
                    continue;
                };
                // Parse every output line; a clean stream's record and fact set
                // are written through in one transaction, while a stream with an
                // unparseable line writes nothing (its last successful record and
                // facts stay).
                let facts: Result<Vec<schema::Record>, String> = (|| {
                    let file = std::fs::File::open(&spool)
                        .map_err(|err| format!("could not read spool: {err}"))?;
                    let mut facts = Vec::new();
                    for line in BufReader::new(file).lines() {
                        let line = line.map_err(|err| format!("could not read spool: {err}"))?;
                        if line.trim().is_empty() {
                            continue;
                        }
                        let record = serde_json::from_str::<schema::Record>(&line)
                            .map_err(|err| format!("bad json {err}: {line}"))?;
                        facts.push(record);
                    }
                    Ok(facts)
                })();
                let facts = match facts {
                    Ok(facts) => facts,
                    Err(err) => {
                        log.ln(&format!(
                            "[scan] {lang} frontend failed; skipping this language"
                        ));
                        log.ln(&format!("  [{lang}] {err}"));
                        failed.push(lang);
                        continue;
                    }
                };
                let Some(stream) = claims.iter().find(|stream| stream.language == lang) else {
                    continue;
                };
                let record = cache::LanguageRecord {
                    apg_version: env!("CARGO_PKG_VERSION").to_string(),
                    scanner_version: stream.version.clone(),
                    git_sha: git_state.sha.clone().unwrap_or_default(),
                    config_digest: config_digest(&lang),
                    scanned_at: scanned_at.clone(),
                    file_map: stream_maps
                        .files
                        .get(lang.as_str())
                        .cloned()
                        .unwrap_or_default(),
                    trigger_map: stream_maps
                        .triggers
                        .get(lang.as_str())
                        .cloned()
                        .unwrap_or_default(),
                };
                if let Some(store) = store.as_ref() {
                    store.replace_language_with_identity_base(
                        &lang,
                        &record,
                        &identity_base_string,
                        &facts,
                    )?;
                    stored_snapshot.insert(
                        lang.clone(),
                        snapshot::StoredRecord {
                            apg_version: record.apg_version.clone(),
                            scanner_version: record.scanner_version.clone(),
                            git_sha: record.git_sha.clone(),
                            scanned_at: record.scanned_at.clone(),
                            file_map: record.file_map.clone(),
                            trigger_map: record.trigger_map.clone(),
                        },
                    );
                } else {
                    fallback_records.push(schema::Record::LangSwitch {
                        language: lang.clone(),
                    });
                    fallback_records.extend(facts);
                }
            }
        }
        // The frontend phase covers the whole spawn round.
        timing.record(timing::Phase::Frontend, frontend_start.elapsed());

        // Divergence check: every stream in play whose stored record differs from
        // the current snapshot (version triple, file map or trigger coverage) is
        // reported stale — including every stream whose scanner failed this run,
        // which keeps its last successful record and facts.
        for verdict in snapshot::stale_languages(
            &claims,
            &stream_maps,
            &stored_snapshot,
            env!("CARGO_PKG_VERSION"),
            git_state.sha.as_deref().unwrap_or(""),
            &failed,
        ) {
            log.ln(&verdict);
        }

        // Ingest-assembly starts at the pipeline call below and continues through
        // `run_pipeline_impl`'s full-store assembly; the DB build after that in
        // `run_pipeline_impl` is the db-load phase.
        let assembly_start = std::time::Instant::now();

        // Cleanup span validation is per-language: keep the single-language value,
        // and disable it (by joining) for mixed scans where the check cannot be
        // attributed per node.
        let cleanup_language = if languages.len() == 1 {
            languages[0].clone()
        } else {
            languages.join(",")
        };

        // The prune of `global.constraint.feedback-follows-its-target`: a Feedback
        // dies with its target — only when the previous scan emitted the target and
        // a source-tree deletion, rename or config-ignore addition takes it out of
        // the base tree. Departed code FQNs come from the previous stored fact set
        // rendered against the identity base, for the streams whose stored file map
        // lost a path; a whole-tree scan also departs the removed path's File FQN.
        let whole_tree = project_dir == identity_base;
        let mut departed_fqns: BTreeSet<String> = BTreeSet::new();
        if whole_tree {
            departed_fqns.extend(removed_paths.iter().cloned());
        }
        let previous_opts = ingest::IngestOptions {
            blacklist: &[],
            language: &cleanup_language,
            config: config.as_ref(),
            base: Some(&identity_base),
            ignore: ignore.as_ref(),
            stamps: None,
        };
        for (language, facts) in &previous_stream_facts {
            let mut prev_records = vec![schema::Record::LangSwitch {
                language: language.clone(),
            }];
            prev_records.extend(facts.iter().cloned());
            let (prev_graph, _) = ingest::ingest(prev_records, &previous_opts, None);
            for (fqn, node) in &prev_graph.nodes {
                if !matches!(
                    node.kind,
                    crate::graph::NodeKind::Struct | crate::graph::NodeKind::Function
                ) {
                    continue;
                }
                let Some(location) = &node.location else {
                    continue;
                };
                if removed_paths.contains(&location.path.to_string_lossy().replace('\\', "/")) {
                    departed_fqns.insert(fqn.clone());
                }
            }
        }
        let mut pruned_feedback = 0usize;
        for file in specs::plan_files(&apg_root)
            .into_iter()
            .chain(specs::trans_mirror_files(&apg_root))
        {
            let records = specs::read_jsonl(&file).unwrap_or_else(|e| panic!("{e:#}"));
            let (kept, removed) =
                crate::review_cmd::prune_feedback_for_departed_targets(&records, &departed_fqns);
            if removed > 0 {
                specs::write_jsonl(&file, &kept)?;
                pruned_feedback += removed;
            }
        }
        if pruned_feedback > 0 {
            log.ln(&format!(
                "[scan] pruned {pruned_feedback} feedback record(s) whose target departed the scan"
            ));
        }

        // Read the transient legs (`.trans/plans/*.jsonl` — the per-branch plan
        // store — plus the five `.trans/<tier>/*.jsonl` feedback mirrors, SPEC
        // §5: feedback sits in the tier dir of its attached node, both halves of
        // the relationship in `.trans`) into both the planned-FQN universe
        // `ingest_tree` uses (planned → pending) and the records the pipeline
        // chains after code.
        let transient_files = specs::plan_files(&apg_root)
            .into_iter()
            .chain(specs::trans_mirror_files(&apg_root))
            .collect::<Vec<_>>();
        let mut transient_records: Vec<schema::Record> = Vec::new();
        let mut planned: BTreeSet<String> = BTreeSet::new();
        for f in &transient_files {
            for r in specs::read_jsonl(f).unwrap_or_else(|e| panic!("{e:#}")) {
                if let schema::Record::PlannedNode { fqn, .. } = &r {
                    planned.insert(fqn.clone());
                }
                transient_records.push(r);
            }
        }

        // The deferred spec/plan tail: `layers::ingest_tree` runs inside the single
        // full-store assembly, against the universe `scanned_universe` derives from
        // the assembled graph (the stored fact sets plus the passed records), and
        // its records plus the planned transient tail are admitted into that same
        // graph before the one finalize. A layer/spec-identity error propagates out
        // of the pipeline and fails the scan; no partial graph is written.
        let tail_counts = std::cell::Cell::new((0usize, 0usize));
        let tail: Option<ingest::TailProvider<'_>> = {
            let apg_root = &apg_root;
            let counts = &tail_counts;
            Some(Box::new(
                move |emitted: &ingest::ScannedUniverse| -> anyhow::Result<Vec<schema::Record>> {
                    let layers = layers::ingest_tree(apg_root, emitted, &planned)?;
                    counts.set((layers.len(), transient_records.len()));
                    Ok(layers.into_iter().chain(transient_records).collect())
                },
            ))
        };

        // The `scan_meta` control record: the git state this scan ran under, which
        // the ingestor turns into the DB's `Scan` row. The code facts come from the
        // fact store via `run_pipeline_impl`; on the no-store fallback the clean
        // streams' facts ride the same iterator.
        let scan_meta = schema::Record::ScanMeta {
            git_sha: git_state.sha.clone(),
            git_clean: git_state.sha.as_ref().map(|_| git_state.clean),
            content_key: git_state.content_key.clone(),
            scanned_at,
        };
        let records = std::iter::once(scan_meta).chain(fallback_records);

        timing.add(timing::Phase::IngestAssembly, assembly_start.elapsed());
        // The live progress stream belongs to the tree-scanning
        // path, so the emitter exists only past the fast-path return above —
        // a fresh tree admits no node and prints no start line or summary. It
        // writes to stderr alone (never `apg-frontend.log`), gated on stderr being
        // a terminal and the run carrying no `--no-progress`.
        let gate = std::io::stderr().is_terminal() && !no_progress;
        let mut stderr = std::io::stderr();
        let mut progress = progress::Progress::new(gate, &mut stderr);
        progress.start();
        // A non-force rebuilding scan over an existing `db.lbug` routes its
        // database build (the full load) through the worktree's live
        // session: `run_pipeline_impl` sends the `rebuild-scan` request on the
        // session's single connection. The fence above ensured that session
        // before taking `specs.lock`, so the request attaches without a
        // startup lock; a direct `LockOrderRefusal` propagates out of the
        // pipeline to the fence's drop/re-ensure/re-run retry. A first scan (no
        // `db.lbug`) and a held `RebuildGuard` run the in-process reference.
        let pipeline_timings = crate::pipeline::run_pipeline_impl(
            records,
            &[],
            &[],
            &cleanup_language,
            config.as_ref(),
            Some(&identity_base),
            store.as_ref(),
            &mut log,
            Some(&mut progress),
            None,
            tail,
            Some(&stamps),
        )?;
        // The deferred tail's record counts are known only once the ingest has
        // resolved the layer tree against the graph it built.
        let (layer_records, transient) = tail_counts.get();
        if layer_records > 0 || transient > 0 {
            log.ln(&format!(
                "Layer tree + transient inputs: {layer_records} layer-node records, {transient} transient records"
            ));
        }
        progress.summary();
        timing.add(
            timing::Phase::IngestAssembly,
            pipeline_timings.ingest_assembly,
        );
        timing.record(timing::Phase::DbLoad, pipeline_timings.db_load);
        let _ = std::fs::remove_dir_all(&tmp);
        log.ln("[scan] spool temp dir removed");
        // The per-phase report is first-class scan output: it is
        // emitted on every non-panicking path, including a partial graph after a
        // frontend failure.
        emit_timing(&mut log, &timing);
        if !failed.is_empty() {
            anyhow::bail!(
                "{} frontend(s) failed to scan (stale facts kept): {}",
                failed.len(),
                failed.join(", ")
            );
        }
        Ok(())
    })
}
