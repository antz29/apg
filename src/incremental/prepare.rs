use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::cache::{
    CacheKey, FactProbe, FactSetView, FactStore, LanguageFactSet, Manifest, ScanConfigKey,
};
use crate::delta::{self, Delta, FullScanReason, ScanRecord};
use crate::git::{RepoStatusSource, StatusCollection, StatusSource};

use super::language::language_of;

/// One reusable file: a fact unit to splice into the assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReuseFile {
    /// Absolute path in the current worktree.
    pub abs: String,
    /// Checkout-relative path (the cross-worktree identity).
    pub rel: String,
    /// The content OID of the current bytes.
    pub oid: String,
    /// The language the unit was produced as.
    pub lang: String,
}

/// The per-scan incremental preparation. `full_scan: Some(reason)` means the
/// caller MUST run the full pipeline and ignore `targets`/`reuse` — the
/// correctness fallbacks fire.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub store_root: PathBuf,
    pub cache_key: CacheKey,
    pub full_scan: Option<FullScanReason>,
    /// The re-emission target set (checkout-relative): the changed files
    /// (added, modified, removed) plus every observed file of a targeted
    /// language.
    pub targets_rel: BTreeSet<String>,
    /// The changed files (checkout-relative).
    pub changed_rel: BTreeSet<String>,
    /// FQNs that disappeared with the delta's removed/renamed-away files — the
    /// subtraction half of the full-universe seam.
    pub removed_fqns: BTreeSet<String>,
    /// The feedback prune's complete departure set: every code FQN and `File`
    /// FQN the scan no longer carries (a deleted or renamed-away source file).
    /// Populated on the delta path and on every full-scan return that resolved a
    /// store; consumed only by the prune on whole-tree and restricted scans
    /// alike, never the shared [`Self::removed_fqns`].
    pub departed_fqns: BTreeSet<String>,
    /// The checkout-relative files that are byte-identical to the prior scan
    /// and outside the target set — the fact-reuse candidates.
    pub reuse_candidates: Vec<ReuseFile>,
    /// The current content manifest (path → blob OID), built with the prepare
    /// so the pipeline can record it without re-walking the tree.
    pub manifest: Manifest,
    /// The content-identity key of the recorded scan the delta was derived from
    /// (`ScanRecord::content_key`), captured BEFORE the completed scan
    /// overwrites this worktree's store scan row. The splice is eligible
    /// only when the LOCAL
    /// seed DB's own recorded key equals this — otherwise another worktree's
    /// scan advanced the shared state past this worktree's DB and seeding would
    /// publish a DB that is not a full rebuild (see
    /// [`crate::splice::seed_checked`]).
    pub recorded_content_key: Option<String>,
    /// The previous worktree database's snapshot — the recorded `scanned` /
    /// `planned` code universes, the code kinds, and the Agent records —
    /// captured once per scan. `None` until the scan assigns that single
    /// capture, and when the database is absent, unreadable, or carries
    /// pending state. Threaded to the pipeline's consumers (the full-universe
    /// base, splice eligibility, the seed's authored identity) so they never
    /// open a second handle.
    pub previous: Option<crate::artifacts::PreviousScan>,
}

/// The owned reuse plan `run_pipeline` consumes: the store root, the cache key,
/// and the file units to splice. Owned (not borrowed) so the pipeline call site
/// can pass `None` on the full path.
#[derive(Debug, Clone)]
pub struct ReusePlan {
    pub store_root: PathBuf,
    pub cache_key: CacheKey,
    /// `(checkout-relative path, language, blob OID)` per reusable file.
    pub files: Vec<(String, String, String)>,
    /// The current scan root the cached units are re-based onto.
    pub reader_root: String,
    /// The languages whose frontend is skipped entirely this scan — any
    /// language the `should_spawn_language` per-language verdict skips (a
    /// changed-tree scan spawns only the languages owning a changed, added or
    /// removed file; a warm-complete hit spawns none). Their module
    /// scaffolding is replayed from the store into the assembled graph — the
    /// SAME per-language verdict the spawn skip uses, never re-derived.
    pub skipped_langs: BTreeSet<String>,
}

