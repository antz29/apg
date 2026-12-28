use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::cache::{
    CacheKey, FactSetView, FactStore, FileFragment, FileIndex, LanguageFactSet, Manifest,
    ModuleScaffolding, fact_set_replacement_decision, target_languages,
};
use crate::delta::ScanRecord;
use crate::graph::Graph;

use super::language::language_of;

/// Records the just-completed scan into the shared store: replaces each
/// emitted language's fact set wholesale (file units, module scaffolding and
/// language refs), and writes the new manifest, the scan record and the
/// portable indexes.
///
/// `targets_rel` is the FINAL re-emission target set (checkout-relative)
/// — the SAME set the full-store assembly scanned, threaded through and never
/// re-derived. `delta` is the explicit delta-mode discriminator, chosen
/// independently of `targets_rel.is_empty()`: on the delta path each emitted
/// language's stored fact set is replaced wholesale from the target-only graph
/// while a skipped language's stored set is left untouched; on a full scan each
/// emitted language's fact set is replaced wholesale from the complete graph.
/// A path the assembled graph does not carry is skipped — a stale unit would be
/// a correctness bug, not a saving.
///
/// This function's work ends at the one record commit
/// ([`FactStore::save_index`]). The post-commit hand-off is the **scan driver's**
/// (`cmd_scan`): after `run_pipeline_impl` returns it clears this scan's intent —
/// written before the reuse read — in its own transaction, then runs the
/// reachability collector ([`crate::cache::gc::collect`]) in the collector's
/// own, so the ingest-assembly window performs no whole-store collection. Both
/// are best-effort — the scan is already durably recorded by then.
#[allow(clippy::too_many_arguments)]
pub fn record(
    store_root: &Path,
    cache_key: &CacheKey,
    scan_root: &Path,
    graph: &Graph,
    manifest: &Manifest,
    sha: &str,
    targets_rel: &BTreeSet<String>,
    delta: bool,
) -> anyhow::Result<()> {
    let writer_root = scan_root.to_string_lossy().into_owned();
    let mut store = FactStore::at(store_root.to_path_buf()).load();
    let id = manifest.worktree_id();
    // The delta path writes only the changed refs rows, so it diffs against the
    // stored refs — read here too, before the first write holds the gate.
    let stored_refs = if delta {
        store.refs(id)
    } else {
        BTreeMap::new()
    };

    let full_scan = !delta;
    // Replace each emitted language's stored fact set wholesale inside this same
    // held write transaction: every superseded unit, scaffolding body and ref of
    // that language is dropped and its emitted facts written in their place,
    // while every other language's stored fact set is untouched.
    replace_language_fact_sets(
        &mut store,
        cache_key,
        &writer_root,
        scan_root,
        graph,
        manifest,
        targets_rel,
        full_scan,
    )?;
    if full_scan {
        store.put_refs(id, &manifest.entries)?;
    } else {
        let stored = Manifest {
            root: manifest.root.clone(),
            entries: stored_refs,
        };
        let delta = stored.diff(manifest);
        let mut upserts: BTreeMap<String, String> = BTreeMap::new();
        for rel in delta.added.union(&delta.modified) {
            if let Some(oid) = manifest.entries.get(rel) {
                upserts.insert(rel.clone(), oid.clone());
            }
        }
        store.apply_refs(id, &upserts, &delta.removed)?;
    }
    store.register_worktree(id, &manifest.root)?;

    // The scan record (the next scan's baseline).
    let record = ScanRecord {
        sha: sha.to_string(),
        cache_key: cache_key.clone(),
        manifest: manifest.clone(),
        // The same content-identity key the DB `Scan` row carries (this scan's
        // `scan_meta`), so the next scan can verify its LOCAL seed against the
        // shared record before the full-store assembly.
        content_key: graph
            .nodes
            .get(crate::schema::SCAN_HEAD)
            .and_then(|n| n.content_key.clone()),
    };
    store.put_scan(id, &postcard::to_allocvec(&record)?)?;

    // ONE commit: the replaced language fact sets, refs/registry and the scan
    // row land together. The scan driver clears the intent and
    // runs the collector after `run_pipeline_impl` returns (the hand-off stays out of
    // this commit and out of the measured ingest-assembly window).
    store.save_index()?;
    Ok(())
}

