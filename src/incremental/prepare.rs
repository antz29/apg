use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::cache::{
    CacheKey, FactSetView, FactStore, LanguageFactSet, Manifest, ScanConfigKey, worktree_id,
};
use crate::delta::{self, Delta, FullScanReason, ScanRecord};
use crate::git::{RepoStatusSource, StatusCollection, StatusSource};
use crate::graph::{Graph, NodeKind};
use crate::impact::depindex::rel;
use crate::impact::{DepIndex, OverloadIndex, SignatureMap, signatures_of_graph};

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

/// The durable orchestration state persisted under the store root.
#[derive(Debug, Clone, Default)]
pub struct State {
    /// Checkout-relative forward dependency edges `(dependent, dependency)`.
    pub dep_edges_rel: Vec<(String, String)>,
    /// Checkout-relative file → exported signature set.
    pub signatures: SignatureMap,
    /// Checkout-relative overload groups.
    pub overloads: OverloadIndex,
}

/// Postcard-decodes a stored row, falling back to the type's default when the
/// row is absent or undecodable (a cache miss).
fn decode_or_default<T: serde::de::DeserializeOwned + Default>(bytes: Option<Vec<u8>>) -> T {
    bytes
        .and_then(|b| postcard::from_bytes(&b).ok())
        .unwrap_or_default()
}

impl State {
    /// Loads this worktree's state from the redb deps/signatures/overloads
    /// rows (empty when absent/unreadable).
    pub fn load(root: &Path, scan_root: &Path) -> State {
        let store = FactStore::at(root.to_path_buf()).load();
        let id = worktree_id(scan_root);
        State {
            dep_edges_rel: decode_or_default(store.deps(id)),
            signatures: decode_or_default(store.signatures(id)),
            overloads: decode_or_default(store.overloads(id)),
        }
    }

    /// Persists this worktree's state into the redb deps/signatures/overloads
    /// rows in one committed transaction.
    pub fn save(&self, root: &Path, scan_root: &Path) -> anyhow::Result<()> {
        let store = FactStore::at(root.to_path_buf()).load();
        let id = worktree_id(scan_root);
        store.put_deps(id, &postcard::to_allocvec(&self.dep_edges_rel)?)?;
        store.put_signatures(id, &postcard::to_allocvec(&self.signatures)?)?;
        store.put_overloads(id, &postcard::to_allocvec(&self.overloads)?)?;
        store.save_index()
    }

    /// Derives the state from a freshly assembled full graph, keyed
    /// checkout-relative under `root` (the scan root the graph was built for).
    pub fn from_graph(graph: &Graph, root: &Path) -> State {
        let index = DepIndex::from_graph(graph);
        State {
            dep_edges_rel: index.edges_rel(root),
            signatures: signatures_of_graph(graph, root),
            overloads: OverloadIndex::from_graph(graph, root),
        }
    }