impl ReusePlan {
    /// Builds the ingest-level [`crate::ingest::Reuse`] view from a loaded
    /// store.
    pub fn reuse<'a>(&'a self, store: &'a FactStore) -> crate::ingest::Reuse<'a> {
        crate::ingest::Reuse {
            store,
            cache_key: &self.cache_key,
            files: self.files.clone(),
            reader_root: self.reader_root.clone(),
            skipped_langs: self.skipped_langs.clone(),
        }
    }
}

/// The complete incremental input `run_pipeline` needs to (a) splice cached
/// facts into the assembly and (b) record the just-completed scan back
/// into the shared store. `None` on a caller that does not maintain the store
/// (the hermetic test harness).
#[derive(Debug, Clone)]
pub struct PipelineInput {
    /// The shared store root, or `None` when the scan is not in a git repo.
    pub store_root: Option<PathBuf>,
    pub cache_key: CacheKey,
    /// The scan root the manifest/graph were built for (absolute).
    pub scan_root: PathBuf,
    /// The current content manifest (path → blob OID).
    pub manifest: Manifest,
    /// The commit sha the scan ran at (empty when not a git repo).
    pub sha: String,
    /// The fact-reuse plan for the assembly (`None` on a full scan).
    pub reuse: Option<ReusePlan>,
    /// The assembly discriminator: `true` only when the warm-cached path
    /// completed for this scan, so `run_pipeline` keeps `ingest_with_reuse` +
    /// `splice_cached`; `false` selects the ordinary full/incremental assembly.
    pub warm: bool,
    /// The previous database's snapshot ([`Prepared::previous`]), captured once
    /// by the caller and carried here so `ingest_delta`, `finalize_delta_graph`,
    /// the universe-aware cleanup and the digest never re-open `db.lbug`.
    pub previous: Option<crate::artifacts::PreviousScan>,
    /// The FINAL re-emission target set (checkout-relative): the changed files
    /// plus every observed file of a targeted language. This is the splice's
    /// delete scope — it is threaded through, never re-derived. Empty on a
    /// full-scan fallback.
    pub targets_rel: BTreeSet<String>,
    /// The changed/added/removed paths the delta was derived from (checkout-
    /// relative) — the manifest-claim input of the spawn selection. Empty on a
    /// full-scan fallback.
    pub changed_rel: BTreeSet<String>,
    /// The code FQNs that disappeared with the delta (the subtraction half of
    /// the full-universe seam). The splice detaches them even when
    /// their file path lies outside `targets_rel`. Empty on a full-scan
    /// fallback.
    pub removed_fqns: BTreeSet<String>,
    /// The content-identity key of the recorded scan the delta was derived from
    /// (`ScanRecord::content_key`), captured before the completed scan
    /// overwrites the shared store. `None` on a full-scan fallback and on a
    /// pre-hardening record; the splice refuses a seed that does not
    /// match this key.
    pub recorded_content_key: Option<String>,
}

/// True when the scan root IS the repository identity base
/// ([`crate::git::repo_rel`]), so a scan-root-relative manifest path is also its
/// repo-relative `File` FQN.
fn scan_root_is_identity_base(scan_root: &Path) -> bool {
    std::fs::canonicalize(scan_root).is_ok_and(|root| root == crate::git::repo_rel(scan_root))
}