/// Replaces, in the held record transaction, the stored fact set of every
/// language this run emitted facts for: its file units, module scaffolding and
/// language refs are dropped and rewritten from the emitted facts wholesale, so
/// no superseded entry survives, while every other language's fact set is left
/// untouched. On a full scan a language whose stored fact set already equals the
/// emitted one is skipped (a warm replay persists nothing), while a present but
/// poisoned record is replaced from the complete graph; a language targeted on
/// the delta path whose files all departed has its stored set dropped. Nothing
/// commits here — the writes join [`record`]'s one transaction, committed by
/// [`FactStore::save_index`].
#[allow(clippy::too_many_arguments)]
fn replace_language_fact_sets(
    store: &mut FactStore,
    cache_key: &CacheKey,
    writer_root: &str,
    scan_root: &Path,
    graph: &Graph,
    manifest: &Manifest,
    targets_rel: &BTreeSet<String>,
    full_scan: bool,
) -> anyhow::Result<()> {
    // The per-file fact units for every located file in the assembled graph,
    // grouped by language, derived from ONE per-file index rather than an
    // `O(F*(N+E))` per-file graph scan.
    let index = FileIndex::build(graph);
    let mut files: BTreeSet<String> = BTreeSet::new();
    for node in graph.nodes.values() {
        if let Some(loc) = &node.location {
            files.insert(loc.path.to_string_lossy().into_owned());
        }
    }
    // The graph's located-file identity is repo-relative while the manifest keys
    // are scan-root-relative: on a restricted scan root (`scan a`) strip the scan
    // root's repo-relative prefix (`a/`) before looking the file up, falling back
    // to the checkout-relative path when the prefix does not apply.
    let scan_prefix = std::fs::canonicalize(scan_root).ok().and_then(|root| {
        let base = crate::git::repo_rel(scan_root);
        root.strip_prefix(&base)
            .ok()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
    });
    let mut fragments: BTreeMap<String, Vec<FileFragment>> = BTreeMap::new();
    let mut units: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for abs in &files {
        let rel = scan_prefix
            .as_deref()
            .and_then(|prefix| Path::new(abs).strip_prefix(prefix).ok())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| crate::cache::rel_path_of(scan_root, abs));
        let Some(oid) = manifest.oid(&rel) else {
            continue;
        };
        let lang = language_of(rel.as_str()).to_string();
        let frag = FileFragment::from_index(&index, abs, &rel, oid, &lang);
        units
            .entry(lang.clone())
            .or_default()
            .insert(rel.clone(), oid.to_string());
        fragments.entry(lang).or_default().push(frag);
    }

    // The emitted scaffolding, run through the delta normalizer with an EMPTY
    // stored baseline: a scanner run replaces a language's stored scaffolding
    // wholesale from its emitted extraction instead of merging into the stored
    // record.
    let scaffolding: BTreeMap<String, ModuleScaffolding> =
        ModuleScaffolding::extract(graph, scan_root)
            .into_iter()
            .map(|(lang, extracted)| {
                (
                    lang,
                    merge_scaffolding(ModuleScaffolding::default(), &extracted, targets_rel),
                )
            })
            .collect();

    // The languages this run emitted facts for: the graph's located-file
    // languages, any language its extraction roots, and — on the delta path — the
    // languages of the re-emission targets, so a language whose files all
    // departed has its stored fact set dropped rather than left behind.
    let mut languages: BTreeSet<String> = units.keys().cloned().collect();
    languages.extend(scaffolding.keys().cloned());
    if !full_scan {
        languages.extend(
            targets_rel
                .iter()
                .map(|rel| language_of(rel.as_str()).to_string()),
        );
    }

    // The observed file set per language: the manifest entries the language
    // owns outside the pruned tool layout and `.terraform` trees — the same set
    // its scaffolding digest hashes.
    let observed: BTreeMap<String, BTreeMap<String, String>> = languages
        .iter()
        .map(|lang| {
            let entries = manifest
                .entries
                .iter()
                .filter(|(rel, _)| {
                    *rel != "apg"
                        && !rel.starts_with("apg/")
                        && !rel
                            .split('/')
                            .any(|seg| seg.eq_ignore_ascii_case(".terraform"))
                        && language_of(rel.as_str()) == lang.as_str()
                })
                .map(|(rel, oid)| (rel.clone(), oid.clone()))
                .collect();
            (lang.clone(), entries)
        })
        .collect();

    // The stored fact sets for those languages, read together under ONE shared
    // read snapshot before the first write replaces any of them; an absent set
    // is absent from the view and therefore targeted.
    let mut fact_sets: BTreeMap<String, LanguageFactSet> = BTreeMap::new();
    {
        let probe = store.probe_batch();
        for lang in &languages {
            if let Some(stored) = probe.language_fact_set(lang, cache_key) {
                fact_sets.insert(lang.clone(), stored);
            }
        }
    }
    let view = FactSetView {
        fact_sets,
        observed,
    };

    // Wholesale replacement per target language: the language's whole stored set
    // is dropped first (every superseded unit, scaffolding and ref), then the
    // emitted set is written in its place. On a full scan a language whose
    // stored fact set already equals the emitted one is skipped (a warm replay
    // emits the stored facts, so it persists nothing), while a genuine full
    // rebuild replaces a present record even when it is structurally complete
    // but poisoned; on the delta path the decision table judges completeness
    // against the observed files.
    let targets: BTreeSet<String> = if full_scan {
        languages
            .iter()
            .filter(|lang| {
                let emitted = LanguageFactSet {
                    lang: (*lang).clone(),
                    units: units.get(*lang).cloned().unwrap_or_default(),
                    scaffolding: scaffolding.get(*lang).cloned(),
                    refs: view.observed.get(*lang).cloned().unwrap_or_default(),
                };
                view.fact_sets.get(*lang) != Some(&emitted)
            })
            .cloned()
            .collect()
    } else {
        target_languages(&view)
    };
    for lang in targets {
        let emitted = LanguageFactSet {
            lang: lang.clone(),
            units: units.get(&lang).cloned().unwrap_or_default(),
            scaffolding: scaffolding.get(&lang).cloned(),
            refs: view.observed.get(&lang).cloned().unwrap_or_default(),
        };
        let replacement = fact_set_replacement_decision(&lang, &emitted, &view);
        store.drop_language_fact_set(&lang, cache_key)?;
        if let Some(frags) = fragments.get(&lang) {
            for frag in frags {
                store.put(frag, writer_root, cache_key)?;
            }
        }
        if let Some(scaf) = &replacement.fact_set.scaffolding {
            let digest = ModuleScaffolding::inputs_digest(&lang, &manifest.entries);
            store.put_scaffolding(&lang, scaf, cache_key, &digest)?;
        }
        store.put_language_refs(&lang, cache_key, &replacement.fact_set.refs)?;
    }
    Ok(())
}