    /// Merges a target-only `delta_graph` into this persisted state.
    ///
    /// The delta graph carries only the target files' re-emitted facts, so each
    /// target's dependency, signature and overload entries are replaced from
    /// it, while the unchanged files' entries survive untouched. A
    /// `(dependent, target)` edge from an unchanged file survives as long as the
    /// delta graph still carries that target, and is dropped only when the
    /// dependency file was deleted or renamed away.
    ///
    /// A delta edge may target a symbol that lives only in an unchanged file
    /// (the finalizer deliberately leaves such a cross-cut edge dangling), so
    /// the edge endpoints resolve through the delta graph's located nodes first
    /// and then through the pre-merge signatures — that is what keeps a target's
    /// dependency on the unchanged tree in the merged index.
    pub fn merge_delta(
        &mut self,
        delta_graph: &Graph,
        root: &Path,
        targets_rel: &BTreeSet<String>,
    ) {
        let delta_signatures = signatures_of_graph(delta_graph, root);
        let delta_overloads = OverloadIndex::from_graph(delta_graph, root);

        // FQN → declaring file for the delta's edges: the delta graph's located
        // nodes first, then the PRE-MERGE signatures so an edge whose far
        // endpoint lives only in an unchanged file still yields its dependency.
        // A target's declarations are authoritative in the delta graph, so its
        // stale pre-merge FQNs never resolve — a symbol the delta removed must
        // not resurrect a dependency through the persisted copy.
        //
        // Also the target files the delta graph still carries (a File node): a
        // target it no longer carries was deleted or renamed away.
        let mut file_of: BTreeMap<String, String> = BTreeMap::new();
        let mut carried: BTreeSet<String> = BTreeSet::new();
        for (fqn, node) in &delta_graph.nodes {
            match node.kind {
                NodeKind::File => {
                    let path = node
                        .location
                        .as_ref()
                        .map(|l| l.path.to_string_lossy().into_owned())
                        .unwrap_or_else(|| fqn.clone());
                    let path = rel(root, &path);
                    file_of.insert(fqn.clone(), path.clone());
                    carried.insert(path);
                }
                NodeKind::Struct | NodeKind::Function => {
                    if let Some(loc) = &node.location {
                        file_of.insert(fqn.clone(), rel(root, &loc.path.to_string_lossy()));
                    }
                }
                _ => {}
            }
        }
        for (file, sigs) in &self.signatures {
            if targets_rel.contains(file) {
                continue;
            }
            for sig in sigs {
                file_of
                    .entry(sig.fqn.clone())
                    .or_insert_with(|| file.clone());
            }
        }
        carried.extend(delta_signatures.keys().cloned());
        carried.extend(delta_overloads.file_scopes.keys().cloned());

        // The target files' outgoing dependencies, resolved with the augmented
        // endpoint map above (the rest of the DepIndex rule: both endpoints known,
        // no self-edge, the dependent is a target).
        let mut delta_edges: BTreeSet<(String, String)> = BTreeSet::new();
        let mut add_edge = |from: &str, to: &str| {
            let (Some(dependent), Some(dependency)) = (file_of.get(from), file_of.get(to)) else {
                return;
            };
            if dependent == dependency
                || dependent.is_empty()
                || dependency.is_empty()
                || !targets_rel.contains(dependent)
            {
                return;
            }
            delta_edges.insert((dependent.clone(), dependency.clone()));
        };
        for (from, to) in &delta_graph.calls {
            add_edge(from, to);
        }
        for (from, to) in &delta_graph.uses {
            add_edge(from, to);
        }
        for (from, to, _) in &delta_graph.unresolved_calls {
            add_edge(from, to);
        }
        for (from, to) in &delta_graph.unresolved_uses {
            add_edge(from, to);
        }
        for (from, to) in &delta_edges {
            carried.insert(from.clone());
            carried.insert(to.clone());
        }

        // Dependency edges: drop each target's own entries and the entries
        // whose dependency was deleted/renamed away, then add the delta graph's
        // (sorted, deduped exactly like `DepIndex::edges_rel`).
        let mut edges: BTreeSet<(String, String)> = self
            .dep_edges_rel
            .iter()
            .filter(|(from, to)| {
                !targets_rel.contains(from) && !(targets_rel.contains(to) && !carried.contains(to))
            })
            .cloned()
            .collect();
        edges.extend(delta_edges.iter().cloned());
        self.dep_edges_rel = edges.into_iter().collect();

        // The touched overload scopes and the retired target FQNs (the
        // pre-merge declarations the delta no longer makes), read before the
        // signature map is replaced.
        let mut touched: BTreeSet<String> = BTreeSet::new();
        let mut retired: BTreeSet<String> = BTreeSet::new();
        for target in targets_rel {
            if let Some(scopes) = self.overloads.file_scopes.get(target) {
                touched.extend(scopes.iter().cloned());
            }
            if let Some(old) = self.signatures.get(target) {
                let new = delta_signatures.get(target);
                for sig in old {
                    if sig.kind == "function" && new.is_none_or(|n| !n.contains(sig)) {
                        retired.insert(sig.fqn.clone());
                    }
                }
            }
            if let Some(scopes) = delta_overloads.file_scopes.get(target) {
                touched.extend(scopes.iter().cloned());
            }
        }

        // Signatures: replace each target's entry. A still-existing target with
        // no declarations contributes none, exactly like `signatures_of_graph`.
        self.signatures
            .retain(|path, _| !targets_rel.contains(path));
        for (path, sigs) in &delta_signatures {
            if targets_rel.contains(path) {
                self.signatures.insert(path.clone(), sigs.clone());
            }
        }

        // Overload scopes: keep every non-target member, drop the target files'
        // retired FQNs, add the delta's — sorted, so a repeated merge is
        // idempotent.
        for scope in &touched {
            let mut members: BTreeSet<String> = self
                .overloads
                .scopes
                .get(scope)
                .map(|fqns| fqns.iter().cloned().collect())
                .unwrap_or_default();
            members.retain(|fqn| !retired.contains(fqn));
            if let Some(new) = delta_overloads.scopes.get(scope) {
                members.extend(new.iter().cloned());
            }
            if members.is_empty() {
                self.overloads.scopes.remove(scope);
            } else {
                self.overloads
                    .scopes
                    .insert(scope.clone(), members.into_iter().collect());
            }
        }

        // File → scopes: replace each target's entry (again, an empty set is not
        // a `from_graph` entry, so only a delta-carried file installs one).
        for target in targets_rel {
            self.overloads.file_scopes.remove(target);
            if let Some(scopes) = delta_overloads.file_scopes.get(target) {
                self.overloads
                    .file_scopes
                    .insert(target.clone(), scopes.clone());
            }
        }
    }
}