/// Every struct/function FQN the stored file unit for `rel` declares, when the
/// recorded manifest names its OID and the store holds the unit.
fn stored_code_fqns(
    recorded: &Manifest,
    probe: &FactProbe,
    cache_key: &CacheKey,
    rel: &str,
) -> BTreeSet<String> {
    let Some(oid) = recorded.oid(rel) else {
        return BTreeSet::new();
    };
    let Some((frag, _)) = probe.candidate(language_of(rel), rel, oid, cache_key) else {
        return BTreeSet::new();
    };
    frag.nodes
        .into_iter()
        .filter(|n| matches!(n.kind.as_str(), "struct" | "function"))
        .map(|n| n.fqn)
        .collect()
}

/// The departure set the feedback prune consumes, derived from a recorded
/// baseline: every struct/function FQN the stored file unit of a recorded path
/// the current manifest no longer carries declares, plus that path as a `File`
/// FQN when [`scan_root_is_identity_base`].
fn departed_against(
    recorded: Option<&Manifest>,
    probe: &FactProbe,
    cache_key: &CacheKey,
    current: &Manifest,
    scan_root: &Path,
) -> BTreeSet<String> {
    let Some(recorded) = recorded else {
        return BTreeSet::new();
    };
    let file_fqn = scan_root_is_identity_base(scan_root);
    let mut departed = BTreeSet::new();
    for rel in recorded.entries.keys() {
        if current.entries.contains_key(rel) {
            continue;
        }
        if file_fqn {
            departed.insert(rel.clone());
        }
        departed.extend(stored_code_fqns(recorded, probe, cache_key, rel));
    }
    departed
}

/// Prepares the incremental scan: computes the delta + fallbacks, the changed
/// set, the re-emission target set, the removed-FQN set, the prune's departure
/// set, and the reusable-file list.
///
/// `force` is the caller's from-scratch request (`apg scan --force`): it
/// returns the full-scan [`Prepared`] with [`FullScanReason::Forced`] and no
/// reuse candidate, so the shared fact store is never consulted for the reuse
/// decision (the recorded scan record and the delta are not read). The store
/// root is still resolved (the completed rebuild records a fresh baseline
/// there) and the current manifest is still built; the recorded manifest and
/// the stored file units are read only to populate [`Prepared::departed_fqns`],
/// the feedback prune's departure set — never a reuse decision.
///
/// This is the standalone reference: it captures its own [`StatusCollection`]
/// through the scan's one status walk, then delegates to
/// [`prepare_with_status`].
pub fn prepare(scan_root: &Path, apg_root: &Path, config: &ScanConfigKey, force: bool) -> Prepared {
    let status = git2::Repository::discover(apg_root)
        .ok()
        .and_then(|repo| RepoStatusSource::scan(&repo).capture());
    prepare_impl(scan_root, apg_root, config, force, status.as_ref())
}

/// The collection-fed [`prepare`]: the same outputs, but the delta's status
/// half and the current manifest both derive from the caller's already-captured
/// [`StatusCollection`] — no second status walk and no whole-tree manifest
/// walk. The recorded scan row and recorded manifest are still loaded from the
/// shared store exactly as [`prepare`] loads them.
pub fn prepare_with_status(
    scan_root: &Path,
    apg_root: &Path,
    config: &ScanConfigKey,
    force: bool,
    status: &StatusCollection,
) -> Prepared {
    prepare_impl(scan_root, apg_root, config, force, Some(status))
}

/// The languages this scan targets because their stored fact set is absent or
/// incomplete against their observed files: the pure per-language targeting
/// decision over the injected fact-set view
/// ([`crate::cache::target_languages`]). A language with a complete stored fact
/// set is reused and absent from the result. Pure — no store, git or
/// filesystem read; the view carries every language's stored set and observed
/// files.
pub fn prepare_language_targets(view: &FactSetView) -> BTreeSet<String> {
    crate::cache::target_languages(view)
}