/// Replaces every language's stored module scaffolding with the extraction of
/// the just-completed **non-warm full scan**, under the digest of the file set
/// that scan observed, in its own store transaction.
///
/// A full scan's graph is complete (spawned languages emit their full
/// scaffolding), so a record already present for exactly these inputs is
/// written over rather than kept — [`record`] then replaces each emitted
/// language's fact set wholesale from the same graph. The caller invokes this
/// immediately before [`record`] on a non-warm full scan.
///
/// The whole replacement is one commit: a failure leaves the store's committed
/// state untouched (the held transaction never commits), so the caller skips
/// [`record`] and the next scan takes the full-scan fallback instead of
/// reusing a partially replaced baseline.
pub fn replace_scaffolding(
    store_root: &Path,
    cache_key: &CacheKey,
    scan_root: &Path,
    graph: &Graph,
    manifest: &Manifest,
) -> anyhow::Result<()> {
    let store = FactStore::at(store_root.to_path_buf()).load();
    for (lang, extracted) in &ModuleScaffolding::extract(graph, scan_root) {
        let digest = ModuleScaffolding::inputs_digest(lang, &manifest.entries);
        store.put_scaffolding(lang, extracted, cache_key, &digest)?;
    }
    store.save_index()?;
    Ok(())
}

/// Merges one language's delta extraction into its stored scaffolding.
///
/// A stored module is **retired** only when its recorded `files` list is
/// non-empty, every one of those files is a re-emitted target, and the delta no
/// longer carries the module — the target file(s) were deleted or renamed away.
/// A module with a surviving non-target file, and one whose `files` entry is
/// unknown or empty (a legacy record), is kept: an undecidable module is never
/// dropped. The delta's `modules`/`edges`/`languages`/`language_edges` are
/// unioned in and the `files` maps are unioned per module, then the record is
/// normalized exactly as [`ModuleScaffolding::extract`] — sorted, deduped, and
/// with every edge/file entry scoped to the modules it carries.
fn merge_scaffolding(
    mut stored: ModuleScaffolding,
    delta: &ModuleScaffolding,
    targets_rel: &BTreeSet<String>,
) -> ModuleScaffolding {
    let delta_modules: BTreeSet<&str> = delta.modules.iter().map(String::as_str).collect();
    let retired: BTreeSet<String> = stored
        .modules
        .iter()
        .filter(|m| {
            !delta_modules.contains(m.as_str())
                && stored.files.get(*m).is_some_and(|files| {
                    !files.is_empty() && files.iter().all(|f| targets_rel.contains(f))
                })
        })
        .cloned()
        .collect();

    stored.modules.retain(|m| !retired.contains(m));
    stored.modules.extend(delta.modules.iter().cloned());
    stored.files.retain(|m, _| !retired.contains(m));
    for (m, files) in &delta.files {
        stored
            .files
            .entry(m.clone())
            .or_default()
            .extend(files.iter().cloned());
    }
    stored
        .edges
        .retain(|(a, b)| !retired.contains(a) && !retired.contains(b));
    stored.edges.extend(delta.edges.iter().cloned());
    stored.languages.extend(delta.languages.iter().cloned());
    stored
        .language_edges
        .extend(delta.language_edges.iter().cloned());

    stored.modules.sort();
    stored.modules.dedup();
    let modules: BTreeSet<String> = stored.modules.iter().cloned().collect();
    stored.edges.sort();
    stored.edges.dedup();
    stored
        .edges
        .retain(|(a, b)| modules.contains(a) && modules.contains(b));
    stored.languages.sort();
    stored.languages.dedup();
    stored.language_edges.sort();
    stored.language_edges.dedup();
    stored
        .language_edges
        .retain(|(_, module)| modules.contains(module));
    stored.files.retain(|m, _| modules.contains(m));
    for files in stored.files.values_mut() {
        files.sort();
        files.dedup();
    }
    stored
}
