//! The `apg scan` orchestration: the scan temp dir, the merged scanner-record
//! stream, and the `cmd_scan` pipeline driver.
//!
//! Detection, the spawn loop, pre-ingest universe derivation, and the pipeline
//! dispatch all live here.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, IsTerminal};
use std::path::{Path, PathBuf};

use crate::frontends::{
    FrontendHandoff, OrderedSpools, available_languages, frontend_pool_bound_from_env,
    run_frontend_batches,
};
use crate::git::state::StatusSource;
use crate::logging::{Log, emit_timing};
use crate::warm::{reuse_universe, warm_prepared, warm_universe};
use crate::{
    artifacts, cache, classify, delta, find_or_create_apg_root, git, incremental, ingest, layers,
    progress, schema, session, specs, timing, version_gate,
};

pub fn temp_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("apg-load-{}-{nanos}", std::process::id()))
}

/// Build the scanner JSONL record stream from the frontend spools: a
/// `lang_switch` record before each language's records plus the leading
/// `scan_meta` control record. Borrows the spool paths (reopening each file)
/// so it can be run twice — once for the stage-1 signature pass, then again for
/// the real pipeline.
pub fn scanner_records<'a>(
    spools: &'a [(String, PathBuf)],
    git_state: &'a git::GitState,
) -> impl Iterator<Item = schema::Record> + 'a {
    let iterators = spools.iter().map(|(lang, spool)| {
        let lines = BufReader::new(std::fs::File::open(spool).unwrap()).lines();
        let records = lines.map(|x| {
            let line = x.expect("io error");
            serde_json::from_str::<schema::Record>(&line)
                .unwrap_or_else(|e| panic!("bad json {e}: {line}"))
        });
        Box::new(
            std::iter::once(schema::Record::LangSwitch {
                language: lang.clone(),
            })
            .chain(records),
        ) as Box<dyn Iterator<Item = schema::Record>>
    });
    let records = iterators.into_iter().flatten();
    std::iter::once(schema::Record::ScanMeta {
        git_sha: git_state.sha.clone(),
        git_clean: git_state.sha.as_ref().map(|_| git_state.clean),
        content_key: git_state.content_key.clone(),
        scanned_at: git::now_iso8601(),
    })
    .chain(records)
}