fn prepare_impl(
    scan_root: &Path,
    apg_root: &Path,
    config: &ScanConfigKey,
    force: bool,
    status: Option<&StatusCollection>,
) -> Prepared {
    let cache_key = CacheKey::compute(config);
    // Built-in-pruned paths never carry a fact unit or a declaration: the
    // tool-owned top-level `apg/` layout, and any `.terraform` directory (in
    // any letter case) the frontends prune.
    let pruned_path = |rel: &str| {
        rel == "apg"
            || rel.starts_with("apg/")
            || rel
                .split('/')
                .any(|seg| seg.eq_ignore_ascii_case(".terraform"))
    };
    // The current manifest: from the caller's one collection when it supplied
    // one, else the standalone whole-tree/index capture.
    let manifest_of = |root: &Path| match status {
        Some(collection) => Manifest::from_status(root, collection),
        None => Manifest::build(root),
    };
    let store_root = match FactStore::resolve(apg_root) {
        Ok(s) => s.root,
        Err(_) => {
            // Not a git repository: no store, so nothing is recorded or reused,
            // but the walked manifest still lists the tree's files (the sql
            // stream's universe).
            return Prepared {
                store_root: PathBuf::new(),
                cache_key,
                full_scan: Some(FullScanReason::NotAGitRepo),
                targets_rel: BTreeSet::new(),
                changed_rel: BTreeSet::new(),
                removed_fqns: BTreeSet::new(),
                departed_fqns: BTreeSet::new(),
                reuse_candidates: Vec::new(),
                manifest: manifest_of(scan_root),
                recorded_content_key: None,
                previous: None,
            };
        }
    };
    let store = FactStore::at(store_root.clone()).load();
    if force {
        let manifest = manifest_of(scan_root);
        let recorded = Manifest::load(&store_root, scan_root);
        let probe = store.probe_batch();
        let departed_fqns =
            departed_against(recorded.as_ref(), &probe, &cache_key, &manifest, scan_root);
        return Prepared {
            store_root,
            cache_key,
            full_scan: Some(FullScanReason::Forced),
            targets_rel: BTreeSet::new(),
            changed_rel: BTreeSet::new(),
            removed_fqns: BTreeSet::new(),
            departed_fqns,
            reuse_candidates: Vec::new(),
            manifest,
            recorded_content_key: None,
            previous: None,
        };
    }
    // The content identity the delta is derived from, captured BEFORE the
    // completed scan rewrites this worktree's store scan row: the
    // splice seeds the LOCAL db.lbug and must refuse it when its own recorded
    // key differs — another worktree scanned in between.
    let recorded_content_key = ScanRecord::load(&store_root, scan_root).and_then(|r| r.content_key);
    // The delta: the caller's collection when it supplied one, else the
    // standalone capture the reference path performs.
    let plan = match status {
        Some(collection) => {
            delta::plan_with_status(apg_root, Some(&store_root), config, collection)
        }
        None => delta::plan(apg_root, Some(&store_root), config),
    };
    let manifest = manifest_of(scan_root);
    if let Some(reason) = plan.full_scan {
        // A full scan still records its manifest/facts on completion (the cold
        // baseline the next scan diffs against); only reuse is disabled. The
        // recorded manifest and stored file units are read only for the prune's
        // departure set.
        let recorded = Manifest::load(&store_root, scan_root);
        let probe = store.probe_batch();
        let departed_fqns =
            departed_against(recorded.as_ref(), &probe, &cache_key, &manifest, scan_root);
        return Prepared {
            store_root,
            cache_key,
            full_scan: Some(reason),
            targets_rel: BTreeSet::new(),
            changed_rel: BTreeSet::new(),
            removed_fqns: BTreeSet::new(),
            departed_fqns,
            reuse_candidates: Vec::new(),
            manifest,
            recorded_content_key: None,
            previous: None,
        };
    }

    let recorded = Manifest::load(&store_root, scan_root);
    let manifest_delta = recorded
        .as_ref()
        .map(|m| m.diff(&manifest))
        .unwrap_or_default();
    let git_delta: Delta = plan.delta.unwrap_or_default();

    // Changed set: manifest add/modify/remove (working tree vs recorded) ∪ the
    // git delta (which also carries committed changes and renames).
    let mut changed_rel: BTreeSet<String> = manifest_delta.changed();
    changed_rel.extend(git_delta.changed());

    // Deleted files: recorded but no longer present, or removed by the delta.
    let deleted: BTreeSet<String> = manifest_delta
        .removed
        .iter()
        .chain(
            git_delta
                .removed
                .iter()
                .filter(|p| !manifest.entries.contains_key(*p)),
        )
        .cloned()
        .collect();

    // The re-emission target set starts as the changed files (adds, modifies
    // and removes). A targeted language's observed files are promoted into it
    // below; there is no reverse-dependency cascade.
    let mut targets_rel = changed_rel.clone();

    // The per-language fact-set view over every language in play: each
    // language's observed files (the current manifest entries, repo-relative
    // path -> blob OID, outside the tool-owned layout and `.terraform` trees),
    // plus an empty observed map for a manifest-claimed language owning none
    // (`manifest_language`), beside its whole stored fact set read under one
    // probe snapshot (absent when the store holds none).
    let mut observed_files: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut languages_in_play: BTreeSet<String> = BTreeSet::new();
    for (rel, oid) in &manifest.entries {
        // The tool-owned top-level `apg/` layout mirrors
        // `warm::tool_owned_layout` (private): the structural scanner prunes
        // it and the ingestor blacklists it, so it never carries a fact unit
        // and must enter neither set; likewise a `.terraform`-segment path.
        if pruned_path(rel) {
            continue;
        }
        let lang = language_of(rel);
        observed_files
            .entry(lang.to_string())
            .or_default()
            .insert(rel.clone(), oid.clone());
        languages_in_play.insert(lang.to_string());
        if let Some(manifest) = crate::incremental::manifest_language(rel) {
            languages_in_play.insert(manifest.to_string());
        }
    }
    for lang in &languages_in_play {
        observed_files.entry(lang.clone()).or_default();
    }
    let fact_sets: BTreeMap<String, LanguageFactSet> = {
        let probe = store.probe_batch();
        languages_in_play
            .iter()
            .filter_map(|lang| {
                probe
                    .language_fact_set(lang, &cache_key)
                    .map(|set| (lang.clone(), set))
            })
            .collect()
    };
    let view = FactSetView {
        fact_sets,
        observed: observed_files,
    };
    let target_langs = prepare_language_targets(&view);

    // Reuse candidates: files present in the CURRENT manifest that are byte-
    // identical to the recorded OID and outside the target set. A language whose
    // stored fact set is absent or incomplete is a scan target: every observed
    // file of that language is promoted into the target set and its frontend
    // re-emits it — the whole-language completeness `warm::warm_prepared`
    // enforces. A language with no running frontend (`config.languages`) is a
    // permanent phantom target exactly like the tool-owned layout, so its files
    // enter neither set. The promotion lands BEFORE the full-scan decision so
    // it sees it.
    let mut reuse_candidates = Vec::new();
    if let Some(recorded) = &recorded {
        for (rel, oid) in &manifest.entries {
            if pruned_path(rel) || targets_rel.contains(rel) || deleted.contains(rel) {
                continue;
            }
            let lang = language_of(rel);
            if target_langs.contains(lang) {
                let bucket = crate::frontends::language_bucket(lang);
                if config
                    .languages
                    .iter()
                    .any(|l| crate::frontends::language_bucket(l) == bucket)
                {
                    targets_rel.insert(rel.clone());
                }
                continue;
            }
            let Some(prev_oid) = recorded.oid(rel) else {
                continue; // new-but-not-changed cannot happen; be conservative
            };
            if prev_oid != oid {
                continue;
            }
            reuse_candidates.push(ReuseFile {
                abs: absolute(scan_root, rel),
                rel: rel.clone(),
                oid: oid.clone(),
                lang: lang.to_string(),
            });
        }
    }

    // A language whose scaffolding record cannot reconstruct exactly its
    // observed input set cannot be replayed when its frontend is skipped: a
    // missing record leaves pass 2b inserting a `Language` root and modules
    // nothing attests, a present record that omits a declaration its own reused
    // units carry replays an incomplete language, a record whose recorded
    // Language set is foreign or partial (another root attested, a module not
    // rooted at its language, a `Language -> Module` edge naming another root)
    // replays the wrong Language set, and a reused unit naming a language root
    // as an unresolved target shadows that root (pass 2b admits the placeholder
    // first and never replaces a present node). Promote every one of its
    // observed files into the target set so its frontend runs and re-emits (and
    // re-records) that language — the prepare-side analog of
    // `warm::warm_prepared`'s record fallback. Only a language the per-language
    // spawn verdict (`should_spawn_language`) skips is checked/replayed; the
    // target-language set is the changed/removed paths' `changed_languages`
    // (with their manifest claims) plus each target file's own `language_of`
    // bucket, and the observed set maps through `language_of` plus
    // `manifest_language`, bucketed, so the replay and the spawn skip never
    // disagree. The `inputs_digest` file-set spelling
    // (language bucket, tool-owned layout pruned) matches pass 2b's read. A
    // record attesting no root (a legacy row) keeps the existing contract.
    {
        let configured: BTreeSet<&str> = config
            .languages
            .iter()
            .map(|l| crate::frontends::language_bucket(l))
            .collect();
        // The spawn rule: the changed/removed languages' manifest claims plus
        // each target file's own `language_of` bucket — a promoted target file
        // never contributes a manifest claim.
        let target_languages = {
            let mut languages = crate::frontends::changed_languages(&changed_rel);
            languages.extend(
                targets_rel
                    .iter()
                    .map(|rel| crate::frontends::language_bucket(language_of(rel)).to_string()),
            );
            languages
        };
        let observed = crate::frontends::present_languages(
            manifest.entries.keys().filter(|rel| !pruned_path(rel)),
        );
        // Every language root a reused unit names as an unresolved target: one
        // whole-language read of each reused language's stored units, restricted
        // to that language's reused candidates' `(rel, oid)`.
        let mut shadowed: BTreeSet<String> = BTreeSet::new();
        let mut reused_by_lang: BTreeMap<&str, BTreeSet<(&str, &str)>> = BTreeMap::new();
        for f in &reuse_candidates {
            reused_by_lang
                .entry(f.lang.as_str())
                .or_default()
                .insert((f.rel.as_str(), f.oid.as_str()));
        }
        let probe = store.probe_batch();
        for (cand_lang, keys) in &reused_by_lang {
            for (frag, _) in probe.language_unit_fragments(cand_lang, &cache_key) {
                if keys.contains(&(frag.rel_path.as_str(), frag.blob_oid.as_str())) {
                    shadowed.extend(
                        frag.nodes
                            .into_iter()
                            .filter(|n| n.kind == "unresolved")
                            .map(|n| n.fqn),
                    );
                }
            }
        }
        for lang in &observed {
            if !configured.contains(lang.as_str())
                || crate::frontends::should_spawn_language(lang, &target_languages, false)
            {
                continue;
            }
            let record = view
                .fact_sets
                .get(lang)
                .and_then(|fs| fs.scaffolding.as_ref());
            let reproducible = !shadowed.contains(lang)
                && record.is_some_and(|record| {
                    let prefix = format!("{lang}.");
                    // Rooted at this language: its own root (the legacy
                    // spelling of a root module) or a `<lang>.`-prefixed FQN.
                    let rooted = |fqn: &str| fqn == lang.as_str() || fqn.starts_with(&prefix);
                    (record.languages.iter().all(|l| l == lang)
                        && record.modules.iter().all(|m| rooted(m))
                        && record
                            .language_edges
                            .iter()
                            .all(|(from, to)| from == lang && rooted(to)))
                        && {
                            let files: Vec<(String, String, String)> = reuse_candidates
                                .iter()
                                .filter(|f| {
                                    crate::frontends::language_bucket(&f.lang) == lang.as_str()
                                })
                                .map(|f| (f.rel.clone(), f.lang.clone(), f.oid.clone()))
                                .collect();
                            crate::warm::record_reproduces_language_modules(
                                lang,
                                &record.modules,
                                &files,
                                &store,
                                &cache_key,
                            )
                        }
                });
            if !reproducible {
                targets_rel.extend(
                    manifest
                        .entries
                        .keys()
                        .filter(|rel| {
                            !pruned_path(rel) && {
                                let bucket = crate::frontends::language_bucket(language_of(rel));
                                bucket == lang.as_str()
                                    || crate::incremental::manifest_language(rel).is_some_and(|m| {
                                        crate::frontends::language_bucket(m) == lang.as_str()
                                    })
                            }
                        })
                        .cloned(),
                );
            }
        }
    }

    // FULL-UNIVERSE SEAM: the incremental path derives the full
    // code-FQN universe from the PREVIOUS database. With a non-empty target set
    // the frontends emission-filter, so the target-only spool would shrink the
    // universe (and `validate_code_refs` would falsely bail `spec drift`) — the
    // task body pins "no usable previous database ⇒ full scan". An absent
    // `db.lbug`, an unreadable one, or one carrying pending state (a dirty row
    // or a pending-removal identity, `db_has_pending_state`'s fail-closed
    // answer) therefore full-scans: no legacy-pending or stale row may seed a splice.
    // An EMPTY target set emits every fact (no filter), so the full spool is
    // already the universe and reuse stays available.
    let previous_db = apg_root.join(crate::specs::TRANS).join("db.lbug");
    if !targets_rel.is_empty()
        && (!previous_db.exists() || crate::artifacts::db::db_has_pending_state(apg_root))
    {
        let probe = store.probe_batch();
        let departed_fqns =
            departed_against(recorded.as_ref(), &probe, &cache_key, &manifest, scan_root);
        return Prepared {
            store_root,
            cache_key,
            full_scan: Some(FullScanReason::NoPreviousDatabase),
            targets_rel: BTreeSet::new(),
            changed_rel: BTreeSet::new(),
            removed_fqns: BTreeSet::new(),
            departed_fqns,
            reuse_candidates: Vec::new(),
            manifest,
            recorded_content_key: None,
            previous: None,
        };
    }

    // A language whose scaffolding record could not reconstruct was promoted
    // into `targets_rel` above after the reuse candidates were collected.
    // Restore the invariant the driver relies on: a target is re-emitted, never
    // spliced.
    reuse_candidates.retain(|f| !targets_rel.contains(&f.rel));

    // Removed FQNs: every struct/function FQN the stored unit of a
    // removed/renamed-away file declares (the full-universe subtraction half),
    // derived from the recorded manifest's OID and the stored file units.
    let mut removed_fqns: BTreeSet<String> = BTreeSet::new();
    if let Some(recorded) = &recorded {
        let probe = store.probe_batch();
        for rel in deleted
            .iter()
            .chain(git_delta.renamed.iter().map(|(old, _)| old))
        {
            removed_fqns.extend(stored_code_fqns(recorded, &probe, &cache_key, rel));
        }
    }

    // The feedback prune's departure set: the removed FQNs plus, when the scan
    // root IS the repository identity base, each departed path as its `File` FQN
    // (the scan-root-relative path is then the repo-relative identity). Consumed
    // by every scan's prune, restricted or whole-tree.
    let mut departed_fqns = removed_fqns.clone();
    if scan_root_is_identity_base(scan_root) {
        departed_fqns.extend(deleted.iter().cloned());
        departed_fqns.extend(git_delta.renamed.iter().map(|(old, _)| old.clone()));
    }

    Prepared {
        store_root,
        cache_key,
        full_scan: None,
        targets_rel,
        changed_rel,
        removed_fqns,
        departed_fqns,
        reuse_candidates,
        manifest,
        recorded_content_key,
        previous: None,
    }
}