/// The per-scan incremental preparation. `full_scan: Some(reason)` means the
/// caller MUST run the full pipeline and ignore `targets`/`reuse` — the
/// correctness fallbacks fire.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub store_root: PathBuf,
    pub cache_key: CacheKey,
    pub full_scan: Option<FullScanReason>,
    /// The re-emission target set (checkout-relative): changed files ∪ the
    /// reverse-dependency closure over the cached dep index ∪ overload peers.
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
    /// The FINAL re-emission target set (checkout-relative): changed
    /// files ∪ the signature-cascade reverse-dependency closure ∪ overload
    /// peers. This is the splice's delete scope — it is threaded
    /// through, never re-derived. Empty on a full-scan fallback.
    pub targets_rel: BTreeSet<String>,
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

/// The departure set the feedback prune consumes, derived from a recorded
/// baseline: every FQN the recorded signature map attributes to a recorded path
/// the current manifest no longer carries, plus that path as a `File` FQN when
/// [`scan_root_is_identity_base`].
fn departed_against(
    recorded: Option<&Manifest>,
    state: &State,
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
        if let Some(sigs) = state.signatures.get(rel) {
            departed.extend(sigs.iter().map(|s| s.fqn.clone()));
        }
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
/// signature map are read only to populate [`Prepared::departed_fqns`], the
/// feedback prune's departure set — never a reuse decision.
///
/// The signature early cutoff uses the persisted signature map: a changed file
/// whose byte edit did not alter its exported signature does **not** pull its
/// reverse dependencies; its own facts are still re-emitted.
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
    if force {
        let manifest = manifest_of(scan_root);
        let recorded = Manifest::load(&store_root, scan_root);
        let state = State::load(&store_root, scan_root);
        let departed_fqns = departed_against(recorded.as_ref(), &state, &manifest, scan_root);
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
        // recorded manifest/signature map are read only for the prune's
        // departure set.
        let recorded = Manifest::load(&store_root, scan_root);
        let state = State::load(&store_root, scan_root);
        let departed_fqns = departed_against(recorded.as_ref(), &state, &manifest, scan_root);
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

    let state = State::load(&store_root, scan_root);

    // Stage-1 target set: the changed files ∪ their overload peers. The
    // reverse-dependency closure is computed AFTER phase 1 by
    // [`extra_cascade_targets`], driven by the phase-1 stream's exported
    // signature delta — the signature early cutoff. This
    // function does NOT cascade on bytes alone.
    let mut targets_rel = changed_rel.clone();
    for f in &changed_rel {
        targets_rel.extend(state.overloads.peer_files(f));
    }

    // The per-language fact-set view: each language's observed files (the
    // current manifest entries, repo-relative path -> blob OID, outside the
    // tool-owned layout and `.terraform` trees) beside its whole stored fact
    // set read under one probe snapshot (absent when the store holds none).
    let mut observed_files: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (rel, oid) in &manifest.entries {
        // The tool-owned top-level `apg/` layout mirrors
        // `warm::tool_owned_layout` (private): the structural scanner prunes
        // it and the ingestor blacklists it, so it never carries a fact unit
        // and must enter neither set; likewise a `.terraform`-segment path.
        if pruned_path(rel) {
            continue;
        }
        observed_files
            .entry(language_of(rel).to_string())
            .or_default()
            .insert(rel.clone(), oid.clone());
    }
    let store = FactStore::at(store_root.clone()).load();
    let fact_sets: BTreeMap<String, LanguageFactSet> = {
        let probe = store.probe_batch();
        observed_files
            .keys()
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
    // enter neither set. The promotion lands BEFORE the whole-language sql
    // target extension and the full-scan decision so both see it.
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

    // The sql stream is whole-project: any .sql/.sqlproj change re-targets
    // every tracked .sql file (a removed one stays here as delete scope).
    let sql_targets =
        crate::frontends::whole_language_targets(&targets_rel, manifest.entries.keys());
    targets_rel.extend(sql_targets);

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
    // target and observed language sets map through `language_of` plus
    // `manifest_language`, bucketed, exactly like the verdict, so the replay and
    // the spawn skip never disagree. The `inputs_digest` file-set spelling
    // (language bucket, tool-owned layout pruned) matches pass 2b's read. A
    // record attesting no root (a legacy row) keeps the existing contract.
    {
        let configured: BTreeSet<&str> = config
            .languages
            .iter()
            .map(|l| crate::frontends::language_bucket(l))
            .collect();
        let target_languages = crate::frontends::changed_languages(&targets_rel);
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
        return Prepared {
            store_root,
            cache_key,
            full_scan: Some(FullScanReason::NoPreviousDatabase),
            targets_rel: BTreeSet::new(),
            changed_rel: BTreeSet::new(),
            removed_fqns: BTreeSet::new(),
            departed_fqns: departed_against(recorded.as_ref(), &state, &manifest, scan_root),
            reuse_candidates: Vec::new(),
            manifest,
            recorded_content_key: None,
            previous: None,
        };
    }

    // The whole-language sql target extension above only EXTENDS `targets_rel`,
    // so a sql file that the store reports complete would stay a reuse candidate
    // as well as a target. Restore the invariant the driver relies on: a target
    // is re-emitted, never spliced.
    reuse_candidates.retain(|f| !targets_rel.contains(&f.rel));

    // Removed FQNs: every FQN the recorded signature map attributes to a
    // removed/renamed-away file (the full-universe subtraction half).
    let mut removed_fqns: BTreeSet<String> = BTreeSet::new();
    for rel in &deleted {
        if let Some(sigs) = state.signatures.get(rel) {
            for s in sigs {
                removed_fqns.insert(s.fqn.clone());
            }
        }
    }
    for (old, _new) in &git_delta.renamed {
        if let Some(sigs) = state.signatures.get(old) {
            for s in sigs {
                removed_fqns.insert(s.fqn.clone());
            }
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

/// The signature early cutoff, applied after the phase-1
/// re-emission: given the phase-1 assembled graph and the stage-1 target set,
/// return the **additional** files the reverse-dependency closure must pull in.
///
/// A stage-1 file whose exported signature changed (compared to the stored
/// signature map) seeds the cascade; a body-only change does not. Returns
/// checkout-relative paths outside `stage1` that depend (transitively) on a
/// signature-changed file.
pub fn extra_cascade_targets(
    store_root: &Path,
    scan_root: &Path,
    phase1_graph: &Graph,
    stage1: &BTreeSet<String>,
) -> BTreeSet<String> {
    let state = State::load(store_root, scan_root);
    // The phase-1 graph's signatures, keyed checkout-relative.
    let new_sigs = signatures_of_graph(phase1_graph, scan_root);
    // Signature-changed stage-1 files: compare only the stage-1 entries (files
    // outside the stage-1 set were not re-emitted, so their signatures are
    // unchanged by definition).
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for rel in stage1 {
        match (state.signatures.get(rel), new_sigs.get(rel)) {
            (None, Some(_)) => {
                changed.insert(rel.clone());
            }
            (Some(old), Some(new)) if old != new => {
                changed.insert(rel.clone());
            }
            (Some(_), None) => {
                // The file's units vanished (removed/renamed away).
                changed.insert(rel.clone());
            }
            _ => {}
        }
    }
    if changed.is_empty() {
        return BTreeSet::new();
    }
    let index = crate::impact::dep_index_rel(&state.dep_edges_rel);
    let closure = index.reverse_closure(&changed);
    closure
        .into_iter()
        .filter(|f| !stage1.contains(f))
        .collect()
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