/// `apg scan [dir] [options]`: run the scanner + ingestor
/// pipeline and write the derived `db.lbug` and `apg-frontend.log` into
/// the project's `.apg` directory. The scan is flagless: every installed
/// frontend runs over the whole base tree (narrowed only by the config
/// `ignore` list and the built-in prunes) and the frontends' graphs are merged
/// into one database. Opaque ids are namespaced per language
/// (`--id-prefix`), and a `lang_switch` record before each stream tells the
/// ingestor which language the following records came from (for code_type
/// classification and FQN rendering). A `scan_meta` control record leads the
/// whole stream with the git state the scan ran under (recorded as the DB's
/// `Scan` row).
///
/// A non-force rebuilding scan over an existing `db.lbug` routes its database
/// work (the splice or the full load) to the worktree's live session as one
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

    // One gitignore oracle for the whole scan: the ingestor asks "is this path
    // ignored?" per record, and re-discovering the repository and re-reading
    // the index each time would dominate the run. Held for the rest of
    // `cmd_scan` so the three pre-ingest streams and the pipeline all consult
    // the one probe — bound to a NAMED guard, because `let _ =` would drop it
    // immediately and silently fall back to the per-call oracle.
    let _probe_guard = git::ScanProbeGuard::install(git::IgnoreProbe::new(&identity_base));

    // The ONE recursion-enabled git status capture for the whole scan: taken
    // here, before the freshness probe, it feeds both the git state below (the
    // freshness/content-key fold, the warm probe and the scan_meta record) and
    // the incremental preparation later, so a successful scan path never walks
    // git status twice. `git::git_state` remains the standalone reference.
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
    // over an existing `db.lbug` the database work (splice or full load) is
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
    // `PreviousScan::capture_result` reads the previous database over the
    // handle-free live-session request and holds no handle.
    //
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

        // `--force` is a TRUE REBUILD: discard the derived index through the ONE
        // shared deletion mechanism, so the freshness fast path below cannot reuse
        // the old DB and the pipeline has no previous database to splice.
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
        // printed verdict and the fast-path decision can never disagree. A stale
        // tree falls through to the full pipeline below, and a `--force` scan has
        // already discarded the DB, so the force override always rebuilds.
        if matches!(
            git::freshness_differences_with_result(&apg_root, &git_state)?,
            git::FreshnessSnapshot::Fresh { .. }
        ) {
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

        // The valid implementation-phase stamp evidence, read once for this
        // worktree: every ingest below (the signature-cascade probe and the
        // pipeline's own, warm/delta/full alike) folds its `PlanPhase.completion`
        // column over it — the verdict is derived from a non-empty task set, every
        // task `done` or `cancelled`, this valid stamp and zero open Feedback — so
        // a re-scan publishes the stamp-derived verdict on every path.
        let stamps = artifacts::stamp::gate::implementation_phase_stamps(&apg_root)?;

        let available = available_languages();
        if available.is_empty() {
            panic!(
                "No scanner frontends found. Install one via brew (e.g. `brew install antz29/apg/apg-go`), the curl installer (e.g. `install.sh go`), set APG_FRONTEND_DIR, or rebuild with the required toolchain."
            );
        }

        // The scan is whole-base, but the per-language spawn verdict
        // (`should_spawn_language`) decides which installed frontends run: a
        // changed-tree scan spawns only the changed languages' frontends, a first
        // or forced scan the present-file languages, and a warm-complete hit none.
        // The bundled structural stream ids and the agent-definition frontend are
        // enumerated by `available_languages` itself, so they are included here
        // without a detection walk.
        let languages: Vec<String> = available;
        log.ln(&format!("Languages: {}", languages.join(", ")));

        let config = classify::ApgConfig::load(&project_dir);

        // The config `ignore` list is wired ONCE here: one matcher the three
        // pre-ingest universes consult, and one tree walk turning the patterns into
        // the concrete repo-relative paths every frontend's exclude tail carries.
        // The ignore patterns also fold into the reuse identity via the
        // classification digest (`classification_digest` → `ScanConfigKey` /
        // `CacheKey`).
        let ignore = config
            .as_ref()
            .filter(|cfg| !cfg.ignore.is_empty())
            .map(|cfg| classify::gitignore::Gitignore::parse(&cfg.ignore));
        let ignore_paths = config
            .as_ref()
            .map(|cfg| classify::gitignore::expand_ignored_paths(&cfg.ignore, &identity_base))
            .unwrap_or_default();

        // Claim-precedence leftovers: resolve the ignore-scoped base set — every
        // regular file under the identity base minus the built-in prunes and the
        // config `ignore` / checkout `.gitignore` rules — against the union of every
        // installed frontend's declared globs (its `--list-globs` declaration). The
        // base set feeds ONLY this warning: the frontends self-walk, so no file list
        // travels to them, and a residual-`*`-only file stays a graphed `misc` File.
        // The walk shares `classify::gitignore::walk_ignored`'s `Gitignore` matcher
        // but prunes the requirement's six built-ins — `.gitignore`, `.git`,
        // `target`, `node_modules`, `.worktrees` and top-level-`apg` — deliberately
        // minus `.terraform`, which `walk_ignored`'s `PRUNED_DIRS` also prunes;
        // `.terraform` is normally gitignored. It also applies the ingest blacklist's
        // build-output path verdict, so a plain scan and the `--force` rebuild
        // resolve the base set identically. Sorted so the warning order is
        // deterministic.
        let pruned_dirs = [".git", ".worktrees", "target", "node_modules"];
        let checkout_ignored = |rel: &str| {
            git::with_current_probe(|probe| probe.is_some_and(|p| p.is_ignored(Path::new(rel))))
        };
        let mut base_set: Vec<String> = Vec::new();
        let mut pending = vec![identity_base.clone()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                let Ok(rel) = path.strip_prefix(&identity_base) else {
                    continue;
                };
                let rel = rel.to_string_lossy().replace('\\', "/");
                let name = entry.file_name().to_string_lossy().into_owned();
                if file_type.is_dir() {
                    if pruned_dirs.contains(&name.as_str())
                        || (dir == identity_base && name == "apg")
                    {
                        continue;
                    }
                    if ignore
                        .as_ref()
                        .is_some_and(|m| m.is_ignored(&format!("{rel}/")))
                        || checkout_ignored(&rel)
                    {
                        continue;
                    }
                    pending.push(path);
                } else {
                    // `.git` is the metadata DIR in a primary checkout (pruned above)
                    // but a FILE in a linked worktree.
                    if name == ".git"
                        || ignore.as_ref().is_some_and(|m| m.is_ignored(&rel))
                        || classify::is_build_output_path(&rel)
                        || checkout_ignored(&rel)
                    {
                        continue;
                    }
                    base_set.push(rel);
                }
            }
        }
        base_set.sort();
        let declared = crate::frontends::declared_streams();
        let (mut wildcard_only, mut unclaimed) = (0usize, 0usize);
        for rel in &base_set {
            let owner = crate::frontends::claim_owner(rel, &declared);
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

        // The scan config identity shared by the warm-cache probe and the
        // incremental preparation: the exact languages this scan runs with, plus
        // the classification identity — code_type is built-in-only, so the digest
        // folds the built-in rules and the config's `ignore` list; a change to
        // either must invalidate the incremental splice and force a full load. The
        // module selection and user excludes retired from the CLI, so they stay
        // empty.
        let scan_config = cache::ScanConfigKey {
            languages: languages.clone(),
            excludes: Vec::new(),
            modules: Vec::new(),
            classification: cache::classification_digest(config.as_ref()),
            frontends: config
                .as_ref()
                .map(|cfg| {
                    cfg.frontends
                        .iter()
                        .map(|(id, value)| {
                            (id.clone(), serde_json::to_string(value).unwrap_or_default())
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };

        // The shared fact store's writer gate: a scan that finds another process
        // writing it waits the bounded budget and then fails, naming the contention,
        // before any frontend runs. The gate is released as soon as this probe's open
        // returns — it is never held across a frontend. A genuinely unavailable store
        // (not a git repository, unreadable) keeps the ordinary full-scan fallback.
        // The resolved store is kept: the scan's intent row (just below) and the
        // post-record collector need it.
        let store = match cache::FactStore::resolve(&apg_root) {
            Ok(store) => Some(store),
            Err(err) if cache::store::is_contention(&err) => return Err(err),
            Err(_) => None,
        };

        // The scan's intent row, written and committed BEFORE the first store read
        // that decides reuse: a concurrently running collector roots every unit this
        // scan writes until the intent is cleared, so it can never reap the facts of
        // a scan whose own manifest is not committed yet. It is keyed by the same
        // checkout identity the scan's refs/scan rows use [`cache::worktree_id`]. A
        // `--force` (or blacklisted) scan skips reuse but still records a cold
        // baseline, so it takes the intent too. Its own transaction, committed at
        // once; a non-git / unavailable store writes nothing.
        let worktree = cache::worktree_id(&project_dir);
        if let Some(store) = store.as_ref()
            && let Err(err) = store
                .put_intent(worktree, cache::gc::unix_now())
                .and_then(|()| store.save_index())
        {
            if cache::store::is_contention(&err) {
                return Err(err);
            }
            log.ln(&format!("[scan] scan intent unavailable: {err:#}"));
        }

        // Incremental preparation: the content manifest,
        // git delta + correctness fallbacks, the impact target set, and the
        // fact-reuse candidates. `full_scan: Some(reason)` falls through to the
        // full pipeline (the correctness reference). The target set drives the fact
        // splice in `run_pipeline`; the per-language spawn verdict
        // (`should_spawn_language`) selects which installed frontends run — only
        // the changed languages' frontends on a changed-tree scan, the present-file
        // languages on a first or forced scan, none on a warm-complete hit.
        //
        // Warm-cache seed: when the shared store already holds a
        // COMPLETE recorded scan for exactly this HEAD, prepare from the recorded
        // manifest and assemble from its re-based facts — no `Manifest::build`, so
        // no full-tree walk. The ordinary `prepare` runs only when the warm probe
        // misses. A `--force` scan gates the probe off outright: the store is never
        // consulted for the reuse decision (the ordinary `prepare` still resolves
        // it to record a baseline).
        let warm = if !force {
            warm_prepared(&project_dir, &apg_root, &git_state, &scan_config)
        } else {
            None
        };
        let warm_complete = warm.is_some();
        // Feed the one captured collection to the incremental/delta preparation so
        // it derives the status half and the current manifest without a second
        // status walk. A failed capture has no collection to pass; fall back to the
        // reference `prepare`, whose own capture fails the same way and lands on the
        // same fail-closed full-scan path.
        let mut incremental = warm.unwrap_or_else(|| match status_collection.as_ref() {
            Some(collection) => incremental::prepare_with_status(
                &project_dir,
                &apg_root,
                &scan_config,
                force,
                collection,
            ),
            None => incremental::prepare(&project_dir, &apg_root, &scan_config, force),
        });
        // Capture the previous database's snapshot once, past the fast-path return
        // and inside the blocking worktree lock: `capture_result` reads over the
        // handle-free live-session request and holds no handle, so the rebuild
        // below can replace `db.lbug` uncontended and no consumer holds a second
        // handle on it.
        incremental.previous = crate::artifacts::PreviousScan::capture_result(&apg_root)?;
        let mut handoff = FrontendHandoff::default();
        let mut reuse_plan: Option<incremental::ReusePlan> = None;
        if let Some(reason) = &incremental.full_scan {
            log.ln(&format!("[scan] {}", reason.describe()));
            // Carry the pinned cache hand-off on the FULL-scan
            // path too, so each frontend's full-scan native-artifact seeding (the
            // Java class surface) is reachable through the CLI. The hand-off value
            // is the checkout's per-worktree toolchain cache root
            // (`<checkout>/apg/.trans/cache`), never the shared fact-store root. A
            // tree outside a git repository has no `apg/` root to resolve against
            // (`FullScanReason::NotAGitRepo`), so the hand-off stays unset — never
            // a fabricated or defaulted cache path.
            if !matches!(reason, delta::FullScanReason::NotAGitRepo) {
                handoff.cache_dir = Some(cache::cache_root(&apg_root));
            }
        } else if warm_complete {
            log.ln(&format!(
            "[scan] warm cache: recorded scan at HEAD — assembling {} file(s) from re-based facts (frontends skipped)",
            incremental.reuse_candidates.len(),
        ));
            // The per-file units are spliced from the store and their languages'
            // scaffolding is replayed from the store's `skipped_langs` set.
            handoff.cache_dir = Some(cache::cache_root(&apg_root));
            reuse_plan = Some(incremental::ReusePlan {
                store_root: incremental.store_root.clone(),
                cache_key: incremental.cache_key.clone(),
                files: incremental
                    .reuse_candidates
                    .iter()
                    .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
                    .collect(),
                reader_root: project_dir.to_string_lossy().into_owned(),
                // Every language is reconstructible from the store; the final set is
                // refilled after the (zero-spawn) loop from the same full cache.
                skipped_langs: languages.iter().cloned().collect(),
            });
        } else {
            log.ln(&format!(
                "[scan] incremental: {} target file(s), {} reusable file(s)",
                incremental.targets_rel.len(),
                incremental.reuse_candidates.len(),
            ));
            // The cache-dir hand-off on every language's argv. The retired
            // per-language target list no longer travels.
            handoff.cache_dir = Some(cache::cache_root(&apg_root));
            reuse_plan = Some(incremental::ReusePlan {
                store_root: incremental.store_root.clone(),
                cache_key: incremental.cache_key.clone(),
                files: incremental
                    .reuse_candidates
                    .iter()
                    .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
                    .collect(),
                reader_root: project_dir.to_string_lossy().into_owned(),
                // Filled from the FINAL target set after the spawn loop.
                skipped_langs: BTreeSet::new(),
            });
        }

        // Each frontend's stderr (progress + compiler diagnostics) is spooled to a
        // per-language temp file, then folded into the log file. On a non-zero
        // exit the tail is also reported to the terminal (SPEC 0.9.1 R1).
        log.ln("Frontend progress -> apg-frontend.log");

        // Startup/overhead ends where the frontend work begins:
        // argument parsing, git state, the version gate, layout discovery, and the
        // incremental preparation all fall in this phase.
        timing.record(timing::Phase::Startup, scan_start.elapsed());
        let frontend_start = std::time::Instant::now();

        // Drain each frontend's stdout to a temp file (spooled to disk, never
        // buffered in memory), then ingest the merged streams. Running them
        // sequentially avoids pipe-backpressure deadlock and matches the old
        // single-frontend behavior. A failing frontend is reported and skipped, not
        // fatal: the remaining languages still produce a graph, and a non-zero exit
        // is aggregated at the end of the run.
        let tmp = temp_dir();
        std::fs::create_dir_all(&tmp).unwrap();
        let multi = languages.len() > 1;
        // One ordered slot per language: each pooled pass writes its spools in
        // place, so a language contributes exactly one stream in `languages` order
        // regardless of worker completion order.
        let mut spools = OrderedSpools::new(&languages);
        let mut failed: Vec<String> = Vec::new();
        // The pool's concurrency bound, resolved once for both passes.
        let frontend_bound = frontend_pool_bound_from_env();

        // Stage 1 selects the installed frontends whose language has a target in
        // the phase's target-language set (`should_spawn_language`): the changed
        // languages on a changed-tree scan, the present-file languages on a first
        // or forced scan, and none on a warm-complete hit (a pure reuse of the
        // recorded row). Stage 2 selects only the cascade and whole-language
        // target languages. The signature early-cutoff is applied AFTER stage 1:
        // the stage-1 stream yields the changed files' new exported signatures,
        // and only a genuine signature change pulls the reverse-dependency closure
        // into stage 2. A body-only change ends after stage 1.
        let mut phase = 1u32;
        let mut targets_rel = incremental.targets_rel.clone();
        // The current phase's target-language set: stage 1 is the changed-tree
        // target set (present-file languages on a first or forced scan), stage 2
        // only the languages of the targets that entered on the cascade (the
        // cascade targets and the whole-language widening).
        let mut phase_targets = if incremental.full_scan.is_some() {
            crate::frontends::present_languages(base_set.iter())
        } else {
            crate::frontends::changed_languages(&targets_rel)
        };
        loop {
            let selected: Vec<String> = languages
                .iter()
                .filter(|lang| {
                    crate::frontends::should_spawn_language(lang, &phase_targets, warm_complete)
                })
                .cloned()
                .collect();
            if !selected.is_empty() {
                // Run only the selected target-language frontends through the pool.
                // `run_frontend_batches` returns its per-language outcomes in
                // `selected` order (worker completion order never leaks), so the
                // timing entries and the failure list are recorded in canonical
                // order; each `FrontendRun` carries the spawn's own elapsed time,
                // measured inside its worker.
                let runs = run_frontend_batches(
                    &selected,
                    frontend_bound,
                    &project_dir,
                    &ignore_paths,
                    multi,
                    &handoff,
                    &tmp,
                    phase,
                    config.as_ref().map(|c| &c.frontends),
                    &mut log,
                )?;
                for (lang, run) in runs {
                    timing.frontend_entries.push((lang.clone(), run.elapsed));
                    match run.spool {
                        // A stage-2 re-run replaces the language's stage-1 spool in
                        // place, so each language contributes exactly one stream (no
                        // duplicate emission / FQN collision).
                        Some(spool) => spools.set(&lang, Some(spool)),
                        // A failed re-spawn never erases that language's good
                        // stage-1 spool: keep it and record the failure.
                        None => failed.push(lang),
                    }
                }
            } else if phase == 1 && warm_complete {
                // Warm-complete hit: a pure reuse of the recorded row, so the pool
                // is driven with ZERO spawns (never a per-language subset).
                for lang in &languages {
                    log.ln(&format!(
                        "[scan] {lang}: recorded scan at HEAD — frontend skipped (warm cache)"
                    ));
                }
            }
            if phase == 2 || incremental.full_scan.is_some() {
                break;
            }
            // Apply the signature early-cutoff using the stage-1 stream.
            let extra = {
                let phase1_lang = if languages.len() == 1 {
                    languages[0].clone()
                } else {
                    languages.join(",")
                };
                let phase1_spools = spools.streams_owned();
                let (phase1_graph, _) = ingest::ingest(
                    scanner_records(&phase1_spools, &git_state),
                    &ingest::IngestOptions {
                        blacklist: &[],
                        language: &phase1_lang,
                        config: config.as_ref(),
                        base: Some(&identity_base),
                        ignore: ignore.as_ref(),
                        stamps: Some(&stamps),
                    },
                    None,
                );
                incremental::extra_cascade_targets(
                    &incremental.store_root,
                    &project_dir,
                    &phase1_graph,
                    &targets_rel,
                )
            };
            if extra.is_empty() {
                break;
            }
            log.ln(&format!(
                "[scan] signature change cascades to {} dependent file(s)",
                extra.len()
            ));
            let cascade = extra;
            targets_rel.extend(cascade.iter().cloned());
            let whole_sql = crate::frontends::whole_language_targets(
                &targets_rel,
                incremental.manifest.entries.keys(),
            );
            // Stage 2 re-spawns only the languages of the cascade targets and the
            // whole-language widening; a stage-1 language with no new target keeps
            // its stage-1 spool.
            let mut stage2_targets = cascade;
            stage2_targets.extend(whole_sql.iter().cloned());
            phase_targets = crate::frontends::changed_languages(&stage2_targets);
            targets_rel.extend(whole_sql);
            phase = 2;
        }
        // The frontend phase covers the whole spawn loop — both the stage-1 pass
        // and any signature-cascade stage-2 re-runs.
        timing.record(timing::Phase::Frontend, frontend_start.elapsed());
        // The final re-emission target set (stage 1 ∪ the signature cascade).
        let targets_rel = targets_rel;
        // Rebuild the reuse plan against the FULL target set, so a cascaded
        // dependent is re-emitted rather than reused from stale facts.
        if incremental.full_scan.is_none() {
            let files: Vec<(String, String, String)> = incremental
                .reuse_candidates
                .iter()
                .filter(|f| !targets_rel.contains(&f.rel))
                .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
                .collect();
            // The languages whose frontend was skipped this scan: every reused
            // language whose frontend the per-language spawn verdict
            // (`should_spawn_language`) does not spawn. Derived from the SAME final
            // target-language set that drove the spawn selection, so the
            // scaffolding replay and the spawn skip can never disagree; a language
            // with any target is spawned and emits its own (fresh) scaffolding.
            //
            // Warm-cache completeness: every configured language
            // was skipped, so EVERY language's scaffolding must be replayed from the
            // store.
            let skipped_langs: BTreeSet<String> = if warm_complete {
                languages.iter().cloned().collect()
            } else {
                let target_languages = crate::frontends::changed_languages(&targets_rel);
                files
                    .iter()
                    .map(|(_, lang, _)| lang)
                    .filter(|lang| {
                        !crate::frontends::should_spawn_language(
                            lang,
                            &target_languages,
                            warm_complete,
                        )
                    })
                    .cloned()
                    .collect()
            };
            reuse_plan = Some(incremental::ReusePlan {
                store_root: incremental.store_root.clone(),
                cache_key: incremental.cache_key.clone(),
                files,
                reader_root: project_dir.to_string_lossy().into_owned(),
                skipped_langs,
            });
        }

        // Merge the streams into one record iterator, with a `lang_switch` record
        // before each language's records so the ingestor classifies and renders
        // each under the right language. A `scan_meta` control record (the git
        // state this scan ran under) leads the whole stream; the ingestor turns it
        // into the DB's `Scan` row.
        //
        // The scanner stream is built by a helper (borrowing the spool paths) so it
        // can be read twice: once for the stage-1 signature pass and once for the
        // real pipeline.
        // Ingest-assembly starts at the universe work below and continues through
        // `run_pipeline`'s own ingestion; the DB build after that in `run_pipeline`
        // is the db-load phase.
        let assembly_start = std::time::Instant::now();

        // The final ordered spool set (stage 2 where it ran), one stream per
        // language in `languages` order. Bound once so the pipeline consumes the
        // same borrowed stream list.
        let spool_streams = spools.streams_owned();
        let records = scanner_records(&spool_streams, &git_state);

        // Cleanup span validation is per-language: keep the single-language value,
        // and disable it (by joining) for mixed scans where the check cannot be
        // attributed per node.
        let cleanup_language = if languages.len() == 1 {
            languages[0].clone()
        } else {
            languages.join(",")
        };

        // The scanned code-FQN universe `ingest_tree` validates `implemented-by`
        // refs against (real → real). A FULL and an INCREMENTAL scan DEFER it to the
        // in-ingest tail: the scanner stream builds the graph once,
        // `ingest::scanned_universe` derives exactly this universe from that graph,
        // and the tail resolves the layer tree against it before the single
        // finalize — the stream is never consumed a second time. The warm path has
        // no tail variant and still derives its own universe up front.
        //
        // FULL-UNIVERSE SEAM: on the incremental path the spool holds only the
        // re-emitted target facts, so a language skipped/emission-filtered this scan
        // would vanish from the graph's universe and `validate_code_refs` would
        // falsely bail `spec drift`. The delta tail derives the FULL universe from
        // the previous database's captured scanned universe (the sole full
        // code-identity source) MINUS the delta's removed FQNs UNION the delta
        // graph's own emitted real code FQNs — never the target-only spool — and
        // unions in the reused files' code FQNs.
        //
        // Warm-cache path: the spool is EMPTY (zero frontends) and
        // a fresh worktree has no local database, so derive the universe from the
        // shared store's re-based facts + module scaffolding — exactly the nodes the
        // warm assembly produces.
        let defer_layers = !warm_complete;
        let scanned_code: Option<BTreeSet<String>> = if warm_complete {
            let warm_langs: BTreeSet<String> = languages.iter().cloned().collect();
            Some(warm_universe(
                &incremental.store_root,
                &incremental.cache_key,
                &incremental.manifest,
                &warm_langs,
            ))
        } else {
            None
        };

        // The incremental delta's universe base, taken before `pipeline_input` moves
        // the captured previous scan into it: the previous database's scanned
        // universe MINUS the delta's removed FQNs (`full_universe` with an empty
        // emitted set). The delta tail unions in the delta graph's own emitted code
        // FQNs and the reused files' universe, exactly as the retired pre-ingest
        // composed it.
        let delta_universe: Option<BTreeSet<String>> =
            if !warm_complete && incremental.full_scan.is_none() {
                Some(incremental::full_universe(&incremental, &BTreeSet::new()))
            } else {
                None
            };

        // The prune of `global.constraint.feedback-follows-its-target`: a Feedback
        // dies with its target, whether the scan saw the whole tree or only a
        // restricted root's delta — a departed FQN is whatever the delta records
        // gone. The config `ignore` list narrows nothing for pruning purposes.
        let mut pruned_feedback = 0usize;
        for file in specs::plan_files(&apg_root)
            .into_iter()
            .chain(specs::trans_mirror_files(&apg_root))
        {
            let records = specs::read_jsonl(&file).unwrap_or_else(|e| panic!("{e:#}"));
            let (kept, removed) = crate::review_cmd::prune_feedback_for_departed_targets(
                &records,
                &incremental.departed_fqns,
            );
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

        // Ingest the durable `apg/layers/` tree into the new-model records,
        // validating pairing / code-refs / constraints (R14/R16) against the
        // scanned graph and the planned-node universe. The full and incremental
        // paths DEFER this to the in-ingest tail below: they need the universe
        // derived from the graph the ingest builds, so resolving it here would mean
        // a second stream pass. The warm path resolves it up front from its
        // pre-derived universe.
        let mut layers_records: Vec<schema::Record> = Vec::new();
        if let Some(scanned_code) = scanned_code.as_ref() {
            layers_records = layers::ingest_tree(&apg_root, scanned_code, &planned)?;
            if !layers_records.is_empty() || !transient_records.is_empty() {
                log.ln(&format!(
                    "Layer tree + transient inputs: {} layer-node records, {} transient records",
                    layers_records.len(),
                    transient_records.len(),
                ));
            }
        }

        // The pipeline input: the store to splice cached facts from and to
        // record the completed scan back into THIS worktree's store rows. The store
        // is ALWAYS recorded (a full scan records the cold baseline the next scan
        // diffs against); only `reuse` is `None` on the full path. Built before the
        // tail so the tail's reused-file union reads the SAME captured previous
        // scan and recorded content key, never a second read.
        let pipeline_input = if incremental.store_root.as_os_str().is_empty() {
            None
        } else {
            Some(incremental::PipelineInput {
                store_root: Some(incremental.store_root.clone()),
                cache_key: incremental.cache_key.clone(),
                scan_root: project_dir.clone(),
                manifest: incremental.manifest.clone(),
                sha: git_state.sha.clone().unwrap_or_default(),
                reuse: reuse_plan.clone(),
                warm: warm_complete,
                previous: incremental.previous,
                // The splice's delete scope and subtraction set are the SAME
                // state that drove the frontend target hand-off: the FINAL
                // target set (stage-1 ∪ the signature cascade) and the delta's
                // removed FQNs. Threaded, never re-derived.
                targets_rel: targets_rel.clone(),
                removed_fqns: incremental.removed_fqns.clone(),
                // The shared recorded content identity the delta was derived from,
                // captured before the completed scan replaced THIS worktree's store
                // scan row — the splice's equivalence guard.
                recorded_content_key: incremental.recorded_content_key.clone(),
            })
        };

        // The deferred spec/plan tail on the full and incremental paths:
        // `layers::ingest_tree` runs inside the single ingest, against the universe
        // `scanned_universe` derives from the graph the scanner stream built, and its
        // records plus the planned transient tail are appended into that same graph
        // before the one finalize. On the incremental path the graph is the DELTA
        // graph, so the tail composes the full universe from the pre-taken base, the
        // delta graph's own emitted code FQNs and the reused files' universe. A
        // layer/spec-identity error propagates out of the pipeline and fails the
        // scan; no partial graph is written.
        let mut authored = layers_records;
        let tail_counts = std::cell::Cell::new((0usize, 0usize));
        let tail: Option<ingest::TailProvider<'_>> = if defer_layers {
            let apg_root = &apg_root;
            let counts = &tail_counts;
            let reuse_plan = reuse_plan.as_ref();
            let previous = pipeline_input.as_ref().and_then(|i| i.previous.as_ref());
            let recorded_key = pipeline_input
                .as_ref()
                .and_then(|i| i.recorded_content_key.as_deref());
            Some(Box::new(
                move |emitted: &ingest::ScannedUniverse| -> anyhow::Result<Vec<schema::Record>> {
                    let layers = match delta_universe {
                        // The full path: the graph IS the whole scan, so its real
                        // code FQNs are the universe.
                        None => layers::ingest_tree(apg_root, emitted, &planned)?,
                        Some(mut universe) => {
                            universe.extend(emitted.iter().cloned());
                            // The reused files' facts are spliced from the shared
                            // store, not re-emitted, so they contribute no delta
                            // graph FQNs. This checkout's previous database can lag
                            // the shared store (another worktree scanned ahead), so
                            // union in the reused units' own code FQNs — otherwise a
                            // reused file newer than the local database would drop
                            // out of the universe and falsely trip `spec drift`.
                            // Skipped when the local seed matches the store and every
                            // reused unit is already in the local database (the
                            // one-file rescan's O(files) decode). The store and its
                            // one `FactProbe` batch are loaded eagerly, before
                            // `reuse_universe_needed` is called, whenever a reuse plan
                            // exists; an empty (or unreadable) index makes every
                            // reused file count as having a recorded unit, so each
                            // one is checked against `previous.scanned` and the union
                            // runs only if some reused file is missing from the
                            // local database.
                            if let Some(plan) = reuse_plan {
                                let store = cache::FactStore::at(plan.store_root.clone()).load();
                                let probe = store.probe_batch();
                                if incremental::reuse_universe_needed(
                                    previous,
                                    previous.and_then(|p| p.content_key.as_deref()),
                                    recorded_key,
                                    &plan.files,
                                    |lang, rel, oid| {
                                        probe.is_empty()
                                            || probe.has_unit(lang, rel, oid, &plan.cache_key)
                                    },
                                ) {
                                    universe.extend(reuse_universe(
                                        &plan.store_root,
                                        &plan.cache_key,
                                        &plan.files,
                                        &plan.skipped_langs,
                                    ));
                                }
                            }
                            layers::ingest_tree(apg_root, &universe, &planned)?
                        }
                    };
                    counts.set((layers.len(), transient_records.len()));
                    Ok(layers.into_iter().chain(transient_records).collect())
                },
            ))
        } else {
            authored.extend(transient_records);
            None
        };

        let records = records.chain(authored);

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
        // database build (splice or full load) through the worktree's live
        // session: `run_pipeline_impl` sends the `rebuild-scan` request on the
        // session's single connection. The fence above ensured that session
        // before taking `specs.lock`, so the request attaches without a
        // startup lock; a direct `LockOrderRefusal` propagates out of the
        // pipeline to the fence's drop/re-ensure/re-run retry. A first scan (no
        // `db.lbug`) and a held `RebuildGuard` run the in-process reference.
        let pipeline_timings = if defer_layers {
            crate::pipeline::run_pipeline_impl(
                records,
                &[],
                &[],
                &cleanup_language,
                config.as_ref(),
                pipeline_input.as_ref(),
                Some(&identity_base),
                &mut log,
                Some(&mut progress),
                None,
                tail,
                Some(&stamps),
            )?
        } else {
            crate::run_pipeline(
                records,
                &[],
                &[],
                &cleanup_language,
                config.as_ref(),
                pipeline_input.as_ref(),
                Some(&identity_base),
                &mut log,
                Some(&mut progress),
                Some(&stamps),
            )?
        };
        // The deferred tail's record counts are known only once the ingest has
        // resolved the layer tree against the graph it built.
        if defer_layers {
            let (layer_records, transient) = tail_counts.get();
            if layer_records > 0 || transient > 0 {
                log.ln(&format!(
                "Layer tree + transient inputs: {layer_records} layer-node records, {transient} transient records"
            ));
            }
        }
        // The record commit returned inside `run_pipeline`: clear the intent in its
        // own transaction, then run the collector in the collector's own — never
        // inside the record transaction. Both are best-effort cache hygiene: a
        // failure leaves the intent to its grace period and never fails the scan.
        // Clearing before the frontend-failure bail below is right because a partial
        // graph is still recorded.
        if let Some(store) = store.as_ref() {
            if let Err(err) = store
                .remove_intent(worktree)
                .and_then(|()| store.save_index())
            {
                log.ln(&format!("[scan] scan intent clear skipped: {err:#}"));
            }
            if let Err(err) = cache::gc::collect(
                &store.root,
                cache::gc::unix_now(),
                cache::gc::INTENT_GRACE_SECS,
            ) {
                log.ln(&format!("[scan] fact collection skipped: {err:#}"));
            }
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
                "{} frontend(s) failed to scan (partial graph written): {}",
                failed.len(),
                failed.join(", ")
            );
        }
        Ok(())
    })
}