/// The full-universe seam: the complete code-FQN universe
/// `layers::ingest_tree` validates authored `implemented-by` targets against, on
/// the incremental path. Derived from the previous database's captured scanned
/// universe MINUS the delta's removed FQNs UNION the delta's emitted real code
/// FQNs — never from the target-only spool. The base is
/// `Prepared.previous`'s snapshot, the single read `cmd_scan` took, so no file
/// under an `apg/` root is read here.
pub fn full_universe(prepared: &Prepared, emitted_fqns: &BTreeSet<String>) -> BTreeSet<String> {
    let mut universe: BTreeSet<String> = prepared
        .previous
        .as_ref()
        .map(|p| p.scanned.clone())
        .unwrap_or_default();
    for f in &prepared.removed_fqns {
        universe.remove(f);
    }
    universe.extend(emitted_fqns.iter().cloned());
    universe
}

/// Whether the delta path must union the reused facts' code FQNs
/// (`crate::warm::reuse_universe`) into [`full_universe`]. Returns `false` only
/// when (a) a previous database was captured, (b) its content key and the
/// shared record's key match under `crate::splice::seed::seed_key_matches`
/// (both present and equal), and (c) every reused file with a recorded fact
/// unit (`has_unit(lang, rel, oid)`) has its checkout-relative path — its File
/// FQN — in `previous.scanned`. These are checked in that order, and the check
/// stops at the first uncovered file. Check (c) tests the in-memory
/// `previous.scanned` seed first and only probes the store (`has_unit`) for a
/// file the local seed does not hold, so a seed that already covers every
/// reused file costs no store lookup. Otherwise it returns `true`.
///
/// `false` means the local database holds the File of every reused file that
/// has a recorded unit. Because it was built from the same tree content, it also
/// holds the code FQNs and module scaffolding those units carry. Equal content
/// keys alone are not enough: a key folds only the HEAD sha and the status
/// entries, not the scan config. The scan config is the opaque `frontends.<id>`
/// option maps folded into `CacheKey::compute`, so a local database built with a
/// different `frontends` map than the shared record's scan may lack those units'
/// FQNs, and check (c) finds them missing.
///
/// Edge cases:
/// - A reused file with no recorded unit adds nothing to `reuse_universe`, so it
///   is not checked.
/// - When the scan root is below the git toplevel, a File FQN differs from the
///   checkout-relative path, so the function returns `true` (the fail-safe
///   direction).
/// - Frontend options are not detected here: they live in the `frontends.<id>`
///   maps folded into `CacheKey::compute`, not in the seed or content key.
///
/// The result only gates the `implemented-by` universe, never a graph row. No
/// filesystem, no database.
pub fn reuse_universe_needed(
    previous: Option<&crate::artifacts::PreviousScan>,
    local_seed_key: Option<&str>,
    recorded_key: Option<&str>,
    reused_files: &[(String, String, String)],
    has_unit: impl Fn(&str, &str, &str) -> bool,
) -> bool {
    let Some(previous) = previous else {
        return true;
    };
    if !crate::splice::seed::seed_key_matches(local_seed_key, recorded_key) {
        return true;
    }
    reused_files
        .iter()
        .any(|(rel, lang, oid)| !previous.scanned.contains(rel) && has_unit(lang, rel, oid))
}

/// The absolute path of a checkout-relative path.
pub fn absolute(root: &Path, rel: &str) -> String {
    if Path::new(rel).is_absolute() {
        rel.to_string()
    } else {
        root.join(rel).to_string_lossy().into_owned()
    }
}
