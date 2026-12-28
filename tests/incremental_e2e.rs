mod common;

use apg::cache::{FactStore, FileFragment, worktree_id};
use apg::delta::ScanRecord;
use apg::graph::{Graph, Node, NodeKind};
use apg::incremental::*;
use apg::testutil::located;
use std::collections::BTreeSet;

/// An empty manifest rooted at `root`: the per-worktree store key derives from
/// the root, so a fixture record must carry a real checkout root.
fn rooted_manifest(root: &std::path::Path) -> apg::cache::Manifest {
    apg::cache::Manifest {
        root: root.to_string_lossy().into_owned(),
        entries: Default::default(),
    }
}

/// The code identities a scan's database carries — the oracle a warm assembly
/// must reproduce. Read from `db.lbug`, never a JSONL export.
fn code_identities(dir: &std::path::Path) -> BTreeSet<String> {
    let db_path = dir.join("apg/.trans/db.lbug");
    let db = lbug::Database::new(&db_path, apg::testutil::fixture_db_config().read_only(true))
        .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
    let conn = lbug::Connection::new(&db).unwrap();
    let mut ids = BTreeSet::new();
    for (label, property) in [
        ("Module", "fqn"),
        ("File", "fqn"),
        ("Struct", "path"),
        ("Function", "path"),
    ] {
        let (_, rows) = apg::artifacts::probe::query_rows(
            &conn,
            &format!("MATCH (n:{label}) RETURN n.{property}"),
        )
        .unwrap();
        ids.extend(rows.into_iter().filter_map(|row| row.into_iter().next()));
    }
    ids
}

/// e2e tier -- real I/O: these tests stage temp dirs, write state files and
/// run real libgit2 operations. Each is `#[ignore]`d, so a plain `cargo
/// test` never runs one; the only entry point is the named guard
/// `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/state files/git/database); run via cargo test-e2e"]
    fn no_previous_export_forces_full_scan_only_when_filtering() {
        // Eligibility is the previous DATABASE rule (feedback-92), asserted
        // where `prepare` decides it: with a non-empty target set an absent
        // `db.lbug`, an unreadable one, or one carrying pending state (a dirty
        // row or a pending-removal identity) forces the full scan — no
        // unusable previous database may seed the full-universe seam. The target
        // set is now driven by whole-language fact-set completeness: the `record`
        // helper models a complete fact set (units, refs and its own rooted
        // scaffolding) for every language the manifest observes, so
        // `prepare_language_targets` over the fact-set view targets no language
        // and an unchanged tree keeps an EMPTY target set — its full spool is
        // already the universe, so reuse stays available despite the absent
        // database; a clean database keeps the ordinary delta.
        use apg::cache::{CacheKey, Manifest, ModuleScaffolding, ScanConfigKey};
        use apg::delta::{FullScanReason, ScanRecord};
        use std::collections::BTreeMap;

        let config = ScanConfigKey {
            languages: vec!["go".into()],
            ..Default::default()
        };
        let key = CacheKey::compute(&config);

        // A fresh scratch git repo per case, so the four previous-database
        // states cannot leak into each other. An EMPTY recorded manifest makes
        // the unrecorded `a.go` a changed target; the recorded manifest is
        // supplied per case.
        let fixture = |tag: &str| {
            let dir =
                std::env::temp_dir().join(format!("apg-previous-db-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let repo_dir = dir.join("repo");
            std::fs::create_dir_all(&repo_dir).unwrap();
            let repo = git2::Repository::init(&repo_dir).unwrap();
            {
                let mut cfg = repo.config().unwrap();
                cfg.set_str("user.name", "apg test").unwrap();
                cfg.set_str("user.email", "t@example.com").unwrap();
            }
            std::fs::write(repo_dir.join(".gitignore"), "apg/.trans/\n").unwrap();
            std::fs::write(repo_dir.join("a.go"), "package a\n").unwrap();
            let mut index = repo.index().unwrap();
            index
                .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
                .unwrap();
            index.write().unwrap();
            let tree_id = index.write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            let sig = repo.signature().unwrap();
            let sha = repo
                .commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
                .unwrap()
                .to_string();

            let apg_root = repo_dir.join("apg");
            std::fs::create_dir_all(&apg_root).unwrap();
            let store = FactStore::resolve(&apg_root).unwrap().root;
            (dir, repo_dir, apg_root, store, sha)
        };
        let record = |store: &std::path::Path, sha: &str, manifest: Manifest| {
            std::fs::create_dir_all(store).unwrap();
            manifest.save(store).unwrap();
            // Model a COMPLETE whole-language fact set for every language the
            // recorded manifest observes: a file unit and a language-refs row
            // per observed file, and a rooted module-scaffolding record keyed on
            // that language's own observed file set. `prepare`'s whole-language
            // completeness decision (`language_fact_set_complete` /
            // `prepare_language_targets`) then targets none of them, so a skipped
            // language is reused rather than promoted into the target set (the
            // empty-manifest cases record no language; their current tree still
            // differs from the empty recorded manifest, so the delta targets it).
            let mut facts = FactStore::at(store.to_path_buf()).load();
            let mut by_lang: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
            for (rel, oid) in &manifest.entries {
                let lang = language_of(rel).to_string();
                by_lang
                    .entry(lang.clone())
                    .or_default()
                    .insert(rel.clone(), oid.clone());
                let frag = FileFragment {
                    rel_path: rel.clone(),
                    blob_oid: oid.clone(),
                    lang,
                    ..Default::default()
                };
                facts.put(&frag, &manifest.root, &key).unwrap();
            }
            // Each observed language's refs and its own rooted scaffolding under
            // that language's input digest, so the fact set is complete as a
            // whole and the skipped-language replay check finds configured `go`
            // reproducible.
            for (lang, files) in &by_lang {
                facts.put_language_refs(lang, &key, files).unwrap();
                let scaffolding = if lang == "go" {
                    ModuleScaffolding {
                        modules: vec!["go.a".into()],
                        languages: vec!["go".into()],
                        language_edges: vec![("go".into(), "go.a".into())],
                        ..Default::default()
                    }
                } else {
                    ModuleScaffolding {
                        languages: vec![lang.clone()],
                        ..Default::default()
                    }
                };
                facts
                    .put_scaffolding(
                        lang,
                        &scaffolding,
                        &key,
                        &ModuleScaffolding::inputs_digest(lang, &manifest.entries),
                    )
                    .unwrap();
            }
            facts.save_index().unwrap();
            ScanRecord {
                sha: sha.to_string(),
                cache_key: key.clone(),
                manifest,
                content_key: None,
            }
            .save(store)
            .unwrap();
        };

        // (1) No `db.lbug` at all + a non-empty target set: there is no
        // previous database to derive the full universe from, so the scan
        // full-scans.
        {
            let (dir, repo_dir, apg_root, store, sha) = fixture("no-db");
            record(&store, &sha, rooted_manifest(&repo_dir));

            let prepared = prepare(&repo_dir, &apg_root, &config, false);
            assert!(
                matches!(prepared.full_scan, Some(FullScanReason::NoPreviousDatabase)),
                "an absent previous database with a non-empty target set must full-scan: {:?}",
                prepared.full_scan
            );
            assert!(
                prepared.targets_rel.is_empty(),
                "the fallback must clear the target set: {:?}",
                prepared.targets_rel
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // (2) `db.lbug` carrying a dirty row + a non-empty target set: an
        // admitted-but-unsaved row must never seed the splice — the
        // pending-state half of the same rule.
        {
            let (dir, repo_dir, apg_root, store, sha) = fixture("dirty-db");
            record(&store, &sha, rooted_manifest(&repo_dir));
            apg::testutil::touch_db(&apg_root);
            {
                let db = apg::artifacts::ArtifactDb::open(&apg_root).unwrap();
                db.conn()
                    .unwrap()
                    .query(
                        "CREATE (n:Requirement {fqn: 'requirements.requirement.probe', updated: 1})",
                    )
                    .unwrap();
            }

            let prepared = prepare(&repo_dir, &apg_root, &config, false);
            assert!(
                matches!(prepared.full_scan, Some(FullScanReason::NoPreviousDatabase)),
                "a previous database carrying pending state with a non-empty target set must full-scan: {:?}",
                prepared.full_scan
            );
            assert!(
                prepared.targets_rel.is_empty(),
                "the fallback must clear the target set: {:?}",
                prepared.targets_rel
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // (3) A clean `db.lbug` + a non-empty target set: the database is a
        // usable previous universe, so the ordinary delta keeps reuse.
        {
            let (dir, repo_dir, apg_root, store, sha) = fixture("clean-db");
            record(&store, &sha, rooted_manifest(&repo_dir));
            apg::testutil::touch_db(&apg_root);

            let prepared = prepare(&repo_dir, &apg_root, &config, false);
            assert!(
                prepared.full_scan.is_none(),
                "a clean previous database keeps the delta: {:?}",
                prepared.full_scan
            );
            assert!(
                prepared.targets_rel.contains("a.go"),
                "the unrecorded a.go change must stay a target: {:?}",
                prepared.targets_rel
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // (4) An EMPTY target set with no `db.lbug`: nothing is emission-
        // filtered, so the full spool is already the universe and reuse stays
        // available despite the absent database. Whole-language fact-set
        // completeness is what keeps the target set empty: every language the
        // matching manifest observes has a complete stored fact set, so
        // `prepare_language_targets` targets none of them.
        {
            let (dir, repo_dir, apg_root, store, sha) = fixture("no-targets");
            record(&store, &sha, Manifest::build(&repo_dir));

            let manifest = Manifest::build(&repo_dir);
            let mut observed: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
            for (rel, oid) in &manifest.entries {
                if rel == "apg"
                    || rel.starts_with("apg/")
                    || rel
                        .split('/')
                        .any(|seg| seg.eq_ignore_ascii_case(".terraform"))
                {
                    continue;
                }
                observed
                    .entry(language_of(rel).to_string())
                    .or_default()
                    .insert(rel.clone(), oid.clone());
            }
            assert!(
                observed["go"].contains_key("a.go") && observed["misc"].contains_key(".gitignore"),
                "the fixture must observe each present language's file: {observed:?}"
            );
            let facts = FactStore::resolve(&apg_root).expect("resolve the shared fact store");
            let mut fact_sets = BTreeMap::new();
            for (lang, files) in &observed {
                let set = facts
                    .language_fact_set(lang, &key)
                    .unwrap_or_else(|| panic!("the fixture records the {lang} fact set"));
                assert!(
                    apg::cache::language_fact_set_complete(lang, Some(&set), files),
                    "the recorded {lang} fact set is complete as a whole"
                );
                fact_sets.insert(lang.clone(), set);
            }
            let view = apg::cache::FactSetView {
                fact_sets,
                observed,
            };
            assert!(
                prepare_language_targets(&view).is_empty(),
                "whole-language completeness targets no language of the matching manifest"
            );
            drop(facts);

            let prepared = prepare(&repo_dir, &apg_root, &config, false);
            assert!(
                prepared.full_scan.is_none(),
                "an empty target set keeps reuse available without a database: {:?}",
                prepared.full_scan
            );
            assert!(
                prepared.targets_rel.is_empty(),
                "a recorded manifest matching the tree yields no targets: {:?}",
                prepared.targets_rel
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A `record` replaces the target language's whole fact set wholesale from
    /// the assembled graph it is handed: the incremental run writes every
    /// located file's unit, its scaffolding and its observed manifest refs
    /// (never a unit for a graph-absent manifest entry), equal to the
    /// full-scan control's set; the baseline writes (manifest / ScanRecord /
    /// portable index/state) still land, a re-run keeps the set identical, and
    /// a one-target run against a fresh store writes the same whole-language
    /// set. Real temp-dir FactStore — e2e by the boundaries law.
    #[test]
    #[ignore = "e2e tier: real I/O (temp dir + store on disk); run via cargo test-e2e"]
    fn record_writes_only_the_target_files_units_with_a_full_scan_control() {
        use apg::cache::{CacheKey, Manifest, ScanConfigKey};

        let dir = std::env::temp_dir().join(format!("apg-record-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let scan_root = dir.join("wt");
        std::fs::create_dir_all(scan_root.join("src")).unwrap();
        let cache_key = CacheKey::compute(&ScanConfigKey::default());

        // F located files under one module, each with a real file (so a
        // manifest OID exists) and a declaration.
        let rels = ["src/a.go", "src/b.go", "src/c.go", "src/d.go", "src/e.go"];
        let mut g = Graph::default();
        g.nodes.insert(
            "m".into(),
            Node {
                kind: NodeKind::Module,
                ..Node::default()
            },
        );
        let mut manifest = Manifest {
            root: scan_root.to_string_lossy().into_owned(),
            entries: Default::default(),
        };
        let mut abs_of: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for (i, rel) in rels.iter().enumerate() {
            let abs = scan_root.join(rel);
            std::fs::write(&abs, format!("package m // {i}\n")).unwrap();
            let abs_s = abs.to_string_lossy().into_owned();
            abs_of.insert((*rel).to_string(), abs_s.clone());
            g.nodes
                .insert(abs_s.clone(), located(NodeKind::File, &abs_s));
            g.nodes
                .insert(format!("m.F{i}"), located(NodeKind::Function, &abs_s));
            g.contains.insert(("m".to_string(), abs_s.clone()));
            g.contains.insert((abs_s.clone(), format!("m.F{i}")));
            manifest
                .entries
                .insert((*rel).to_string(), format!("oid-{i}"));
        }
        // A manifest entry + target for a path the assembled graph does NOT
        // carry: the ONLY reason its unit is not written is the missing node.
        manifest
            .entries
            .insert("src/missing.go".into(), "oid-missing".into());

        // Each file's reference fragment + inputs digest (the oracle).
        let digest_of = |rel: &str| {
            FileFragment::from_graph(&g, &abs_of[rel], rel, manifest.oid(rel).unwrap(), "go")
                .inputs_digest()
        };

        // (a) incremental: the target set names only a subset of the located
        // files (plus the graph-absent one), but the assembled graph `g` it is
        // handed carries all F, so `record` replaces the go language fact set
        // wholesale from that graph — every located file's unit, not only the
        // targets' — and the graph-absent manifest entry yields no unit.
        let store_a = dir.join("store-a");
        let targets: BTreeSet<String> = ["src/a.go", "src/c.go", "src/missing.go"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        record(
            &store_a, &cache_key, &scan_root, &g, &manifest, "sha-a", &targets, true,
        )
        .unwrap();
        let a = FactStore::at(store_a.clone()).load();
        assert_eq!(
            a.len(),
            rels.len(),
            "the whole-language replacement records every located file"
        );
        for rel in rels {
            assert!(
                a.has(
                    "go",
                    rel,
                    manifest.oid(rel).unwrap(),
                    &digest_of(rel),
                    &cache_key
                ),
                "the whole-language replacement records {rel}"
            );
        }
        assert!(
            a.candidate("go", "src/missing.go", "oid-missing", &cache_key)
                .is_none(),
            "no unit for a graph-absent manifest entry"
        );
        let set_a = a
            .language_fact_set("go", &cache_key)
            .expect("the incremental record wrote the go fact set");
        assert_eq!(
            set_a.refs, manifest.entries,
            "the stored refs are the observed go manifest entries"
        );
        assert_eq!(
            set_a.units.len(),
            rels.len(),
            "the stored unit set is the located go files"
        );
        assert!(
            !set_a.units.contains_key("src/missing.go"),
            "no graph-absent unit enters the fact set"
        );

        // (b) full-scan control: the target set absent writes EVERY located
        // file's unit (the graph-absent one still yields none).
        let store_b = dir.join("store-b");
        record(
            &store_b,
            &cache_key,
            &scan_root,
            &g,
            &manifest,
            "sha-b",
            &BTreeSet::new(),
            false,
        )
        .unwrap();
        let b = FactStore::at(store_b.clone()).load();
        assert_eq!(b.len(), rels.len(), "every located file gets a unit");
        for rel in rels {
            assert!(
                b.has(
                    "go",
                    rel,
                    manifest.oid(rel).unwrap(),
                    &digest_of(rel),
                    &cache_key
                ),
                "full scan must record {rel}"
            );
        }
        let set_b = b
            .language_fact_set("go", &cache_key)
            .expect("the full scan wrote the go fact set");
        assert_eq!(
            set_a, set_b,
            "the incremental go fact set equals the full-scan control's"
        );

        // (c) the baseline rows still land after the runs, and re-running with a
        // target set replaces the go fact set with an identical whole-language
        // set — a reused unit's fragment/inputs digest stay unchanged.
        assert!(
            Manifest::load(&store_b, &scan_root).is_some(),
            "manifest row"
        );
        assert!(ScanRecord::load(&store_b, &scan_root).is_some(), "scan row");
        let digest_a = digest_of("src/a.go");
        let (before, before_root) = b
            .reuse(
                "go",
                "src/a.go",
                manifest.oid("src/a.go").unwrap(),
                &digest_a,
                &cache_key,
            )
            .expect("the full scan recorded src/a.go");
        assert_eq!(before_root, scan_root.to_string_lossy());

        let one: BTreeSet<String> = ["src/a.go".to_string()].into_iter().collect();
        record(
            &store_b, &cache_key, &scan_root, &g, &manifest, "sha-c", &one, true,
        )
        .unwrap();
        let c = FactStore::at(store_b.clone()).load();
        let set_c = c
            .language_fact_set("go", &cache_key)
            .expect("the re-run kept the go fact set");
        assert_eq!(
            set_c, set_b,
            "a re-run keeps the whole-language fact set identical"
        );
        let (after, _) = c
            .reuse(
                "go",
                "src/a.go",
                manifest.oid("src/a.go").unwrap(),
                &digest_a,
                &cache_key,
            )
            .expect("the re-run kept src/a.go reusable");
        assert_eq!(after, before, "a re-used unit's fragment is unchanged");
        assert_eq!(
            after.inputs_digest(),
            digest_a,
            "inputs digest byte-identical"
        );

        // A one-target run against a FRESH store writes the language's whole
        // emitted fact set — every located file — because replacement is per
        // language, never per file.
        let store_c = dir.join("store-c");
        record(
            &store_c, &cache_key, &scan_root, &g, &manifest, "sha-d", &one, true,
        )
        .unwrap();
        let cc = FactStore::at(store_c.clone()).load();
        assert_eq!(
            cc.len(),
            rels.len(),
            "a one-target run writes the whole language fact set"
        );
        let set_cc = cc
            .language_fact_set("go", &cache_key)
            .expect("the one-target run wrote the go fact set");
        assert_eq!(
            set_cc, set_b,
            "the fresh one-target store equals the full-scan control"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A full-load `record` replaces each EMITTED language's stored fact set
    /// wholesale from the graph it is handed (units, refs and scaffolding, so
    /// the previous scaffolding row under the old digest is dropped and the new
    /// scaffolding is keyed under the moved input digest) while a SKIPPED
    /// language's whole fact set (units, refs, scaffolding) stays byte-identical.
    /// Real temp-dir FactStore — e2e by the boundaries law.
    #[test]
    #[ignore = "e2e tier: real I/O (temp-dir FactStore on disk); run via cargo test-e2e"]
    fn delta_record_merges_the_index_and_keeps_skipped_scaffolding() {
        use apg::cache::{CacheKey, Manifest, ModuleScaffolding, ScanConfigKey};
        use std::collections::BTreeMap;

        let dir = std::env::temp_dir().join(format!("apg-delta-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let scan_root = dir.join("wt");
        std::fs::create_dir_all(scan_root.join("src")).unwrap();
        let store_root = dir.join("store");
        let cache_key = CacheKey::compute(&ScanConfigKey::default());
        let abs = |rel: &str| scan_root.join(rel).to_string_lossy().into_owned();

        let rels = ["src/a.go", "src/b.go", "src/c.go", "src/d.go", "src/old.go"];
        let mut manifest = Manifest {
            root: scan_root.to_string_lossy().into_owned(),
            entries: Default::default(),
        };
        for (i, rel) in rels.iter().chain(["src/J.java"].iter()).enumerate() {
            std::fs::write(scan_root.join(rel), format!("package m // {i}\n")).unwrap();
            manifest
                .entries
                .insert((*rel).to_string(), format!("oid-{i}"));
        }

        // The full baseline (pre-edit tree). `go` owns two components:
        // `go.root -> {go.svc, go.retired}` (a pure-intermediate module with no
        // direct file, so no `files` entry — the legacy record that must survive
        // the merge) and the separate `go.mixed`; `java` is the skipped language.
        let mut base = Graph::default();
        for lang in ["go", "java"] {
            base.nodes.insert(
                lang.into(),
                Node {
                    kind: NodeKind::Language,
                    ..Node::default()
                },
            );
        }
        for m in ["go.root", "go.svc", "go.retired", "go.mixed", "java.core"] {
            base.nodes.insert(
                m.into(),
                Node {
                    kind: NodeKind::Module,
                    ..Node::default()
                },
            );
        }
        for (rel, module) in [
            ("src/a.go", "go.svc"),
            ("src/b.go", "go.svc"),
            ("src/old.go", "go.retired"),
            ("src/c.go", "go.mixed"),
            ("src/d.go", "go.mixed"),
            ("src/J.java", "java.core"),
        ] {
            let p = abs(rel);
            base.nodes.insert(p.clone(), located(NodeKind::File, &p));
            base.contains.insert((module.to_string(), p));
        }
        base.contains.insert(("go.root".into(), "go.svc".into()));
        base.contains
            .insert(("go.root".into(), "go.retired".into()));
        for (lang, module) in [
            ("go", "go.root"),
            ("go", "go.svc"),
            ("go", "go.retired"),
            ("go", "go.mixed"),
            ("java", "java.core"),
        ] {
            base.contains.insert((lang.to_string(), module.to_string()));
        }
        for (fqn, file) in [
            ("go.svc.A", "src/a.go"),
            ("go.svc.B", "src/b.go"),
            ("go.retired.Old", "src/old.go"),
            ("go.mixed.C", "src/c.go"),
            ("go.mixed.D", "src/d.go"),
            ("java.core.J", "src/J.java"),
        ] {
            let p = abs(file);
            base.nodes
                .insert(fqn.into(), located(NodeKind::Function, &p));
            base.contains.insert((p, fqn.into()));
        }
        // Baseline references: `a.go` used to reach the soon-retired `old.go`;
        // `b.go` reaches both `a.go` (the surviving target) and `old.go`
        // (deleted/renamed away); `d.go` reaches the other surviving target.
        base.calls
            .insert(("go.svc.A".into(), "go.retired.Old".into()));
        base.calls.insert(("go.svc.B".into(), "go.svc.A".into()));
        base.calls
            .insert(("go.svc.B".into(), "go.retired.Old".into()));
        base.calls
            .insert(("go.mixed.D".into(), "go.mixed.C".into()));

        record(
            &store_root,
            &cache_key,
            &scan_root,
            &base,
            &manifest,
            "sha-base",
            &BTreeSet::new(),
            false,
        )
        .unwrap();

        // A skipped language's whole fact set is only ever written by a full
        // scan; capture it to prove the record never touches it. The scaffolding
        // row is addressed by the digest of the file set the full scan observed.
        let digest = |lang: &str| ModuleScaffolding::inputs_digest(lang, &manifest.entries);
        let java_before = FactStore::at(store_root.clone())
            .load()
            .language_fact_set("java", &cache_key)
            .expect("the full scan wrote the skipped language's fact set");

        // The partial graph the record is handed: `src/a.go`/`src/c.go` emitted
        // with a changed signature and a cross-cut call into an unchanged file's
        // declaration; `src/old.go` was deleted, so the graph does not carry it.
        let mut delta = Graph::default();
        delta.nodes.insert(
            "go".into(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
        );
        for m in ["go.svc", "go.mixed"] {
            delta.nodes.insert(
                m.into(),
                Node {
                    kind: NodeKind::Module,
                    ..Node::default()
                },
            );
        }
        for (rel, module) in [("src/a.go", "go.svc"), ("src/c.go", "go.mixed")] {
            let p = abs(rel);
            delta.nodes.insert(p.clone(), located(NodeKind::File, &p));
            delta.contains.insert((module.to_string(), p));
        }
        for module in ["go.svc", "go.mixed"] {
            delta
                .contains
                .insert(("go".to_string(), module.to_string()));
        }
        let mut a = located(NodeKind::Function, &abs("src/a.go"));
        a.params = vec!["int".into()];
        delta.nodes.insert("go.svc.A".into(), a);
        let mut c = located(NodeKind::Function, &abs("src/c.go"));
        c.params = vec!["string".into()];
        delta.nodes.insert("go.mixed.C".into(), c);
        delta.calls.insert(("go.svc.A".into(), "go.svc.B".into()));
        delta
            .calls
            .insert(("go.mixed.C".into(), "go.mixed.D".into()));

        let targets: BTreeSet<String> = ["src/a.go", "src/c.go", "src/old.go"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // A content-only edit to `src/a.go` moves its blob OID (the observed
        // file set is unchanged), so the record must re-address the emitted
        // language's scaffolding under the POST-edit input digest while reading
        // the stored record under the pre-edit one. `java`'s file set did not
        // move, so its digest is unchanged.
        let mut post_manifest = manifest.clone();
        post_manifest
            .entries
            .insert("src/a.go".into(), "oid-a-edited".into());
        let post_digest =
            |lang: &str| ModuleScaffolding::inputs_digest(lang, &post_manifest.entries);
        assert_ne!(
            post_digest("go"),
            digest("go"),
            "a content-only edit moves the go input digest"
        );
        record(
            &store_root,
            &cache_key,
            &scan_root,
            &delta,
            &post_manifest,
            "sha-delta",
            &targets,
            false,
        )
        .unwrap();

        // The emitted `go` fact set is replaced wholesale from the graph: its
        // scaffolding is exactly the graph's extraction — `go.root` (no graph
        // file) and `go.retired` (gone with its file) are absent, and each
        // module carries only the file(s) the graph was emitted with.
        let store = FactStore::at(store_root.clone()).load();
        let go = store
            .scaffolding("go", &cache_key, &post_digest("go"))
            .expect("the emitted language has a record under the post-edit digest");
        assert!(go.modules.contains(&"go.svc".to_string()), "{go:?}");
        assert!(go.modules.contains(&"go.mixed".to_string()), "{go:?}");
        assert!(
            !go.modules.contains(&"go.root".to_string()),
            "a module the graph does not carry is dropped by wholesale replacement: {go:?}"
        );
        assert!(
            !go.modules.contains(&"go.retired".to_string()),
            "a module the graph lacks is dropped by wholesale replacement: {go:?}"
        );
        assert_eq!(
            go.files["go.svc"],
            vec!["src/a.go".to_string()],
            "the module carries only the graph's located files"
        );
        assert_eq!(
            go.files["go.mixed"],
            vec!["src/c.go".to_string()],
            "the module carries only the graph's located files"
        );
        assert!(
            go.edges.is_empty(),
            "the graph carries no module hierarchy edge: {go:?}"
        );
        assert!(
            go.language_edges
                .contains(&("go".to_string(), "go.svc".to_string()))
        );
        assert!(
            go.language_edges
                .contains(&("go".to_string(), "go.mixed".to_string()))
        );
        assert!(
            !go.language_edges
                .contains(&("go".to_string(), "go.retired".to_string())),
            "a language edge to a module the graph lacks is dropped: {go:?}"
        );

        // The wholesale replacement drops the previous scaffolding row under the
        // pre-edit digest: a prepare lookup addressed by that digest must not
        // find the superseded baseline scaffolding.
        assert!(
            store.scaffolding("go", &cache_key, &digest("go")).is_none(),
            "the previous scaffolding row does not survive the wholesale replacement"
        );

        // The emitted language's units and refs are replaced wholesale too: the
        // units are the graph's located files (no superseded `b.go`/
        // `d.go`/`old.go` unit survives) and the refs are its observed manifest
        // entries.
        let go_set = store
            .language_fact_set("go", &cache_key)
            .expect("the touched language has a fact set");
        let expected_units: BTreeMap<String, String> = ["src/a.go", "src/c.go"]
            .iter()
            .map(|rel| {
                (
                    (*rel).to_string(),
                    post_manifest.oid(rel).unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            go_set.units, expected_units,
            "the emitted language's stored units are replaced wholesale"
        );
        let expected_refs: BTreeMap<String, String> = post_manifest
            .entries
            .iter()
            .filter(|(rel, _)| rel.ends_with(".go"))
            .map(|(rel, oid)| (rel.clone(), oid.clone()))
            .collect();
        assert_eq!(
            go_set.refs, expected_refs,
            "the emitted language's stored refs are its observed manifest entries"
        );
        assert_eq!(
            go_set.scaffolding.as_ref(),
            Some(&go),
            "the emitted language's fact set carries the replaced scaffolding"
        );

        // The skipped language's stored fact set (units, refs, scaffolding) is
        // unchanged.
        let java_after = FactStore::at(store_root.clone())
            .load()
            .language_fact_set("java", &cache_key)
            .unwrap();
        assert_eq!(
            java_after, java_before,
            "a skipped language's fact set stays byte-identical"
        );

        // An empty graph (no frontend spawned, no located files) still keeps the
        // emitted language's scaffolding and the skipped language's fact set
        // instead of wiping them.
        record(
            &store_root,
            &cache_key,
            &scan_root,
            &Graph::default(),
            &post_manifest,
            "sha-empty",
            &BTreeSet::new(),
            false,
        )
        .unwrap();
        let after_empty = FactStore::at(store_root.clone()).load();
        assert_eq!(
            after_empty
                .scaffolding("go", &cache_key, &post_digest("go"))
                .unwrap(),
            go,
            "an empty graph keeps the emitted language's scaffolding"
        );
        assert_eq!(
            after_empty.language_fact_set("java", &cache_key).unwrap(),
            java_before,
            "an empty graph keeps the skipped language's fact set"
        );

        // A second content-only edit moves the go input digest again. Wholesale
        // replacement records the emitted language's scaffolding under the new
        // digest and drops every prior row for the language, so the prepare
        // lookup addressed by the moved digest finds the emitted scaffolding and
        // the earlier digest's row is gone.
        let mut scaffolding_delta = Graph::default();
        for m in ["go.root", "go.svc", "go.mixed"] {
            scaffolding_delta.nodes.insert(
                m.into(),
                Node {
                    kind: NodeKind::Module,
                    ..Node::default()
                },
            );
        }
        scaffolding_delta
            .contains
            .insert(("go.root".into(), "go.svc".into()));
        for (rel, module) in [
            ("src/a.go", "go.svc"),
            ("src/b.go", "go.svc"),
            ("src/c.go", "go.mixed"),
            ("src/d.go", "go.mixed"),
        ] {
            let p = abs(rel);
            scaffolding_delta
                .nodes
                .insert(p.clone(), located(NodeKind::File, &p));
            scaffolding_delta.contains.insert((module.to_string(), p));
        }
        let mut post2_manifest = post_manifest.clone();
        post2_manifest
            .entries
            .insert("src/a.go".into(), "oid-a-edited-again".into());
        let post2_digest =
            |lang: &str| ModuleScaffolding::inputs_digest(lang, &post2_manifest.entries);
        assert_ne!(
            post2_digest("go"),
            post_digest("go"),
            "a second content-only edit moves the go input digest again"
        );
        let expected = ModuleScaffolding::extract(&scaffolding_delta, &scan_root)
            .remove("go")
            .expect("the delta extracts go scaffolding");
        record(
            &store_root,
            &cache_key,
            &scan_root,
            &scaffolding_delta,
            &post2_manifest,
            "sha-rekey",
            &BTreeSet::new(),
            false,
        )
        .unwrap();
        let after_rekey = FactStore::at(store_root.clone()).load();
        let prepare_lookup = after_rekey
            .scaffolding("go", &cache_key, &post2_digest("go"))
            .expect(
                "the emitted language's scaffolding is keyed under the moved digest so \
                 the prepare lookup finds it instead of promoting every file",
            );
        assert_eq!(
            prepare_lookup, expected,
            "the stored scaffolding is the graph's extraction"
        );
        assert!(
            after_rekey
                .scaffolding("go", &cache_key, &post_digest("go"))
                .is_none(),
            "the wholesale replacement drops the previous digest's scaffolding row"
        );
        let rekeyed_set = after_rekey
            .language_fact_set("go", &cache_key)
            .expect("the touched language has a fact set");
        assert_eq!(
            rekeyed_set.scaffolding.as_ref(),
            Some(&expected),
            "the emitted language's fact set carries the replaced scaffolding"
        );
        let expected_units: BTreeMap<String, String> =
            ["src/a.go", "src/b.go", "src/c.go", "src/d.go"]
                .iter()
                .map(|rel| {
                    (
                        (*rel).to_string(),
                        post2_manifest.oid(rel).unwrap().to_string(),
                    )
                })
                .collect();
        assert_eq!(
            rekeyed_set.units, expected_units,
            "the emitted language's stored units are the graph's located files"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/state files/git/database); run via cargo test-e2e"]
    fn ps_change_narrows_targets_to_the_changed_file_set() {
        // prepare() targets a language as a whole: a language whose stored fact
        // set is absent or incomplete against its observed files is a scan
        // target, so its entire observed file set is promoted into targets_rel
        // and none of its files stay reuse candidates. Every language's stored
        // fact set here is complete as a whole before the change; a ps change
        // makes the ps fact set's units/refs stale against its changed observed
        // set, so the whole ps language re-emits, while a non-ps change leaves
        // the ps fact set complete and pulls in no ps file.
        use apg::cache::{CacheKey, Manifest, ModuleScaffolding, ScanConfigKey};
        use std::collections::BTreeMap;

        let config = ScanConfigKey {
            languages: vec!["ps".into(), "md".into(), "go".into()],
            ..Default::default()
        };
        let key = CacheKey::compute(&config);
        let ps_files: BTreeSet<String> = ["a.ps1", "b.ps1", "sub/Util.PSM1", "sub/Mod.psd1"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        let commit = |repo: &git2::Repository, msg: &str| {
            let mut index = repo.index().unwrap();
            index
                .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
                .unwrap();
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let sig = repo.signature().unwrap();
            let parent = repo.head().ok().map(|h| h.peel_to_commit().unwrap());
            let parents: Vec<&git2::Commit> = parent.iter().collect();
            repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &parents)
                .unwrap()
                .to_string()
        };
        // A fresh scratch repo per case: the committed tree, its recorded
        // manifest + ScanRecord and a clean previous database.
        let fixture = |tag: &str| {
            let dir =
                std::env::temp_dir().join(format!("apg-ps-widen-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("repo/sub")).unwrap();
            let repo_dir = std::fs::canonicalize(dir.join("repo")).unwrap();
            let repo = git2::Repository::init(&repo_dir).unwrap();
            {
                let mut cfg = repo.config().unwrap();
                cfg.set_str("user.name", "apg test").unwrap();
                cfg.set_str("user.email", "t@example.com").unwrap();
            }
            for (p, body) in [
                (".gitignore", "apg/.trans/\n"),
                ("a.ps1", "function F { 1 }\n"),
                ("b.ps1", "F\n"),
                ("sub/Util.PSM1", "function U { 2 }\n"),
                ("sub/Mod.psd1", "@{ RootModule = 'Util.PSM1' }\n"),
                ("x.go", "package x\n\nfunc X() {}\n"),
                ("README.md", "# readme\n"),
            ] {
                std::fs::write(repo_dir.join(p), body).unwrap();
            }
            let sha = commit(&repo, "base");

            let apg_root = repo_dir.join("apg");
            std::fs::create_dir_all(&apg_root).unwrap();
            let store = FactStore::resolve(&apg_root).unwrap().root;
            std::fs::create_dir_all(&store).unwrap();
            let manifest = Manifest::build(&repo_dir);
            manifest.save(&store).unwrap();
            // Model a COMPLETE whole-language store: every observed language's
            // file units, its language-refs row and its rooted module-scaffolding
            // record keyed on its own observed file set. `prepare`'s whole-
            // language completeness decision (`language_fact_set_complete` /
            // `prepare_language_targets`) then targets no language by shape, so a
            // skipped language is reused rather than promoted into the target
            // set.
            let mut facts = FactStore::at(store.clone()).load();
            let mut by_lang: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
            for (rel, oid) in &manifest.entries {
                let lang = language_of(rel).to_string();
                by_lang
                    .entry(lang.clone())
                    .or_default()
                    .insert(rel.clone(), oid.clone());
                let frag = FileFragment {
                    rel_path: rel.clone(),
                    blob_oid: oid.clone(),
                    lang,
                    ..Default::default()
                };
                facts.put(&frag, &repo_dir.to_string_lossy(), &key).unwrap();
            }
            // Each language's scaffolding record, addressed by its own observed
            // file set: `prepare` promotes a language with no complete fact set
            // for exactly its observed files, so a non-ps change would pull that
            // language's files (x.go/README.md) into the target set.
            let mut scaffold = Graph::default();
            for (lang, module, files) in [
                ("ps", "ps.", &["a.ps1", "b.ps1"][..]),
                ("ps", "ps.sub", &["sub/Util.PSM1", "sub/Mod.psd1"][..]),
                ("md", "md.", &["README.md"][..]),
                ("go", "go.", &["x.go"][..]),
            ] {
                scaffold.nodes.insert(
                    lang.into(),
                    Node {
                        kind: NodeKind::Language,
                        ..Node::default()
                    },
                );
                scaffold.nodes.insert(
                    module.into(),
                    Node {
                        kind: NodeKind::Module,
                        ..Node::default()
                    },
                );
                scaffold
                    .contains
                    .insert((lang.to_string(), module.to_string()));
                for rel in files {
                    let abs = repo_dir.join(rel).to_string_lossy().into_owned();
                    scaffold
                        .nodes
                        .insert(abs.clone(), located(NodeKind::File, &abs));
                    scaffold.contains.insert((module.to_string(), abs));
                }
            }
            let extracted = ModuleScaffolding::extract(&scaffold, &repo_dir);
            for (lang, files) in &by_lang {
                facts.put_language_refs(lang, &key, files).unwrap();
                let record = extracted
                    .get(lang)
                    .cloned()
                    .unwrap_or_else(|| ModuleScaffolding {
                        languages: vec![lang.clone()],
                        ..Default::default()
                    });
                let digest = ModuleScaffolding::inputs_digest(lang, &manifest.entries);
                facts.put_scaffolding(lang, &record, &key, &digest).unwrap();
            }
            facts.save_index().unwrap();
            ScanRecord {
                sha,
                cache_key: key.clone(),
                manifest,
                content_key: None,
            }
            .save(&store)
            .unwrap();

            apg::testutil::touch_db(&apg_root);
            (dir, repo_dir, apg_root, repo)
        };

        // (1) Renaming F to G in a.ps1 makes the ps fact set's stored units/refs
        // stale against its changed observed set, so the whole ps language is a
        // scan target: every observed ps file is promoted into targets_rel and
        // none stays a reuse candidate, while the other languages' complete fact
        // sets are untouched.
        {
            let (dir, repo_dir, apg_root, repo) = fixture("rename");
            std::fs::write(repo_dir.join("a.ps1"), "function G { 1 }\n").unwrap();
            commit(&repo, "rename F to G");

            let prepared = prepare(&repo_dir, &apg_root, &config, false);
            assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
            let changed: BTreeSet<String> = ["a.ps1".to_string()].into();
            assert_eq!(
                prepared.targets_rel, ps_files,
                "the whole ps language is targeted: the changed file makes its fact set incomplete"
            );
            assert!(
                prepared.targets_rel.is_superset(&changed),
                "the changed ps file is a target: {:?}",
                prepared.targets_rel
            );
            let reused: BTreeSet<String> = prepared
                .reuse_candidates
                .iter()
                .map(|r| r.rel.clone())
                .collect();
            assert!(
                reused.is_disjoint(&ps_files),
                "no ps file of the targeted language stays a reuse candidate: {reused:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // (2) A non-ps change (README.md, then x.go) targets the changed
        // language as a whole while the complete ps fact set is reused: it
        // pulls in no ps file, and every ps file stays a reuse candidate.
        for changed in ["README.md", "x.go"] {
            let (dir, repo_dir, apg_root, repo) = fixture(&changed.replace('.', "-"));
            std::fs::write(repo_dir.join(changed), "// changed\n").unwrap();
            commit(&repo, "non-ps change");

            let prepared = prepare(&repo_dir, &apg_root, &config, false);
            assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
            assert!(
                prepared.targets_rel.contains(changed),
                "{changed} must be a target: {:?}",
                prepared.targets_rel
            );
            assert!(
                prepared.targets_rel.is_disjoint(&ps_files),
                "a {changed} change must pull in no ps file: {:?}",
                prepared.targets_rel
            );
            let reused: BTreeSet<String> = prepared
                .reuse_candidates
                .iter()
                .map(|r| r.rel.clone())
                .collect();
            assert!(
                ps_files.is_subset(&reused),
                "every ps file stays a reuse candidate: {reused:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A fresh worktree with no scan row of its own warm-
    /// assembles the graph from the FIRST worktree's committed scan row — the
    /// same tree, zero frontend spawns — while a worktree whose tree differs
    /// does not take the warm path and runs the frontends.
    ///
    /// The DEFAULT tracked-`apg/` layout is exercised: `apg/config.json` stays
    /// tracked (and `.gitignore` carries only the `apg init` scaffold), exactly
    /// as `apg init` leaves a project. The warm completeness selection ignores
    /// the tool-owned top-level `apg/` layout, so its tracked config — pruned by
    /// the structural scanner and blacklisted by the ingestor, so it never has a
    /// fact unit — does not block the warm path.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/worktrees/spawned apg/redb store); run via cargo test-e2e"]
    fn fresh_worktree_warm_assembles_from_the_shared_scan_row_with_zero_frontends() {
        use apg::testutil::{ApgCommand, Repo, read_code_graph_snapshot};

        let repo = Repo::new("warm-shared-row");
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("a/a.go", "package a\n\nfunc Leaf() int { return 1 }\n");
        repo.write(
            "b/b.go",
            "package b\n\nimport \"scratch/a\"\n\nfunc Use() int { return a.Leaf() }\n",
        );
        repo.commit_all("source");
        assert!(repo.is_clean(), "the fixture tree must be clean");
        // Prove the arm runs on the default initialized layout: the config is
        // tracked content that the warm selection must ignore.
        {
            let git = git2::Repository::open(&repo.root).unwrap();
            let index = git.index().unwrap();
            assert!(
                index
                    .get_path(std::path::Path::new("apg/config.json"), 0)
                    .is_some(),
                "the default layout's apg/config.json must stay tracked"
            );
        }

        let home = std::env::temp_dir().join(format!("apg-warm-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let scan = |dir: &std::path::Path| -> std::process::Output {
            ApgCommand::new(&["scan", "."])
                .cwd(dir)
                .env("HOME", &home_s)
                .output()
        };

        // The first worktree records the shared scan row.
        let cold = scan(&repo.root);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        let main_ids = code_identities(&repo.root);
        // The cold scan's full node-and-edge graph — the oracle the fresh
        // worktree's warm assembly must reproduce (phase 2's comparator).
        let cold_graph = read_code_graph_snapshot(&repo.root.join("apg/.trans/db.lbug"))
            .unwrap_or_else(|e| panic!("read the cold scan's code graph: {e:#}"));
        let store_root = repo.root.join(".git/apg");
        let store = FactStore::at(store_root.clone()).load();
        let main_id = worktree_id(&repo.root);
        assert!(store.scan(main_id).is_some(), "the first worktree's row");
        assert_eq!(store.scans().len(), 1, "one committed scan row so far");
        drop(store);

        // A second worktree at the same content, with no scan row of its own.
        let wt = repo.start_project("wt2");
        let wt_id = worktree_id(&wt);
        assert_ne!(wt_id, main_id, "a distinct worktree id");
        let store = FactStore::at(store_root.clone()).load();
        assert!(
            store.scan(wt_id).is_none(),
            "the fresh worktree has no own scan row"
        );
        drop(store);

        let fresh = scan(&wt);
        let fresh_err = String::from_utf8_lossy(&fresh.stderr).into_owned();
        assert!(fresh.status.success(), "worktree scan: {fresh_err}");
        assert!(
            !fresh_err.contains("[scan] running"),
            "the warm scan must spawn no frontend: {fresh_err}"
        );
        assert!(
            fresh_err.contains("warm cache") && fresh_err.contains("frontends skipped"),
            "the warm/frontends-skipped marker must be reported: {fresh_err}"
        );
        assert_eq!(
            code_identities(&wt),
            main_ids,
            "the warm assembly reproduces the same tree's graph"
        );
        // Beyond the identity set: the warm assembly must equal the cold scan
        // through phase 2's node-and-edge oracle (identical nodes and edges
        // modulo ordering, property columns canonicalised).
        let warm_graph = read_code_graph_snapshot(&wt.join("apg/.trans/db.lbug"))
            .unwrap_or_else(|e| panic!("read the warm assembly's code graph: {e:#}"));
        assert!(
            warm_graph.matches(&cold_graph),
            "the warm assembly from the shared row must reproduce the cold scan's code graph: {}",
            warm_graph.first_difference(&cold_graph).unwrap_or_default()
        );
        let store = FactStore::at(store_root.clone()).load();
        assert!(
            store.scan(wt_id).is_some(),
            "the warm scan records the reading worktree's own row"
        );
        drop(store);

        // A worktree whose tree DIFFERS does not warm: it runs the frontends.
        let other = repo.start_project("wt3");
        std::fs::create_dir_all(other.join("c")).unwrap();
        std::fs::write(
            other.join("c/c.go"),
            "package c\n\nfunc N() int { return 3 }\n",
        )
        .unwrap();
        let diff = scan(&other);
        let diff_err = String::from_utf8_lossy(&diff.stderr).into_owned();
        assert!(diff.status.success(), "different-tree scan: {diff_err}");
        assert!(
            !diff_err.contains("warm cache"),
            "a different tree must not take the warm path: {diff_err}"
        );
        assert!(
            diff_err.contains("[scan] running"),
            "a different tree runs the frontends: {diff_err}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An ordinary (non-`--force`) reuse scan must not trust a Go language fact
    /// set whose stored module scaffolding cannot reproduce every declaration
    /// its reused units carry: the warm probe's whole-language fact-set shape
    /// check still judges the set complete (its units and refs are untouched,
    /// its scaffolding is present and rooted), the declaration-closure check
    /// misses, the untrusted Go record promotes the Go files into the target
    /// set, the language's frontend reruns, and the published database carries
    /// the modules the record omitted — with no `spec drift` abort.
    ///
    /// A scratch `/tmp` Go repo (`go.mod` module `scratch`, packages `a` and
    /// `b`) extracts a pure-intermediate `go.scratch` Module — no `File` child,
    /// so only the scaffolding record can carry it — beside the file-anchored
    /// package modules `go.scratch.a` and `go.scratch.b`. One cold scan records
    /// the Go fact set (units, refs and scaffolding); the test then rewrites
    /// only that set's scaffolding under the exact inputs digest the next scan
    /// computes, dropping the pure-intermediate module and one file-anchored
    /// leaf package module (so a declaration the reused units carry is no
    /// longer covered by any recorded module under the declaration closure) and
    /// every edge naming them, leaving the units and refs intact. No reused
    /// unit shadows a language root, so the miss is the declaration closure,
    /// never the shadow check. `db.lbug` is discarded (the fact store kept) so
    /// the scan passes the freshness fast path and reaches the warm probe. The
    /// probe must miss — no `warm cache` line, the Go frontend runs — and with
    /// `db.lbug` discarded the promoted Go target set meets the absent previous
    /// database, so the scan takes the full-scan fallback
    /// (`FullScanReason::NoPreviousDatabase` — the `[scan] no usable previous
    /// worktree database … — full scan` line) instead of `[scan] incremental:`
    /// and publishes the dropped Modules without a `spec drift` abort. The
    /// poisoned scaffolding is asserted to leave the fact set complete by shape
    /// yet fail the declaration closure before the scan, and to be module-less
    /// (the negative control): a trusted record would have published without
    /// the dropped modules.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn incomplete_record_is_not_trusted_by_a_reuse_scan() {
        use apg::cache::{Manifest, ModuleScaffolding, language_fact_set_complete};
        use apg::testutil::{ApgCommand, Repo};
        use apg::warm::record_reproduces_language_modules;
        use std::collections::BTreeMap;

        let repo = Repo::new("incomplete-record-reuse");
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("a/a.go", "package a\n\nfunc A() int { return 1 }\n");
        repo.write("b/b.go", "package b\n\nfunc B() int { return 2 }\n");
        repo.write("README.md", "# scratch\n");
        repo.commit_all("fixture");
        let home =
            std::env::temp_dir().join(format!("apg-incomplete-record-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let scan = || {
            ApgCommand::new(&["scan", "."])
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .output()
        };

        // The cold full scan records the complete scaffolding, the baseline
        // poisoned below.
        let cold = scan();
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );

        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
        let record: ScanRecord = postcard::from_bytes(
            &store
                .scan(worktree_id(&repo.root))
                .expect("the cold scan records this worktree's scan row"),
        )
        .expect("decode the scan record");
        let manifest = Manifest::build(&repo.root);
        let digest = ModuleScaffolding::inputs_digest("go", &manifest.entries);
        let observed_go: BTreeMap<String, String> = manifest
            .entries
            .iter()
            .filter(|(rel, _)| language_of(rel) == "go")
            .map(|(rel, oid)| (rel.clone(), oid.clone()))
            .collect();
        let baseline_set = store
            .language_fact_set("go", &record.cache_key)
            .expect("the cold scan records the go fact set");
        assert_eq!(
            baseline_set.units, observed_go,
            "the baseline go fact set stores a unit per observed go file"
        );
        assert_eq!(
            baseline_set.refs, observed_go,
            "the baseline go fact set's refs are the observed go files"
        );
        assert!(
            language_fact_set_complete("go", Some(&baseline_set), &observed_go),
            "the cold scan's go fact set is complete as a whole"
        );
        let correct = store
            .scaffolding("go", &record.cache_key, &digest)
            .expect("the cold scan records the go scaffolding under the observed inputs");
        // A pure-intermediate module has no `File` child, so only the
        // scaffolding record can carry it. Dropping it alone leaves every
        // declaration covered by the leaf package modules, so the record is
        // legitimately trusted.
        let intermediate = correct
            .modules
            .iter()
            .find(|m| !correct.files.contains_key(*m))
            .expect("the Go fixture carries a pure-intermediate module")
            .clone();
        // A file-anchored package module: dropping it together with the
        // intermediate leaves its reused unit's declaration uncovered by any
        // recorded module under the declaration closure, which is what makes
        // the poisoned scaffolding detectably incomplete.
        let leaf = correct
            .files
            .keys()
            .find(|m| **m != intermediate)
            .expect("the Go fixture carries a file-anchored package module")
            .clone();

        // The poisoned scaffolding: the same inputs digest, both modules and
        // every edge naming them dropped, the units and refs left intact.
        let mut poisoned = correct.clone();
        poisoned
            .modules
            .retain(|m| m != &intermediate && m != &leaf);
        poisoned
            .language_edges
            .retain(|(_, m)| m != &intermediate && m != &leaf);
        poisoned
            .edges
            .retain(|(a, b)| a != &intermediate && a != &leaf && b != &intermediate && b != &leaf);
        poisoned.files.remove(&intermediate);
        poisoned.files.remove(&leaf);
        assert_ne!(poisoned, correct, "the poison must genuinely omit modules");
        // The negative control: the seeded record lacks the modules before the
        // scan, so a kept (trusted) record would have published without them.
        assert!(!poisoned.modules.contains(&intermediate));
        assert!(!poisoned.modules.contains(&leaf));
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
        // Language-granularity completeness is judged as a whole: the poison
        // changes only the scaffolding, so the go fact set's units and refs
        // still match its observed files and the shape check calls it complete.
        // The declaration closure is what rejects it — the dropped leaf leaves a
        // reused declaration uncovered by any recorded module.
        let poisoned_set = store
            .language_fact_set("go", &record.cache_key)
            .expect("the poisoned go fact set is still stored");
        assert_eq!(
            poisoned_set.units, observed_go,
            "the scaffolding poison leaves the go units intact"
        );
        assert_eq!(
            poisoned_set.refs, observed_go,
            "the scaffolding poison leaves the go refs intact"
        );
        assert!(
            language_fact_set_complete("go", Some(&poisoned_set), &observed_go),
            "a scaffolding-only poison still passes the whole-language fact-set shape check"
        );
        let reused_go: Vec<(String, String, String)> = observed_go
            .iter()
            .map(|(rel, oid)| (rel.clone(), "go".to_string(), oid.clone()))
            .collect();
        assert!(
            record_reproduces_language_modules(
                "go",
                &correct.modules,
                &reused_go,
                &store,
                &record.cache_key,
            ),
            "the clean scaffolding covers every declaration the reused go units carry"
        );
        assert!(
            !record_reproduces_language_modules(
                "go",
                &poisoned.modules,
                &reused_go,
                &store,
                &record.cache_key,
            ),
            "the dropped leaf leaves a reused declaration uncovered — the declaration-closure miss"
        );
        // Release the store's lock before the child opens it.
        drop(store);

        // Discard only the derived index, keeping the fact store: an unchanged
        // tree with a fresh `db.lbug` returns on the freshness fast path before
        // the warm probe ever sees the record.
        for suffix in ["", ".wal", ".shm"] {
            let _ = std::fs::remove_file(repo.root.join(format!("apg/.trans/db.lbug{suffix}")));
        }

        let out = scan();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "reuse scan failed: {err}");
        assert!(
            !err.contains("[scan] warm cache"),
            "an incomplete record must not be trusted as a warm cache: {err}"
        );
        assert!(
            err.contains(
                "[scan] no usable previous worktree database (absent, unreadable, or carrying pending state) to derive the full code universe — full scan"
            ),
            "the untrusted record promotes the Go files and, with db.lbug discarded, the absent previous database must take the full-scan fallback: {err}"
        );
        assert!(
            !err.contains("[scan] incremental:"),
            "the promoted target set with an absent previous database must not log an incremental prepare: {err}"
        );
        assert!(
            err.contains("[scan] running go frontend"),
            "the record's incompleteness must rerun the Go frontend: {err}"
        );
        assert!(
            !err.contains("spec drift"),
            "the reuse scan must not abort with spec drift: {err}"
        );

        let published = code_identities(&repo.root);
        for m in [&intermediate, &leaf] {
            assert!(
                published.contains(m),
                "the reuse scan must publish the module the record omitted ({m}): {published:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// requirements.requirement.reused-stream-reproduces-every-node: an
    /// incomplete module-scaffolding record drives the incremental prepare's
    /// language promotion, not merely the warm probe. A partial scan reuses a
    /// language whose stored language fact set is complete as a whole
    /// (`prepare_language_targets` over the fact-set view) and whose
    /// scaffolding record reproduces its observed modules; a present-but-
    /// incomplete record — its fact set complete by shape, its scaffolding
    /// unable to reproduce its observed declarations — must instead promote
    /// that language's files into the target set, so its frontend re-emits
    /// (and re-records) it, and a promoted file is never left in the reuse
    /// plan.
    ///
    /// A scratch `/tmp` Go repo (`go.mod` module `scratch`, packages `a` and
    /// `b`, plus a `README.md`) lets one cold scan record every language's
    /// complete fact set. The test then edits `README.md` only — the `md`
    /// stream is the scan's sole changed language, so `go` has no targeted file
    /// and is exactly the language the prepare's language targeting decision
    /// turns on — and poisons only the `go` record's scaffolding under the
    /// inputs digest the next `prepare` computes, dropping the pure-intermediate
    /// module together with one file-anchored package module and every edge
    /// naming them; the go fact set's units, refs and rooted scaffolding stay
    /// intact, so `language_fact_set_complete` still calls it complete and
    /// `prepare_language_targets` does not target go. With `db.lbug` still
    /// present, `prepare` is a partial incremental scan, so both arms run on the
    /// same tree state and differ only in the record: the poisoned arm's
    /// declaration closure misses and promotes both Go files into the target
    /// set (and out of the reuse candidates), the control arm — the complete
    /// record restored — keeps them reuse candidates, so the promotion is
    /// attributable to the record's incompleteness, never to the edit.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/fact store); run via cargo test-e2e"]
    fn incomplete_record_promotes_its_language_into_the_target_set() {
        use apg::cache::{
            CacheKey, FactSetView, Manifest, ModuleScaffolding, ScanConfigKey,
            language_fact_set_complete,
        };
        use apg::testutil::{ApgCommand, Repo};
        use std::collections::BTreeMap;

        let repo = Repo::new("incomplete-record-promote");
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("a/a.go", "package a\n\nfunc A() int { return 1 }\n");
        repo.write("b/b.go", "package b\n\nfunc B() int { return 2 }\n");
        repo.write("README.md", "# scratch\n");
        repo.commit_all("fixture");
        let home = std::env::temp_dir().join(format!(
            "apg-incomplete-record-promote-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();

        // The cold full scan records the complete scaffolding, the baseline
        // poisoned below, and reports the exact language selection it ran with
        // — the scan config the prepare's cache key derives from.
        let cold = ApgCommand::new(&["scan", "."])
            .cwd(&repo.root)
            .env("HOME", &home_s)
            .output();
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        let cold_err = String::from_utf8_lossy(&cold.stderr).into_owned();
        let languages: Vec<String> = cold_err
            .lines()
            .find_map(|line| line.strip_prefix("Languages: "))
            .expect("the scan reports its language selection")
            .split(", ")
            .map(str::to_string)
            .collect();

        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
        let store_root = store.root.clone();
        let record: ScanRecord = postcard::from_bytes(
            &store
                .scan(worktree_id(&repo.root))
                .expect("the cold scan records this worktree's scan row"),
        )
        .expect("decode the scan record");
        // The whole-base scan selects every installed frontend, cobol included;
        // the scan config folds each frontend's opaque `frontends.<id>` option
        // maps into the key (there is no typed dialect field).
        let config = ScanConfigKey {
            languages,
            classification: apg::cache::classification_digest(
                apg::classify::ApgConfig::load(&repo.root).as_ref(),
            ),
            ..Default::default()
        };
        assert_eq!(
            CacheKey::compute(&config),
            record.cache_key,
            "the fixture must rebuild the cold scan's cache key"
        );

        // The md edit is the scan's only stage-1 target: `go` keeps a
        // non-empty observed set with no targeted file of its own, which is the
        // state the prepare's language targeting and declaration-closure
        // promotion decide on.
        repo.write("README.md", "# scratch\n\nsecond\n");
        repo.commit_all("md edit");
        let manifest = Manifest::build(&repo.root);
        let digest = ModuleScaffolding::inputs_digest("go", &manifest.entries);
        let correct = store
            .scaffolding("go", &record.cache_key, &digest)
            .expect("the cold scan records the go scaffolding under its observed inputs");
        // A pure-intermediate module has no `File` child, so only the
        // scaffolding record can carry it; a leaf module is the one whose
        // omission leaves a reused unit's declarations uncovered.
        let intermediate = correct
            .modules
            .iter()
            .find(|m| !correct.files.contains_key(*m))
            .expect("the Go fixture carries a pure-intermediate module")
            .clone();
        let leaf = correct
            .files
            .keys()
            .find(|m| **m != intermediate)
            .expect("the Go fixture carries a file-anchored package module")
            .clone();

        // The poisoned record: the same inputs digest, both modules and every
        // edge naming them dropped, the units, refs and rooted scaffolding left
        // intact.
        let mut poisoned = correct.clone();
        poisoned
            .modules
            .retain(|m| m != &intermediate && m != &leaf);
        poisoned
            .language_edges
            .retain(|(_, m)| m != &intermediate && m != &leaf);
        poisoned
            .edges
            .retain(|(a, b)| a != &intermediate && a != &leaf && b != &intermediate && b != &leaf);
        poisoned.files.remove(&intermediate);
        poisoned.files.remove(&leaf);
        assert_ne!(poisoned, correct, "the poison must genuinely omit modules");
        store
            .put_scaffolding("go", &poisoned, &record.cache_key, &digest)
            .unwrap();
        store.save_index().unwrap();
        assert_eq!(
            store
                .scaffolding("go", &record.cache_key, &digest)
                .expect("the poisoned record is present"),
            poisoned,
            "the fixture must seed the poisoned record before the prepare"
        );
        // Language-granularity prepare targeting judges the go fact set
        // complete as a whole: the scaffolding-only poison leaves its units, refs
        // and rooted scaffolding intact, so `language_fact_set_complete` holds
        // and `prepare_language_targets` does not target go. The promotion below
        // is therefore the declaration-closure record check in `prepare_impl`,
        // never the whole-language shape check.
        let observed_go: BTreeMap<String, String> = manifest
            .entries
            .iter()
            .filter(|(rel, _)| language_of(rel) == "go")
            .map(|(rel, oid)| (rel.clone(), oid.clone()))
            .collect();
        let poisoned_set = store
            .language_fact_set("go", &record.cache_key)
            .expect("the poisoned go fact set is still stored");
        assert_eq!(
            poisoned_set.units, observed_go,
            "the scaffolding poison leaves the go units intact"
        );
        assert_eq!(
            poisoned_set.refs, observed_go,
            "the scaffolding poison leaves the go refs intact"
        );
        assert!(
            language_fact_set_complete("go", Some(&poisoned_set), &observed_go),
            "a scaffolding-only poison still passes the whole-language fact-set shape check"
        );
        let view = FactSetView {
            fact_sets: BTreeMap::from([("go".to_string(), poisoned_set)]),
            observed: BTreeMap::from([("go".to_string(), observed_go)]),
        };
        assert!(
            !prepare_language_targets(&view).contains("go"),
            "the whole-language shape check does not target go; the promotion is the declaration-closure record check"
        );
        drop(store);

        // The poisoned arm: the go fact set is complete by shape, but its
        // scaffolding cannot reproduce its observed declarations, so the
        // declaration-closure check promotes every Go file into the target set
        // and none stays reusable.
        let prepared = apg::incremental::prepare(&repo.root, &repo.apg_root(), &config, false);
        assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
        let reused: BTreeSet<String> = prepared
            .reuse_candidates
            .iter()
            .map(|f| f.rel.clone())
            .collect();
        assert!(
            prepared.targets_rel.contains("README.md"),
            "the edited md file is the stage-1 target: {:?}",
            prepared.targets_rel
        );
        for file in ["a/a.go", "b/b.go"] {
            assert!(
                prepared.targets_rel.contains(file),
                "an incomplete record must promote its language's file ({file}): {:?}",
                prepared.targets_rel
            );
            assert!(
                !reused.contains(file),
                "a promoted file is re-emitted, never spliced ({file}): {reused:?}"
            );
        }

        // The control arm: the same tree state with the complete record
        // restored — the go fact set complete by shape and its scaffolding
        // reproducing every observed declaration — keeps the language skipped
        // and reused: the promotion is the record's incompleteness, never the
        // edit.
        let store = FactStore::at(store_root).load();
        store
            .put_scaffolding("go", &correct, &record.cache_key, &digest)
            .unwrap();
        store.save_index().unwrap();
        drop(store);
        let prepared = apg::incremental::prepare(&repo.root, &repo.apg_root(), &config, false);
        assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
        let reused: BTreeSet<String> = prepared
            .reuse_candidates
            .iter()
            .map(|f| f.rel.clone())
            .collect();
        for file in ["a/a.go", "b/b.go"] {
            assert!(
                !prepared.targets_rel.contains(file),
                "a complete record keeps the stream skipped ({file}): {:?}",
                prepared.targets_rel
            );
            assert!(
                reused.contains(file),
                "the recorded stream stays a reuse candidate ({file}): {reused:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A non-forced reuse scan must never publish a Language set a forced
    /// rebuild would not: a shared fact store whose record for a language is
    /// foreign or partial — incomplete as that language's whole fact set
    /// ([`apg::cache::language_fact_set_complete`]) — and a reused unit that
    /// names a language root as an unresolved target, both make the recorded
    /// Language set untrustworthy. A language whose stored fact set is absent
    /// or incomplete is a scan target whose frontend reruns instead of being
    /// reused from the store, while the other languages' complete fact sets are
    /// spared and reused; the scan's one full-store assembly merges the
    /// re-emitted stream with the cached facts into one graph and publishes it
    /// through the one full bulk load, so the published Language set equals a
    /// `--force` rebuild's — `json` present as a real `Language` (never replaced
    /// by an `UnresolvedTarget` placeholder) and no spurious `dockerfile` root
    /// or foreign module leaking out of the poisoned record.
    ///
    /// A scratch `/tmp` repo (`README.md` + `data.json`, plus the fixture's own
    /// `.gitignore`) records the `md`/`json`/`misc` structural streams on one
    /// cold full-load scan. Two arms then poison the reuse state in isolation,
    /// each with `db.lbug` discarded (the fact store kept) so the scan passes
    /// the unchanged-tree fast path and reaches the warm probe:
    ///
    /// - a foreign `json` scaffolding record — it attests a `dockerfile`
    ///   Language and roots a module there, so the `json` fact set is no longer
    ///   complete as a whole (its scaffolding attests another root and a module
    ///   not rooted under `json`) — which a trusted cache merge would fold into
    ///   the assembled graph; the `md` and `misc` fact sets stay complete and
    ///   are spared;
    /// - a genuine record beside an `unresolved` node naming `json` injected
    ///   into the unchanged `README.md` unit, which leaves every fact set
    ///   complete by shape yet the assembled graph would admit the placeholder
    ///   before the skipped json root — the shadow check, never fact-set
    ///   completeness, rejects it.
    ///
    /// Each arm's untrusted record or shadowing unit makes the json stream a
    /// scan target and reruns the json frontend (no `warm cache`), and with
    /// `db.lbug` discarded the absent previous database takes the full-scan
    /// fallback (`FullScanReason::NoPreviousDatabase` — the `[scan] no usable
    /// previous worktree database … — full scan` line) and the scan runs the one
    /// full-store assembly and one full bulk load (`graph (full load):` /
    /// `[load] writing parquet load files`); each arm's published Language set
    /// and code identities must match a subsequent `--force` rebuild's. Both
    /// poisons are then re-posed for the ordinary `prepare`: with a changed
    /// `README.md` as the sole stage-1 target, the foreign record's
    /// whole-language incomplete fact set targets json and the shadowing
    /// unchanged unit is promoted by the shadow check, putting the json stream
    /// out of reuse into the target set, while the complete `misc` fact set is
    /// spared and stays a reuse candidate.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/struct frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn foreign_partial_record_never_publishes_a_wrong_language_set() {
        use apg::cache::{
            CacheKey, FactSetView, FragNode, Manifest, ModuleScaffolding, ScanConfigKey,
            language_fact_set_complete,
        };
        use apg::testutil::{ApgCommand, Repo};
        use std::collections::BTreeMap;

        let repo = Repo::new("foreign-partial-record");
        repo.write("README.md", "# scratch\n");
        repo.write("data.json", "{\"a\": 1}\n");
        repo.commit_all("fixture");
        let home = std::env::temp_dir().join(format!(
            "apg-foreign-partial-record-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let scan = || {
            ApgCommand::new(&["scan", "."])
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .output()
        };

        // The cold full scan records the complete baseline every reuse scan
        // must reproduce: a json Language and the md/json fact units.
        let cold = scan();
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        let cold_err = String::from_utf8_lossy(&cold.stderr).into_owned();
        assert!(
            cold_err.contains("graph (full load):")
                && cold_err.contains("[load] writing parquet load files"),
            "the cold scan must run the one full-store assembly and the one full bulk load: {cold_err}"
        );
        let scan_languages: Vec<String> = cold_err
            .lines()
            .find_map(|line| line.strip_prefix("Languages: "))
            .expect("the scan reports its language selection")
            .split(", ")
            .map(str::to_string)
            .collect();

        // The db's Language/UnresolvedTarget FQNs, read from the derived index
        // — the one observable a forced rebuild is compared against.
        let fqns = |dir: &std::path::Path, query: &str| -> BTreeSet<String> {
            let db_path = dir.join("apg/.trans/db.lbug");
            let db =
                lbug::Database::new(&db_path, apg::testutil::fixture_db_config().read_only(true))
                    .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
            let conn = lbug::Connection::new(&db).unwrap();
            let (_, rows) = apg::artifacts::probe::query_rows(&conn, query).unwrap();
            rows.into_iter()
                .filter_map(|row| row.into_iter().next())
                .collect()
        };
        let language_query = "MATCH (n:Language) RETURN n.fqn";
        let baseline_languages = fqns(&repo.root, language_query);
        assert!(
            baseline_languages.contains("json"),
            "the fixture must publish a json Language: {baseline_languages:?}"
        );
        assert!(
            baseline_languages.contains("md"),
            "the fixture must publish an md Language: {baseline_languages:?}"
        );

        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
        let record: ScanRecord = postcard::from_bytes(
            &store
                .scan(worktree_id(&repo.root))
                .expect("the cold scan records this worktree's scan row"),
        )
        .expect("decode the scan record");
        let cache_key = record.cache_key.clone();
        let manifest = Manifest::build(&repo.root);
        let json_digest = ModuleScaffolding::inputs_digest("json", &manifest.entries);
        let correct = store
            .scaffolding("json", &cache_key, &json_digest)
            .expect("the cold scan records the json scaffolding");
        let md_oid = manifest
            .entries
            .get("README.md")
            .expect("README.md is a tracked file")
            .clone();
        // The observed file set per present language, pruned exactly as the
        // scan prunes it: the tool-owned top-level `apg/` layout and any
        // `.terraform` segment carry no fact unit.
        let observed_sets = |manifest: &Manifest| -> BTreeMap<String, BTreeMap<String, String>> {
            let mut by_lang: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
            for lang in ["md", "json", "misc"] {
                let files: BTreeMap<String, String> = manifest
                    .entries
                    .iter()
                    .filter(|(rel, _)| {
                        rel.as_str() != "apg"
                            && !rel.starts_with("apg/")
                            && !rel
                                .split('/')
                                .any(|seg| seg.eq_ignore_ascii_case(".terraform"))
                            && language_of(rel) == lang
                    })
                    .map(|(rel, oid)| (rel.clone(), oid.clone()))
                    .collect();
                by_lang.insert(lang.to_string(), files);
            }
            by_lang
        };
        let observed = observed_sets(&manifest);
        assert!(
            observed["json"].contains_key("data.json")
                && observed["md"].contains_key("README.md")
                && observed["misc"].contains_key(".gitignore"),
            "the fixture must observe each present language's file: {observed:?}"
        );
        // Baseline: every present language's stored fact set is complete as a
        // whole — units and refs equal its observed files, scaffolding present
        // and rooted under the language.
        for (lang, files) in &observed {
            let set = store
                .language_fact_set(lang, &cache_key)
                .unwrap_or_else(|| panic!("the cold scan records the {lang} fact set"));
            assert!(
                language_fact_set_complete(lang, Some(&set), files),
                "the cold scan's {lang} fact set is complete as a whole"
            );
        }

        // Discard only the derived index, keeping the fact store: a fresh
        // `db.lbug` on an unchanged tree returns on the fast path before the
        // warm probe ever sees the record.
        let discard_db = || {
            for suffix in ["", ".wal", ".shm"] {
                let _ = std::fs::remove_file(repo.root.join(format!("apg/.trans/db.lbug{suffix}")));
            }
        };

        // Arm 1 — a foreign record and no shadowing unit. The json scaffolding
        // attests another Language and roots a module there, so a trusted cache
        // merge would fold that foreign module into the assembled graph.
        let mut foreign = correct.clone();
        foreign.languages.push("dockerfile".to_string());
        foreign.modules.push("dockerfile.scratch".to_string());
        foreign.modules.sort();
        foreign.modules.dedup();
        foreign
            .language_edges
            .push(("dockerfile".to_string(), "dockerfile.scratch".to_string()));
        foreign.language_edges.sort();
        foreign.language_edges.dedup();
        assert_ne!(foreign, correct, "the poison must change the record");
        store
            .put_scaffolding("json", &foreign, &cache_key, &json_digest)
            .unwrap();
        store.save_index().unwrap();
        assert!(
            store
                .scaffolding("json", &cache_key, &json_digest)
                .is_some_and(|s| s.languages.iter().any(|l| l == "dockerfile")
                    && s.modules.iter().any(|m| m == "dockerfile.scratch")),
            "the fixture must seed the foreign record before the scan"
        );
        // Language-granularity completeness judges the json fact set as a
        // whole: the foreign scaffolding attests another root and a module not
        // rooted under `json`, so `language_fact_set_complete` is false and
        // `prepare_language_targets` targets json — while the `md` and `misc`
        // fact sets stay complete and are spared.
        let foreign_set = store
            .language_fact_set("json", &cache_key)
            .expect("the poisoned json fact set is still stored");
        assert_eq!(
            foreign_set.scaffolding.as_ref(),
            Some(&foreign),
            "the foreign scaffolding is the json fact set's recorded scaffolding"
        );
        assert!(
            !language_fact_set_complete("json", Some(&foreign_set), &observed["json"]),
            "a foreign scaffolding record must leave the json fact set incomplete"
        );
        for lang in ["md", "misc"] {
            let set = store
                .language_fact_set(lang, &cache_key)
                .expect("the cold scan records the language's fact set");
            assert!(
                language_fact_set_complete(lang, Some(&set), &observed[lang]),
                "the {lang} fact set must stay complete — spared by the json poison"
            );
        }
        let view = FactSetView {
            fact_sets: observed
                .keys()
                .filter_map(|lang| {
                    store
                        .language_fact_set(lang, &cache_key)
                        .map(|set| (lang.clone(), set))
                })
                .collect(),
            observed: observed.clone(),
        };
        assert_eq!(
            prepare_language_targets(&view),
            BTreeSet::from(["json".to_string()]),
            "whole-language completeness targets only the poisoned json language, sparing md and misc"
        );
        // Release the store's lock before the child opens it.
        drop(store);
        discard_db();

        let foreign_out = scan();
        let foreign_err = String::from_utf8_lossy(&foreign_out.stderr).into_owned();
        assert!(
            foreign_out.status.success(),
            "foreign-record reuse scan failed: {foreign_err}"
        );
        assert!(
            !foreign_err.contains("[scan] warm cache"),
            "a foreign record must not be trusted as a warm cache: {foreign_err}"
        );
        assert!(
            foreign_err.contains(
                "[scan] no usable previous worktree database (absent, unreadable, or carrying pending state) to derive the full code universe — full scan"
            ),
            "the foreign record leaves json's fact set incomplete and targets it; with db.lbug discarded, the absent previous database must take the full-scan fallback: {foreign_err}"
        );
        assert!(
            !foreign_err.contains("[scan] incremental:"),
            "the promoted target set with an absent previous database must not log an incremental prepare: {foreign_err}"
        );
        assert!(
            foreign_err.contains("[scan] running json frontend"),
            "the foreign record's language must rerun rather than be reused: {foreign_err}"
        );
        assert!(
            foreign_err.contains("graph (full load):")
                && foreign_err.contains("[load] writing parquet load files"),
            "the scan must assemble the one full-store graph and run the one full bulk load: {foreign_err}"
        );
        let foreign_languages = fqns(&repo.root, language_query);
        assert!(
            foreign_languages.contains("json"),
            "the foreign record's language must stay published: {foreign_languages:?}"
        );
        assert!(
            !foreign_languages.contains("dockerfile"),
            "a foreign record must not publish a spurious dockerfile Language: {foreign_languages:?}"
        );
        let foreign_code = code_identities(&repo.root);
        assert!(
            !foreign_code.contains("dockerfile.scratch"),
            "a foreign record's module must never enter the assembled graph: {foreign_code:?}"
        );

        // Arm 2 — a genuine record plus a reused unit that names the json
        // Language root as an unresolved target. Restore the cold record so the
        // record check cannot mask this arm; the shadowing unit alone must make
        // the warm probe miss.
        let mut store = FactStore::resolve(&repo.apg_root()).expect("reopen the shared fact store");
        store
            .put_scaffolding("json", &correct, &cache_key, &json_digest)
            .unwrap();
        let (mut md_frag, md_root) = store
            .candidate("md", "README.md", &md_oid, &cache_key)
            .expect("arm 1 re-records the README.md unit");
        md_frag.nodes.push(FragNode {
            fqn: "json".into(),
            kind: "unresolved".into(),
            path: String::new(),
            start: 0,
            end: 0,
            start_line: 0,
            end_line: 0,
            code_type: String::new(),
            params: Vec::new(),
            category: Some("external".into()),
            status: None,
        });
        store.put(&md_frag, &md_root, &cache_key).unwrap();
        store.save_index().unwrap();
        assert!(
            store
                .scaffolding("json", &cache_key, &json_digest)
                .is_some_and(|s| s.languages.iter().all(|l| l == "json")),
            "arm 2 must start from a genuine json record"
        );
        assert!(
            store
                .candidate("md", "README.md", &md_oid, &cache_key)
                .is_some_and(|(frag, _)| frag
                    .nodes
                    .iter()
                    .any(|n| n.kind == "unresolved" && n.fqn == "json")),
            "the fixture must seed the shadowing unresolved target"
        );
        // The shadowing unit changes no fact set's shape — md's units/refs
        // still equal its observed files and json's record is genuine — so
        // every fact set is complete by shape and `prepare_language_targets`
        // does not target json; the shadow check, never the whole-language
        // completeness check, must reject the reuse.
        for (lang, files) in &observed {
            let set = store
                .language_fact_set(lang, &cache_key)
                .expect("the fact set is still stored");
            assert!(
                language_fact_set_complete(lang, Some(&set), files),
                "the shadowing unit leaves the {lang} fact set complete by shape"
            );
        }
        let view = FactSetView {
            fact_sets: observed
                .keys()
                .filter_map(|lang| {
                    store
                        .language_fact_set(lang, &cache_key)
                        .map(|set| (lang.clone(), set))
                })
                .collect(),
            observed: observed.clone(),
        };
        assert!(
            prepare_language_targets(&view).is_empty(),
            "no fact set is incomplete by shape; the shadow check is what rejects the reuse"
        );
        drop(store);
        discard_db();

        let shadow_out = scan();
        let shadow_err = String::from_utf8_lossy(&shadow_out.stderr).into_owned();
        assert!(
            shadow_out.status.success(),
            "shadowing reuse scan failed: {shadow_err}"
        );
        assert!(
            !shadow_err.contains("[scan] warm cache"),
            "a shadowing unit must not be trusted as a warm cache: {shadow_err}"
        );
        assert!(
            shadow_err.contains(
                "[scan] no usable previous worktree database (absent, unreadable, or carrying pending state) to derive the full code universe — full scan"
            ),
            "the shadowing unit promotes the json stream and, with db.lbug discarded, the absent previous database must take the full-scan fallback: {shadow_err}"
        );
        assert!(
            !shadow_err.contains("[scan] incremental:"),
            "the promoted target set with an absent previous database must not log an incremental prepare: {shadow_err}"
        );
        assert!(
            shadow_err.contains("[scan] running json frontend"),
            "the shadowed json language must rerun rather than be reused: {shadow_err}"
        );
        assert!(
            shadow_err.contains("graph (full load):")
                && shadow_err.contains("[load] writing parquet load files"),
            "the scan must assemble the one full-store graph and run the one full bulk load: {shadow_err}"
        );
        let shadow_languages = fqns(&repo.root, language_query);
        assert!(
            shadow_languages.contains("json"),
            "json must be published as a Language, not shadowed by the unresolved placeholder: {shadow_languages:?}"
        );
        assert!(
            !fqns(&repo.root, "MATCH (n:UnresolvedTarget) RETURN n.fqn").contains("json"),
            "json must be a real Language, never an UnresolvedTarget"
        );
        let shadow_code = code_identities(&repo.root);
        assert!(
            !shadow_err.contains("spec drift"),
            "the shadowing reuse scan must not abort with spec drift: {shadow_err}"
        );

        // The oracle: a forced rebuild of the same tree publishes the same
        // Language set and the same code identities both arms' scans must match.
        let forced = ApgCommand::new(&["scan", ".", "--force"])
            .cwd(&repo.root)
            .env("HOME", &home_s)
            .output();
        assert!(
            forced.status.success(),
            "forced rebuild: {}",
            String::from_utf8_lossy(&forced.stderr)
        );
        let forced_languages = fqns(&repo.root, language_query);
        let forced_code = code_identities(&repo.root);
        assert_eq!(
            foreign_languages, forced_languages,
            "the foreign-record reuse scan's Language set must equal a forced rebuild's"
        );
        assert_eq!(
            shadow_languages, forced_languages,
            "the shadowing reuse scan's Language set must equal a forced rebuild's"
        );
        assert_eq!(
            foreign_code, forced_code,
            "the foreign-record reuse scan's code identities must equal a forced rebuild's"
        );
        assert_eq!(
            shadow_code, forced_code,
            "the shadowing reuse scan's code identities must equal a forced rebuild's"
        );

        // The prepare arms — the incremental prepare's own language-fact-set
        // targeting and promotion decision. A changed README makes `md` the one
        // stage-1 target, so `json` keeps a non-empty observed set with no
        // target of its own: the foreign record leaves json's whole fact set
        // incomplete (`prepare_language_targets` targets json), while the
        // shadowing unchanged unit leaves every fact set complete by shape (only
        // the shadow check promotes json), and in both arms the complete `misc`
        // fact set is spared and stays a reuse candidate.
        // The `Languages:` line lists every installed language (cobol included),
        // which the cache key folds even though a first scan spawns only the
        // present-file languages' frontends; the scan config also folds each
        // selected frontend's opaque `frontends.<id>` option map into the key
        // (there is no typed dialect field).
        let config = ScanConfigKey {
            languages: scan_languages,
            classification: apg::cache::classification_digest(
                apg::classify::ApgConfig::load(&repo.root).as_ref(),
            ),
            ..Default::default()
        };
        assert_eq!(
            CacheKey::compute(&config),
            cache_key,
            "the fixture must rebuild the cold scan's cache key"
        );
        repo.write("README.md", "# scratch\n\nsecond\n");
        repo.commit_all("md edit");
        let manifest = Manifest::build(&repo.root);
        let json_digest = ModuleScaffolding::inputs_digest("json", &manifest.entries);
        let misc_oid = manifest
            .entries
            .get(".gitignore")
            .expect(".gitignore is a tracked file")
            .clone();
        let observed_now = observed_sets(&manifest);

        let store = FactStore::resolve(&repo.apg_root()).expect("reopen the shared fact store");
        store
            .put_scaffolding("json", &foreign, &cache_key, &json_digest)
            .unwrap();
        store.save_index().unwrap();
        // The prepare view: the md edit makes md incomplete against its observed
        // files, the foreign scaffolding makes json incomplete as a whole, and
        // misc stays complete — so the language target set is exactly md + json.
        let view = FactSetView {
            fact_sets: observed_now
                .keys()
                .filter_map(|lang| {
                    store
                        .language_fact_set(lang, &cache_key)
                        .map(|set| (lang.clone(), set))
                })
                .collect(),
            observed: observed_now.clone(),
        };
        assert_eq!(
            prepare_language_targets(&view),
            BTreeSet::from(["json".to_string(), "md".to_string()]),
            "the md edit targets md and the foreign json record leaves json incomplete; misc is complete and spared"
        );
        drop(store);
        let prepared = apg::incremental::prepare(&repo.root, &repo.apg_root(), &config, false);
        assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
        assert!(
            prepared.targets_rel.contains("README.md"),
            "the edited md file is the stage-1 target: {:?}",
            prepared.targets_rel
        );
        assert!(
            prepared.targets_rel.contains("data.json"),
            "the foreign record leaves json's fact set incomplete and targets it: {:?}",
            prepared.targets_rel
        );
        assert!(
            !prepared
                .reuse_candidates
                .iter()
                .any(|f| f.rel == "data.json"),
            "a promoted json file is re-emitted by its frontend, never reused from the store: {:?}",
            prepared.reuse_candidates
        );
        assert!(
            !prepared.targets_rel.contains(".gitignore"),
            "the complete misc fact set is spared, not targeted: {:?}",
            prepared.targets_rel
        );
        assert!(
            prepared
                .reuse_candidates
                .iter()
                .any(|f| f.rel == ".gitignore"),
            "the complete misc language's file stays a reuse candidate: {:?}",
            prepared.reuse_candidates
        );

        let mut store = FactStore::resolve(&repo.apg_root()).expect("reopen the shared fact store");
        store
            .put_scaffolding("json", &correct, &cache_key, &json_digest)
            .unwrap();
        let (mut misc_frag, misc_root) = store
            .candidate("misc", ".gitignore", &misc_oid, &cache_key)
            .expect("the store records the .gitignore unit");
        misc_frag.nodes.push(FragNode {
            fqn: "json".into(),
            kind: "unresolved".into(),
            path: String::new(),
            start: 0,
            end: 0,
            start_line: 0,
            end_line: 0,
            code_type: String::new(),
            params: Vec::new(),
            category: Some("external".into()),
            status: None,
        });
        store.put(&misc_frag, &misc_root, &cache_key).unwrap();
        store.save_index().unwrap();
        // The shadowing unit changes no fact set's shape: against the edited
        // manifest only the changed md language is incomplete, json and misc
        // stay complete — so `prepare_language_targets` does not target json;
        // the shadow check alone promotes it below.
        let view = FactSetView {
            fact_sets: observed_now
                .keys()
                .filter_map(|lang| {
                    store
                        .language_fact_set(lang, &cache_key)
                        .map(|set| (lang.clone(), set))
                })
                .collect(),
            observed: observed_now.clone(),
        };
        assert_eq!(
            prepare_language_targets(&view),
            BTreeSet::from(["md".to_string()]),
            "only the changed md language is a fact-set target; the shadow check alone promotes json"
        );
        drop(store);
        let prepared = apg::incremental::prepare(&repo.root, &repo.apg_root(), &config, false);
        assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
        assert!(
            prepared.targets_rel.contains("data.json"),
            "a reused unit shadowing the json root must promote the json stream: {:?}",
            prepared.targets_rel
        );
        assert!(
            !prepared
                .reuse_candidates
                .iter()
                .any(|f| f.rel == "data.json"),
            "a promoted json file is re-emitted by its frontend, never reused from the store: {:?}",
            prepared.reuse_candidates
        );
        assert!(
            !prepared.targets_rel.contains(".gitignore"),
            "the complete misc fact set is spared, not targeted: {:?}",
            prepared.targets_rel
        );
        assert!(
            prepared
                .reuse_candidates
                .iter()
                .any(|f| f.rel == ".gitignore"),
            "the complete misc language's file stays a reuse candidate: {:?}",
            prepared.reuse_candidates
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Delta scaling on a real scratch repo (candidate binary only): at a FIXED
    /// tracked-file scale, both a one-file and a wider (several-file) committed
    /// post-commit rescan finish under a fixed wall bound (a serial-pass noise
    /// tolerance documented on `WALL_BOUND_MS`), and the
    /// `ingest-assembly` phase does not grow with delta width — the full-store
    /// assembly merges the spawned go frontend's emitted stream (all ten Go
    /// files in both rescans) with the cached facts, so it has no delta term.
    /// Under the per-language spawn rule both committed Go rescans spawn ONLY
    /// the go frontend (the misc `go.mod` and `.gitignore` are skipped and their
    /// facts reused) and publish through the one full bulk load (`graph (full
    /// load):` / `[load] writing parquet load files`, rebuilt on the session's
    /// held connection), while a `--force` scan of the SAME tree runs a
    /// from-scratch in-process full load (`[load] Database::new`). The measured
    /// figures are printed on one stable, greppable line for the gate report to
    /// quote. Self-contained (`global.constraint.self-contained-tests`):
    /// scratch `/tmp` repo only.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn delta_scaling_bounds_and_assembly_flatness_on_a_scratch_repo() {
        use apg::testutil::{ApgCommand, Repo};

        // A fixed wall bound on each committed delta, a fixed tracked-file
        // scale, and a delta WIDER than one file (six changed in one commit).
        // `WALL_BOUND_MS` is a serial-pass noise tolerance calibrated to the
        // serial-pass measurement in the pinned-scale serial pass
        // (`E2E_PINNED_SCALE_SCENARIOS`).
        const WALL_BOUND_MS: u128 = 30_000;
        const TRACKED_FILES: usize = 10;
        const WIDE_DELTA_FILES: usize = 6;

        let repo = Repo::new("delta-scaling");
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        for i in 0..TRACKED_FILES {
            repo.write(
                &format!("src/f{i}.go"),
                &format!("package src\n\nfunc F{i}() int {{ return {i} }}\n"),
            );
        }
        repo.commit_all("fixture");
        assert!(repo.is_clean(), "the fixture tree must be clean");

        let home =
            std::env::temp_dir().join(format!("apg-delta-scaling-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();

        // Run one scan and return `(wall_ms, ingest_assembly_ns, db_load_ns,
        // stderr)`. The machine-readable `[timing-json]` line is the per-phase
        // report; the wall is measured around the whole process spawn.
        let scan = |args: &[&str]| -> (u128, u64, u64, String) {
            let started = std::time::Instant::now();
            let out = ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .output();
            let wall_ms = started.elapsed().as_millis();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            let line = stderr
                .lines()
                .find(|l| l.starts_with(apg::timing::MACHINE_PREFIX))
                .unwrap_or_else(|| panic!("no [timing-json] line in: {stderr}"));
            let json = line
                .strip_prefix(apg::timing::MACHINE_PREFIX)
                .unwrap_or(line);
            let value: serde_json::Value = serde_json::from_str(json)
                .unwrap_or_else(|e| panic!("bad timing JSON {line}: {e}"));
            let assembly = value
                .get("ingest_assembly_ns")
                .and_then(|v| v.as_u64())
                .unwrap_or_else(|| panic!("ingest_assembly_ns missing: {line}"));
            let db_load = value
                .get("db_load_ns")
                .and_then(|v| v.as_u64())
                .unwrap_or_else(|| panic!("db_load_ns missing: {line}"));
            (wall_ms, assembly, db_load, stderr)
        };

        // The frontends a scan spawned, read off its `[scan] running <lang>`
        // progress lines.
        let spawns = |err: &str| -> Vec<String> {
            err.lines()
                .filter_map(|l| {
                    l.strip_prefix("[scan] running ")
                        .and_then(|r| r.strip_suffix(" frontend..."))
                        .map(str::to_owned)
                })
                .collect()
        };

        // The cold full scan: no previous database, so it runs the in-process
        // full load and records the baseline database and fact store the
        // rescans diff against.
        let (_, _, _, cold_err) = scan(&["scan", "."]);
        assert!(
            cold_err.contains("graph (full load):") && cold_err.contains("[load] Database::new"),
            "the cold scan must be a from-scratch full load: {cold_err}"
        );

        // A ONE-FILE committed delta (a body-only edit: no signature change).
        repo.write("src/f0.go", "package src\n\nfunc F0() int { return 100 }\n");
        repo.commit_all("one-file delta");
        let (one_wall_ms, one_asm_ns, one_db_ns, one_err) = scan(&["scan", "."]);
        assert_eq!(
            spawns(&one_err),
            vec!["go".to_string()],
            "a one-file Go edit must spawn only the go frontend: {one_err}"
        );
        assert!(
            one_err.contains("graph (full load):")
                && one_err.contains("[load] writing parquet load files")
                && one_err.contains("[load] db.lbug rebuilt on the session's held connection"),
            "a committed one-file Go delta must run the one full-store assembly and bulk load: {one_err}"
        );

        // A WIDE committed delta: several files changed in one commit, at the
        // SAME tracked-file scale (so the only variable is delta width).
        for i in 1..=WIDE_DELTA_FILES {
            repo.write(
                &format!("src/f{i}.go"),
                &format!("package src\n\nfunc F{i}() int {{ return {} }}\n", 1000 + i),
            );
        }
        repo.commit_all("wide delta");
        let (wide_wall_ms, wide_asm_ns, wide_db_ns, wide_err) = scan(&["scan", "."]);
        assert_eq!(
            spawns(&wide_err),
            vec!["go".to_string()],
            "a wide Go edit must spawn only the go frontend: {wide_err}"
        );
        assert!(
            wide_err.contains("graph (full load):")
                && wide_err.contains("[load] writing parquet load files")
                && wide_err.contains("[load] db.lbug rebuilt on the session's held connection"),
            "a committed wide Go delta must run the one full-store assembly and bulk load: {wide_err}"
        );

        // A `--force` scan of the SAME tree: close the session, discard the
        // index and rebuild from scratch — the from-scratch full load the
        // rescan's full bulk load is measured against.
        let (_, _, force_db_ns, force_err) = scan(&["scan", ".", "--force"]);
        assert!(
            force_err.contains("graph (full load):") && force_err.contains("[load] Database::new"),
            "--force must run the from-scratch in-process full load: {force_err}"
        );

        // (1) Both committed deltas finish under the fixed wall bound.
        assert!(
            one_wall_ms < WALL_BOUND_MS,
            "one-file delta wall {one_wall_ms}ms must be under {WALL_BOUND_MS}ms"
        );
        assert!(
            wide_wall_ms < WALL_BOUND_MS,
            "wide delta wall {wide_wall_ms}ms must be under {WALL_BOUND_MS}ms"
        );

        // (2) The full-store assembly has NO delta term: at a fixed tracked-file
        // scale the spawned go frontend's emitted stream (all ten Go files in
        // both rescans) drives `ingest-assembly`, so a six-file rescan must not
        // grow it proportionally to delta width (6x). Allow a 2x + 2 ms bracket
        // for scheduling noise; the point is no width growth.
        let assembly_cap_ns = one_asm_ns.saturating_mul(2).saturating_add(2_000_000);
        assert!(
            wide_asm_ns <= assembly_cap_ns,
            "ingest-assembly must not grow with delta width: one={one_asm_ns}ns wide={wide_asm_ns}ns (cap {assembly_cap_ns}ns)"
        );

        // (3) Both rescans ran the full-store assembly and bulk load (asserted
        // above), the force scan ran the from-scratch full load. Print all
        // figures.
        println!(
            "delta scaling: one_file_wall_ms={one_wall_ms} wide_wall_ms={wide_wall_ms} \
             one_assembly_ns={one_asm_ns} wide_assembly_ns={wide_asm_ns} \
             rescan_db_load_ns={one_db_ns} force_db_load_ns={force_db_ns} \
             wide_rescan_db_load_ns={wide_db_ns}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The changed-tree per-language spawn selection: a scan spawns only the
    /// installed frontends whose language owns a changed/added/removed file — the
    /// changed paths mapped through `language_of` plus the manifest claim selector
    /// (`manifest_language`), bucketed by `language_bucket` — in a single spawn
    /// round (no signature-cascade round and no whole-language widening); a
    /// skipped language's facts and module scaffolding survive from the fact
    /// store, and each targeted scan's database equals a `--force` rebuild on
    /// every table.
    ///
    /// A scratch `/tmp` Go + SQL tree (plus the fixture's `README.md` and
    /// `.gitignore`) has four installed present-file languages — `go`, `sql`,
    /// `md`, `misc`. Four changed-tree arms:
    ///
    /// 1. a `README.md` edit — the plain changed-path mapping: only `md` spawns,
    ///    while the skipped `go`/`sql`/`misc` facts and module scaffolding
    ///    survive from the store;
    /// 2. a `go.mod` edit — the manifest claim selector: `misc` from `language_of`
    ///    plus `go` from `manifest_language`, so only `go` and `misc` spawn;
    /// 3. a Go `Leaf` signature change — only `go` spawns, once (no cascade round
    ///    re-spawns the language);
    /// 4. a Go `Leaf` signature change beside a removed `Db/Other.sql` — `go`
    ///    (the changed language) and `sql` (the removed file's language) spawn
    ///    once each in a single round (never `md`/`misc`, and no whole-language
    ///    SQL widening round), and the deleted file's rows are gone.
    ///
    /// Every targeted scan's database must equal a `--force` rebuild of the same
    /// tree row for row across every node and rel table. Scratch `/tmp` repo +
    /// candidate binary + spawned Go/SQL frontends: real I/O, so this is
    /// `#[ignore]`d e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go+sql frontends/fact store/db.lbug/git); run via cargo test-e2e"]
    fn changed_tree_scan_spawns_only_target_languages() {
        use apg::cache::{Manifest, ModuleScaffolding};
        use apg::testutil::{ApgCommand, Repo};
        use std::collections::BTreeMap;

        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost or
        /// duplicated row fails. The `Scan` row's wall-clock `scanned_at` and
        /// the rel properties encoding are normalised so the two arms compare
        /// semantics rather than storage detail.
        fn every_table_snapshot(path: &std::path::Path) -> BTreeMap<String, usize> {
            let db = lbug::Database::new(path, apg::testutil::fixture_db_config().read_only(true))
                .unwrap();
            let conn = lbug::Connection::new(&db).unwrap();
            let (names, tables) =
                apg::artifacts::probe::query_rows(&conn, "CALL show_tables() RETURN name, type")
                    .unwrap();
            let name_i = apg::artifacts::probe::column_index(&names, "name").unwrap();
            let type_i = apg::artifacts::probe::column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = apg::artifacts::probe::cell(&table_row, name_i);
                let kind = apg::artifacts::probe::cell(&table_row, type_i);
                let (tnames, trows) = apg::artifacts::probe::query_rows(
                    &conn,
                    &format!("CALL table_info('{table}') RETURN *"),
                )
                .unwrap();
                let prop_i = apg::artifacts::probe::column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows
                    .iter()
                    .map(|r| apg::artifacts::probe::cell(r, prop_i))
                    .collect();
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
            drop(conn);
            drop(db);
            out
        }

        let repo = Repo::new("spawn-changed-languages");
        let home = std::env::temp_dir().join(format!(
            "apg-spawn-changed-languages-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let db_path = repo.root.join("apg/.trans/db.lbug");

        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write(
            "a/a.go",
            "package a\n\nfunc Leaf(x int) int { return x }\n\nfunc Keep() int { return 42 }\n",
        );
        repo.write(
            "b/b.go",
            "package b\n\nimport \"scratch/a\"\n\nfunc Use() int { return a.Keep() }\n",
        );
        repo.write(
            "Db/Orders.sql",
            "CREATE TABLE dbo.Orders (Id INT NOT NULL)\nGO\n",
        );
        repo.write(
            "Db/Other.sql",
            "CREATE TABLE dbo.Other (Id INT NOT NULL)\nGO\n",
        );
        repo.write("README.md", "# scratch\n\nspawn selection fixture\n");
        repo.commit_all("fixture: Go + SQL + Markdown tree");
        assert!(repo.is_clean(), "the fixture tree must be clean");

        let scan = |args: &[&str]| -> String {
            let out = ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        // The language ids of the `[scan] running <lang> frontend...` lines, in
        // the order the scan emitted them.
        let spawns = |log: &str| -> Vec<String> {
            log.lines()
                .filter_map(|line| {
                    line.strip_prefix("[scan] running ")
                        .and_then(|rest| rest.strip_suffix(" frontend..."))
                        .map(str::to_string)
                })
                .collect()
        };
        let db_fqns = |query: &str| -> BTreeSet<String> {
            let db =
                lbug::Database::new(&db_path, apg::testutil::fixture_db_config().read_only(true))
                    .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
            let conn = lbug::Connection::new(&db).unwrap();
            let (_, rows) = apg::artifacts::probe::query_rows(&conn, query).unwrap();
            rows.into_iter()
                .filter_map(|row| row.into_iter().next())
                .collect()
        };
        let scaffolding_of = |lang: &str| -> Option<ModuleScaffolding> {
            let store = FactStore::resolve(&repo.apg_root()).ok()?;
            let bytes = store.scan(worktree_id(&repo.root))?;
            let record: ScanRecord = postcard::from_bytes(&bytes).ok()?;
            let manifest = Manifest::build(&repo.root);
            let digest = ModuleScaffolding::inputs_digest(lang, &manifest.entries);
            store.scaffolding(lang, &record.cache_key, &digest)
        };
        let fact_unit_present = |lang: &str, rel: &str| -> bool {
            let Ok(store) = FactStore::resolve(&repo.apg_root()) else {
                return false;
            };
            let Some(bytes) = store.scan(worktree_id(&repo.root)) else {
                return false;
            };
            let Ok(record) = postcard::from_bytes::<ScanRecord>(&bytes) else {
                return false;
            };
            let manifest = Manifest::build(&repo.root);
            let Some(oid) = manifest.entries.get(rel) else {
                return false;
            };
            store.has_unit(lang, rel, oid, &record.cache_key)
        };
        // The targeted scan currently in `db.lbug` must equal a `--force` rebuild
        // of the same tree on every table, row for row with multiplicity.
        let assert_force_equal = |label: &str| {
            let targeted = every_table_snapshot(&db_path);
            let _ = scan(&["scan", ".", "--force"]);
            let forced = every_table_snapshot(&db_path);
            let mut discrepancies: Vec<String> = Vec::new();
            for (row, count) in &targeted {
                match forced.get(row) {
                    Some(other) if other == count => {}
                    Some(other) => discrepancies
                        .push(format!("count {row}: targeted {count}, --force {other}")),
                    None => discrepancies.push(format!("only targeted: {row} x{count}")),
                }
            }
            for (row, count) in &forced {
                if !targeted.contains_key(row) {
                    discrepancies.push(format!("only --force: {row} x{count}"));
                }
            }
            assert!(
                discrepancies.is_empty(),
                "{label}: the targeted scan's database must equal a --force rebuild on every \
                 table; {} discrepanc(ies):\n{}",
                discrepancies.len(),
                discrepancies.join("\n")
            );
        };

        // The cold full scan: the baseline every changed-tree arm diffs against.
        // A first scan spawns the present-file languages (go.mod claims Go beside
        // its own misc stream), so all four fixture languages are graphed.
        let cold_log = scan(&["scan", "."]);
        let cold_spawns = spawns(&cold_log);
        for lang in ["go", "sql", "md", "misc"] {
            assert!(
                cold_spawns.iter().any(|l| l == lang),
                "the cold scan must spawn the present-file language {lang}: {cold_log}"
            );
        }
        let cold_languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        for lang in ["go", "sql", "md", "misc"] {
            assert!(
                cold_languages.contains(lang),
                "the cold scan must publish the {lang} Language: {cold_languages:?}"
            );
        }
        let cold_go_modules =
            db_fqns("MATCH (m:Module) WHERE m.fqn STARTS WITH 'go.' RETURN m.fqn");
        assert!(
            cold_go_modules.contains("go.scratch/a"),
            "the Go stream must publish its package modules: {cold_go_modules:?}"
        );
        let cold_sql_modules =
            db_fqns("MATCH (m:Module) WHERE m.fqn STARTS WITH 'sql.' RETURN m.fqn");
        assert!(
            !cold_sql_modules.is_empty(),
            "the SQL stream must publish its modules: {cold_sql_modules:?}"
        );
        let cold_go_functions =
            db_fqns("MATCH (f:Function) WHERE f.fqn STARTS WITH 'go.' RETURN f.fqn");
        assert!(
            cold_go_functions.contains("go.scratch/a.Keep")
                && cold_go_functions.contains("go.scratch/a.Leaf")
                && cold_go_functions.contains("go.scratch/b.Use"),
            "the Go stream must publish its functions: {cold_go_functions:?}"
        );
        let go_scaffold =
            scaffolding_of("go").expect("the cold scan records the go module scaffolding");
        assert!(
            !go_scaffold.modules.is_empty(),
            "the go scaffolding record carries modules: {go_scaffold:?}"
        );
        let sql_scaffold =
            scaffolding_of("sql").expect("the cold scan records the sql module scaffolding");
        assert!(
            !sql_scaffold.modules.is_empty(),
            "the sql scaffolding record carries modules: {sql_scaffold:?}"
        );

        // ---- (1) A plain changed path: only its language spawns ------------
        repo.write(
            "README.md",
            "# scratch\n\nspawn selection fixture — edited\n",
        );
        repo.commit_all("edit README.md");
        let log = scan(&["scan", "."]);
        assert!(
            log.contains("[scan] incremental:"),
            "the README edit must take the delta path: {log}"
        );
        assert_eq!(
            spawns(&log),
            vec!["md".to_string()],
            "a README.md edit must spawn only the md frontend; go, sql and misc are skipped: {log}"
        );
        let languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        for lang in ["go", "sql", "md", "misc"] {
            assert!(
                languages.contains(lang),
                "the skipped {lang} Language must survive from the fact store: {languages:?}"
            );
        }
        assert_eq!(
            db_fqns("MATCH (m:Module) WHERE m.fqn STARTS WITH 'go.' RETURN m.fqn"),
            cold_go_modules,
            "the skipped go module scaffolding must survive from the fact store: {log}"
        );
        assert_eq!(
            db_fqns("MATCH (m:Module) WHERE m.fqn STARTS WITH 'sql.' RETURN m.fqn"),
            cold_sql_modules,
            "the skipped sql module scaffolding must survive from the fact store: {log}"
        );
        assert_eq!(
            db_fqns("MATCH (f:Function) WHERE f.fqn STARTS WITH 'go.' RETURN f.fqn"),
            cold_go_functions,
            "the skipped go facts must survive from the fact store: {log}"
        );
        assert_eq!(
            scaffolding_of("go").as_ref(),
            Some(&go_scaffold),
            "the skipped go scaffolding record must survive in the store"
        );
        assert_eq!(
            scaffolding_of("sql").as_ref(),
            Some(&sql_scaffold),
            "the skipped sql scaffolding record must survive in the store"
        );
        assert!(
            fact_unit_present("go", "a/a.go") && fact_unit_present("sql", "Db/Orders.sql"),
            "the skipped languages' fact units must survive in the store"
        );
        let md_scaffold = scaffolding_of("md").expect("the md spawn records the md scaffolding");
        assert_force_equal("README.md edit");

        // ---- (2) The manifest claim selector: go.mod -> misc + go ----------
        repo.write(
            "go.mod",
            "module scratch\n\ngo 1.21\n\n// edited manifest\n",
        );
        repo.commit_all("edit go.mod");
        let log = scan(&["scan", "."]);
        assert!(
            log.contains("[scan] incremental:"),
            "the go.mod edit must take the delta path: {log}"
        );
        assert_eq!(
            spawns(&log),
            vec!["go".to_string(), "misc".to_string()],
            "a go.mod edit must spawn go (through the manifest claim selector) and misc (its \
             own language_of stream): {log}"
        );
        let languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        assert!(
            languages.contains("sql") && languages.contains("md"),
            "the skipped sql/md Languages must survive: {languages:?}"
        );
        assert_eq!(
            db_fqns("MATCH (m:Module) WHERE m.fqn STARTS WITH 'sql.' RETURN m.fqn"),
            cold_sql_modules,
            "the skipped sql module scaffolding must survive from the fact store: {log}"
        );
        assert_eq!(
            scaffolding_of("sql").as_ref(),
            Some(&sql_scaffold),
            "the skipped sql scaffolding record must survive in the store"
        );
        assert_eq!(
            scaffolding_of("md").as_ref(),
            Some(&md_scaffold),
            "the skipped md scaffolding record must survive in the store"
        );
        assert!(
            fact_unit_present("sql", "Db/Orders.sql"),
            "the skipped sql fact unit must survive in the store"
        );
        assert_force_equal("go.mod edit");

        // ---- (3) A signature change: one go spawn, no cascade round --------
        repo.write(
            "a/a.go",
            "package a\n\nfunc Leaf(x, y int) int { return x + y }\n\nfunc Keep() int { return 42 }\n",
        );
        repo.commit_all("change the Leaf signature");
        let log = scan(&["scan", "."]);
        assert!(
            log.contains("[scan] incremental:"),
            "the Leaf signature edit must take the delta path: {log}"
        );
        assert_eq!(
            spawns(&log),
            vec!["go".to_string()],
            "a Go signature edit must spawn only the changed language go, in one round (no \
             cascade re-spawn): {log}"
        );
        let languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        assert!(
            languages.contains("sql") && languages.contains("md") && languages.contains("misc"),
            "the skipped sql/md/misc Languages must survive: {languages:?}"
        );
        assert_eq!(
            db_fqns("MATCH (m:Module) WHERE m.fqn STARTS WITH 'sql.' RETURN m.fqn"),
            cold_sql_modules,
            "the skipped sql module scaffolding must survive from the fact store: {log}"
        );
        assert_eq!(
            scaffolding_of("sql").as_ref(),
            Some(&sql_scaffold),
            "the skipped sql scaffolding record must survive in the store"
        );
        assert!(
            fact_unit_present("sql", "Db/Orders.sql"),
            "the skipped sql fact unit must survive in the store"
        );
        assert_force_equal("signature change");

        // ---- (4) Changed language + removed file: one go+sql round ----------
        repo.write(
            "a/a.go",
            "package a\n\nfunc Leaf(x, y, z int) int { return x + y + z }\n\nfunc Keep() int { return 42 }\n",
        );
        std::fs::remove_file(repo.root.join("Db/Other.sql")).expect("delete Db/Other.sql");
        {
            let git = git2::Repository::open(&repo.root).unwrap();
            let mut index = git.index().unwrap();
            index.update_all(["*"], None).unwrap();
            index.write().unwrap();
        }
        repo.commit_all("change the Leaf signature and delete Other.sql");
        let log = scan(&["scan", "."]);
        assert!(
            log.contains("[scan] incremental:"),
            "the signature+delete edit must take the delta path: {log}"
        );
        assert_eq!(
            spawns(&log),
            vec!["go".to_string(), "sql".to_string()],
            "go (the changed language) and sql (the removed file's language) must spawn once \
             each in a single round, never md/misc: {log}"
        );
        assert!(
            db_fqns("MATCH (f:File {fqn: 'Db/Other.sql'}) RETURN f.fqn").is_empty(),
            "the deleted Db/Other.sql rows must be gone from the database"
        );
        assert!(
            db_fqns("MATCH (f:File {fqn: 'Db/Orders.sql'}) RETURN f.fqn").contains("Db/Orders.sql"),
            "the surviving Db/Orders.sql must remain in the database"
        );
        let languages = db_fqns("MATCH (n:Language) RETURN n.fqn");
        assert!(
            languages.contains("md") && languages.contains("misc"),
            "the skipped md/misc Languages must survive: {languages:?}"
        );
        assert_eq!(
            scaffolding_of("md").as_ref(),
            Some(&md_scaffold),
            "the skipped md scaffolding record must survive in the store"
        );
        assert!(
            fact_unit_present("md", "README.md"),
            "the skipped md fact unit must survive in the store"
        );
        assert_force_equal("signature change + removed file");

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A changed-tree scanner run replaces one language's stored fact set
    /// wholesale: after editing a Go file, deleting another and adding a third,
    /// the Go fact set in the shared store — its file units, language refs and
    /// module scaffolding — equals what a fresh full (`--force`) scan of the
    /// same tree produces, every superseded entry is dropped, and the unchanged
    /// Go file stays in the set. Real scratch `/tmp` repo + candidate binary +
    /// spawned Go frontend + fact store: e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/spawned apg/go frontend/fact store/git); run via cargo test-e2e"]
    fn scanner_run_language_fact_set_equals_a_full_scan_and_drops_superseded_entries() {
        use apg::cache::{FACTS_DB, LanguageFactSet, LanguageRefKey, Manifest, Store};
        use apg::testutil::{ApgCommand, Repo};

        let repo = Repo::new("factset-scan-equals-force");
        let home = std::env::temp_dir().join(format!(
            "apg-factset-scan-equals-force-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let scan = |args: &[&str]| -> String {
            let out = ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let cache_key = || -> apg::cache::CacheKey {
            let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared store");
            let bytes = store
                .scan(worktree_id(&repo.root))
                .expect("the scan records a scan row");
            postcard::from_bytes::<ScanRecord>(&bytes)
                .expect("decode the scan row")
                .cache_key
        };
        let fact_set_of = |lang: &str| -> LanguageFactSet {
            let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared store");
            let bytes = store
                .scan(worktree_id(&repo.root))
                .expect("the scan records a scan row");
            let key = postcard::from_bytes::<ScanRecord>(&bytes)
                .expect("decode the scan row")
                .cache_key;
            store
                .language_fact_set(lang, &key)
                .unwrap_or_else(|| panic!("the store holds a {lang} fact set"))
        };

        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("a/a.go", "package a\n\nfunc Leaf() int { return 1 }\n");
        repo.write(
            "b/b.go",
            "package b\n\nimport \"scratch/a\"\n\nfunc Use() int { return a.Leaf() }\n",
        );
        repo.write("c/keep.go", "package c\n\nfunc Keep() int { return 7 }\n");
        repo.commit_all("fixture: three Go packages");
        assert!(repo.is_clean(), "the fixture tree must be clean");

        // The cold scan records the baseline Go fact set.
        let cold_log = scan(&["scan", "."]);
        assert!(
            cold_log.contains("[scan] running go frontend..."),
            "the cold scan must spawn the Go frontend: {cold_log}"
        );
        let initial = fact_set_of("go");
        let old_a_oid = initial.refs["a/a.go"].clone();
        let old_b_oid = initial.refs["b/b.go"].clone();
        assert_eq!(
            initial.units, initial.refs,
            "a baseline fact set has units equal to its refs"
        );
        assert!(
            initial.units.contains_key("c/keep.go"),
            "the baseline Go fact set carries the unchanged file: {:?}",
            initial.units
        );
        let old_scaffold = initial
            .scaffolding
            .as_ref()
            .expect("the cold scan records Go module scaffolding");
        assert!(
            old_scaffold.modules.iter().any(|m| m == "go.scratch/b"),
            "the baseline Go scaffolding carries package b: {:?}",
            old_scaffold.modules
        );

        // Edit a/a.go (new blob OID), delete b/b.go and add d/d.go; c/keep.go
        // stays untouched.
        repo.write("a/a.go", "package a\n\nfunc Leaf() int { return 2 }\n");
        std::fs::remove_file(repo.root.join("b/b.go")).expect("delete b/b.go");
        {
            let git = git2::Repository::open(&repo.root).unwrap();
            let mut index = git.index().unwrap();
            index.update_all(["*"], None).unwrap();
            index.write().unwrap();
        }
        repo.write("d/d.go", "package d\n\nfunc New() int { return 9 }\n");
        repo.commit_all("change a/a.go, delete b/b.go, add d/d.go");

        // A changed-tree scanner run (not --force) replaces the Go fact set.
        let log = scan(&["scan", "."]);
        assert!(
            log.contains("[scan] incremental:"),
            "the changed tree must take the scanner-run path: {log}"
        );
        let key = cache_key();
        let after = fact_set_of("go");
        let manifest = Manifest::build(&repo.root);
        let new_a_oid = manifest
            .oid("a/a.go")
            .expect("a/a.go manifest oid")
            .to_string();
        let keep_oid = manifest
            .oid("c/keep.go")
            .expect("c/keep.go manifest oid")
            .to_string();
        let new_d_oid = manifest
            .oid("d/d.go")
            .expect("d/d.go manifest oid")
            .to_string();
        assert_ne!(old_a_oid, new_a_oid, "the edit changes a/a.go's blob OID");

        let expected_refs: std::collections::BTreeMap<String, String> = [
            ("a/a.go".to_string(), new_a_oid),
            ("c/keep.go".to_string(), keep_oid),
            ("d/d.go".to_string(), new_d_oid),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            after.refs, expected_refs,
            "the scanner run's Go refs are exactly the current Go files"
        );
        assert_eq!(
            after.units, expected_refs,
            "the scanner run's Go units are exactly the current Go files"
        );
        assert!(
            !after.refs.contains_key("b/b.go") && !after.units.contains_key("b/b.go"),
            "the deleted file's superseded ref/unit must be dropped"
        );
        let after_scaffold = after
            .scaffolding
            .as_ref()
            .expect("the scanner run records Go module scaffolding");
        assert!(
            after_scaffold.modules.iter().any(|m| m == "go.scratch/a")
                && after_scaffold.modules.iter().any(|m| m == "go.scratch/c")
                && after_scaffold.modules.iter().any(|m| m == "go.scratch/d"),
            "the scaffolding carries the current Go packages: {:?}",
            after_scaffold.modules
        );
        assert!(
            !after_scaffold.modules.iter().any(|m| m == "go.scratch/b"),
            "the deleted package's superseded scaffolding must be dropped: {:?}",
            after_scaffold.modules
        );

        // The store itself holds no superseded unit rows behind the fact set:
        // not the changed file's old blob, not the deleted file's.
        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared store");
        assert!(
            !store.has_unit("go", "a/a.go", &old_a_oid, &key),
            "the changed a/a.go's superseded unit row (old blob {old_a_oid}) must be dropped"
        );
        assert!(
            !store.has_unit("go", "b/b.go", &old_b_oid, &key),
            "the deleted b/b.go's superseded unit row (blob {old_b_oid}) must be dropped"
        );
        let probe = store.probe_batch();
        assert_eq!(
            probe.language_fact_set("go", &key),
            Some(after.clone()),
            "the batched probe's language fact set equals the facade's"
        );
        let expected_rows: Vec<(String, String)> = expected_refs
            .iter()
            .map(|(rel, oid)| (rel.clone(), oid.clone()))
            .collect();
        let mut fragments: Vec<(String, String)> = probe
            .language_unit_fragments("go", &key)
            .into_iter()
            .map(|(frag, _)| (frag.rel_path, frag.blob_oid))
            .collect();
        fragments.sort();
        assert_eq!(
            fragments, expected_rows,
            "every stored Go unit row is a current file (no superseded old-blob or deleted row)"
        );
        assert_eq!(
            store.language_refs("go", &key),
            expected_refs,
            "FactStore::language_refs matches the replaced set"
        );
        let store_root = store.root.clone();
        drop(probe);
        drop(store);
        // The ReadTxn language-refs iteration sees the same current rows.
        let db = Store::open(&store_root.join(FACTS_DB)).expect("open the fact store database");
        let read = db.read().expect("read the fact store");
        let ref_key = LanguageRefKey {
            format: key.format,
            jsonl_schema: key.jsonl_schema.clone(),
            projection: key.projection.clone(),
            config_digest: key.config.clone(),
            lang: "go".to_string(),
        };
        assert_eq!(
            read.iter_language_refs(&ref_key)
                .expect("iterate go language refs"),
            expected_rows,
            "ReadTxn::iter_language_refs sees exactly the current Go refs"
        );
        drop(read);
        drop(db);

        // Oracle: a full `--force` scan of the same tree against a fresh fact
        // store produces the same Go fact set — units, refs and scaffolding.
        let facts_db = store_root.join(FACTS_DB);
        let _ = std::fs::remove_file(&facts_db);
        let _ = std::fs::remove_file(store_root.join("facts.db-wal"));
        let _ = std::fs::remove_file(store_root.join("facts.db-shm"));
        let force_log = scan(&["scan", ".", "--force"]);
        assert!(
            force_log.contains("forced rebuild"),
            "the oracle scan must be a forced full scan: {force_log}"
        );
        let forced = fact_set_of("go");
        assert_eq!(
            after, forced,
            "the scanner run's Go fact set must equal a full --force scan's (units, refs, scaffolding)"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A changed-tree scanner run replaces only the changed language's stored
    /// fact set and spares every other language's: after editing one Go file,
    /// deleting another and adding a third, the scan spawns only the Go
    /// frontend, the unchanged Markdown and misc fact sets in the shared store —
    /// units, refs and module scaffolding — are identical before and after,
    /// while the Go set reflects the change. A replacement that clobbers
    /// another language's stored rows, refs or scaffolding fails here.
    /// Real scratch `/tmp` repo + candidate binary + spawned Go frontend + fact
    /// store + git: e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/spawned apg/go frontend/fact store/git); run via cargo test-e2e"]
    fn scanner_run_language_fact_set_replacement_spares_other_languages() {
        use apg::cache::{LanguageFactSet, Manifest};
        use apg::testutil::{ApgCommand, Repo};
        use std::collections::BTreeMap;

        let repo = Repo::new("factset-spares-other-languages");
        let home = std::env::temp_dir().join(format!(
            "apg-factset-spares-other-languages-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let scan = |args: &[&str]| -> String {
            let out = ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let spawns = |log: &str| -> Vec<String> {
            log.lines()
                .filter_map(|line| {
                    line.strip_prefix("[scan] running ")
                        .and_then(|rest| rest.strip_suffix(" frontend..."))
                        .map(str::to_string)
                })
                .collect()
        };
        let cache_key = || -> apg::cache::CacheKey {
            let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared store");
            let bytes = store
                .scan(worktree_id(&repo.root))
                .expect("the scan records a scan row");
            postcard::from_bytes::<ScanRecord>(&bytes)
                .expect("decode the scan row")
                .cache_key
        };
        let fact_set_of = |lang: &str| -> Option<LanguageFactSet> {
            let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared store");
            let bytes = store
                .scan(worktree_id(&repo.root))
                .expect("the scan records a scan row");
            let key = postcard::from_bytes::<ScanRecord>(&bytes)
                .expect("decode the scan row")
                .cache_key;
            store.language_fact_set(lang, &key)
        };
        let refs_of = |lang: &str| -> BTreeMap<String, String> {
            let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared store");
            store.language_refs(lang, &cache_key())
        };
        let unit_rows = |lang: &str| -> Vec<(String, String)> {
            let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared store");
            let probe = store.probe_batch();
            let mut rows: Vec<(String, String)> = probe
                .language_unit_fragments(lang, &cache_key())
                .into_iter()
                .map(|(frag, _)| (frag.rel_path, frag.blob_oid))
                .collect();
            rows.sort();
            rows
        };

        // Fixture: Go (the changed language) beside Markdown and misc (the
        // languages the replacement must spare).
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("a/a.go", "package a\n\nfunc Leaf() int { return 1 }\n");
        repo.write(
            "b/b.go",
            "package b\n\nimport \"scratch/a\"\n\nfunc Use() int { return a.Leaf() }\n",
        );
        repo.write("c/keep.go", "package c\n\nfunc Keep() int { return 7 }\n");
        repo.write("README.md", "# scratch\n\nspare other languages fixture\n");
        repo.commit_all("fixture: Go + Markdown tree");
        assert!(repo.is_clean(), "the fixture tree must be clean");

        // Cold scan establishes the baseline fact set for every present language.
        let cold_log = scan(&["scan", "."]);
        for lang in ["go", "md", "misc"] {
            assert!(
                spawns(&cold_log).iter().any(|l| l == lang),
                "the cold scan must spawn the present-file language {lang}: {cold_log}"
            );
        }
        let old_key = cache_key();
        let spared = ["md", "misc"];
        let before: BTreeMap<&str, LanguageFactSet> = spared
            .iter()
            .map(|lang| {
                (
                    *lang,
                    fact_set_of(lang)
                        .unwrap_or_else(|| panic!("the cold scan records the {lang} fact set")),
                )
            })
            .collect();
        let before_refs: BTreeMap<&str, BTreeMap<String, String>> =
            spared.iter().map(|lang| (*lang, refs_of(lang))).collect();
        let before_rows: BTreeMap<&str, Vec<(String, String)>> =
            spared.iter().map(|lang| (*lang, unit_rows(lang))).collect();
        for lang in spared {
            assert!(
                !before[lang].refs.is_empty() && !before_rows[lang].is_empty(),
                "the {lang} baseline fact set must hold its rows: {:?}",
                before[lang]
            );
            assert!(
                before[lang].scaffolding.is_some(),
                "the {lang} baseline fact set must hold its module scaffolding: {:?}",
                before[lang]
            );
        }
        let before_go = fact_set_of("go").expect("the cold scan records the go fact set");
        let old_a_oid = before_go.refs["a/a.go"].clone();

        // Change only Go files: edit a/a.go, delete b/b.go, add d/d.go; every
        // other language's files stay untouched.
        repo.write("a/a.go", "package a\n\nfunc Leaf() int { return 2 }\n");
        std::fs::remove_file(repo.root.join("b/b.go")).expect("delete b/b.go");
        {
            let git = git2::Repository::open(&repo.root).unwrap();
            let mut index = git.index().unwrap();
            index.update_all(["*"], None).unwrap();
            index.write().unwrap();
        }
        repo.write("d/d.go", "package d\n\nfunc New() int { return 9 }\n");
        repo.commit_all("change a/a.go, delete b/b.go, add d/d.go");

        // The changed-tree scanner run spawns only Go — every spared language's
        // frontend is skipped, never re-emitted.
        let log = scan(&["scan", "."]);
        assert!(
            log.contains("[scan] incremental:"),
            "the changed tree must take the scanner-run path: {log}"
        );
        assert_eq!(
            spawns(&log),
            vec!["go".to_string()],
            "a Go-only change must spawn only the Go frontend, sparing md/misc: {log}"
        );
        let key = cache_key();
        assert_eq!(key, old_key, "the cache key is stable across the Go change");

        // Every spared language's stored fact set is untouched: its units, refs
        // and module scaffolding, its refs row and its stored unit rows still
        // read the same before and after Go's replacement.
        for lang in spared {
            let after = fact_set_of(lang)
                .unwrap_or_else(|| panic!("the {lang} fact set survives the Go replacement"));
            assert_eq!(
                after, before[lang],
                "the spared {lang} fact set (units, refs, scaffolding) must be untouched by the Go replacement"
            );
            assert_eq!(
                refs_of(lang),
                before_refs[lang],
                "FactStore::language_refs({lang}) must be untouched by the Go replacement"
            );
            assert_eq!(
                unit_rows(lang),
                before_rows[lang],
                "the stored {lang} unit rows must be untouched by the Go replacement"
            );
            let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared store");
            let probe = store.probe_batch();
            assert_eq!(
                probe.language_fact_set(lang, &key),
                Some(before[lang].clone()),
                "FactProbe::language_fact_set({lang}) must be untouched by the Go replacement"
            );
            assert!(
                !after
                    .units
                    .keys()
                    .any(|rel| rel.ends_with(".go") || rel == "d/d.go"),
                "no Go unit may leak into the spared {lang} fact set: {:?}",
                after.units
            );
        }

        // The changed language's set reflects the change: current Go refs and
        // units replace the superseded ones.
        let after_go = fact_set_of("go").expect("the Go fact set survives its replacement");
        let manifest = Manifest::build(&repo.root);
        let expected_go: BTreeMap<String, String> = ["a/a.go", "c/keep.go", "d/d.go"]
            .into_iter()
            .map(|rel| {
                (
                    rel.to_string(),
                    manifest.oid(rel).expect("manifest oid").to_string(),
                )
            })
            .collect();
        assert_ne!(
            old_a_oid, expected_go["a/a.go"],
            "the edit changes a/a.go's blob OID"
        );
        assert_eq!(
            after_go.refs, expected_go,
            "the Go refs are exactly the current Go files"
        );
        assert_eq!(
            after_go.units, expected_go,
            "the Go units are exactly the current Go files"
        );
        assert!(
            !after_go.refs.contains_key("b/b.go") && !after_go.units.contains_key("b/b.go"),
            "the deleted b/b.go's superseded Go rows must be dropped"
        );
        assert_ne!(
            after_go, before_go,
            "the changed Go fact set must differ from its baseline"
        );
        assert_eq!(
            FactStore::resolve(&repo.apg_root())
                .expect("resolve the shared store")
                .language_refs("go", &key),
            expected_go,
            "FactStore::language_refs(go) matches the replaced set"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A changed-language incremental scan publishes the same database a
    /// `--force` full scan of the same tree publishes, row for row on every
    /// table `show_tables()` reports (NODE and REL alike) — including the
    /// skipped languages' reused facts and module scaffolding.
    ///
    /// A scratch `/tmp` Go + Markdown tree (plus the fixture's `.gitignore`
    /// misc stream) is cold-scanned, then a Go function's signature is changed
    /// (a new parameter on `Leaf`, with its caller in `b/b.go` updated), one Go
    /// file removed and one Go file added. The non-force changed-tree scan must
    /// take the incremental path and spawn only the Go frontend in one spawn
    /// round (no signature-cascade round and no second-language re-spawn); its
    /// published `db.lbug` is copied aside, then a `--force` scan of the same
    /// tree into the repo's own `db.lbug` is compared against it. The oracle
    /// serialises every row of every table with its multiplicity (the wall-clock
    /// `Scan` `scanned_at` and the rel properties encoding normalised), and a
    /// non-vacuity check requires the oracle to see populated tables and actual
    /// rows rather than an empty-table equality.
    /// Scratch `/tmp` repo + candidate binary + spawned Go frontend: e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/spawned apg/go frontend/fact store/db.lbug/git); run via cargo test-e2e"]
    fn incremental_scan_equals_force_scan_on_every_table() {
        use apg::testutil::{ApgCommand, Repo};
        use std::collections::BTreeMap;

        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost or
        /// duplicated row fails. The `Scan` row's wall-clock `scanned_at` and
        /// the rel properties encoding are normalised so the two arms compare
        /// semantics rather than storage detail.
        fn every_table_snapshot(path: &std::path::Path) -> BTreeMap<String, usize> {
            let db = lbug::Database::new(path, apg::testutil::fixture_db_config().read_only(true))
                .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
            let conn = lbug::Connection::new(&db).unwrap();
            let (names, tables) =
                apg::artifacts::probe::query_rows(&conn, "CALL show_tables() RETURN name, type")
                    .unwrap();
            let name_i = apg::artifacts::probe::column_index(&names, "name").unwrap();
            let type_i = apg::artifacts::probe::column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = apg::artifacts::probe::cell(&table_row, name_i);
                let kind = apg::artifacts::probe::cell(&table_row, type_i);
                let (tnames, trows) = apg::artifacts::probe::query_rows(
                    &conn,
                    &format!("CALL table_info('{table}') RETURN *"),
                )
                .unwrap();
                let prop_i = apg::artifacts::probe::column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows
                    .iter()
                    .map(|r| apg::artifacts::probe::cell(r, prop_i))
                    .collect();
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
            drop(conn);
            drop(db);
            out
        }

        let repo = Repo::new("incremental-equals-force-every-table");
        let home = std::env::temp_dir().join(format!(
            "apg-incremental-equals-force-every-table-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let db_path = repo.root.join("apg/.trans/db.lbug");
        let scan = |args: &[&str]| -> String {
            let out = ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let spawns = |log: &str| -> Vec<String> {
            log.lines()
                .filter_map(|line| {
                    line.strip_prefix("[scan] running ")
                        .and_then(|rest| rest.strip_suffix(" frontend..."))
                        .map(str::to_string)
                })
                .collect()
        };

        // Fixture: Go (the changed language) beside Markdown and misc (the
        // skipped languages whose facts must survive and land identically).
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write(
            "a/a.go",
            "package a\n\n// Item is the struct the changed package exports.\n\
             type Item struct{ N int }\n\nfunc Leaf() int { return 1 }\n",
        );
        repo.write(
            "b/b.go",
            "package b\n\nimport (\n\t\"fmt\"\n\n\t\"scratch/a\"\n)\n\n\
             func Use() a.Item {\n\tvar it a.Item\n\tit.N = a.Leaf()\n\t\
             fmt.Sprint(it)\n\treturn it\n}\n",
        );
        repo.write("c/keep.go", "package c\n\nfunc Keep() int { return 7 }\n");
        repo.write("d/old.go", "package d\n\nfunc Old() int { return 3 }\n");
        repo.write("README.md", "# scratch\n\nincremental parity fixture\n");
        repo.commit_all("fixture: Go + Markdown tree");
        assert!(repo.is_clean(), "the fixture tree must be clean");

        // The cold scan establishes the baseline and full-loads.
        let cold_log = scan(&["scan", "."]);
        for lang in ["go", "md", "misc"] {
            assert!(
                spawns(&cold_log).iter().any(|l| l == lang),
                "the cold scan must spawn the present-file language {lang}: {cold_log}"
            );
        }
        assert!(
            cold_log.contains("[load] writing parquet load files"),
            "the cold scan must full-load: {cold_log}"
        );

        // Change one language's files: change Leaf's signature in a/a.go (with
        // its caller in b/b.go updated), delete d/old.go, add d/new.go;
        // Markdown and misc files stay untouched.
        repo.write(
            "a/a.go",
            "package a\n\n// Item is the struct the changed package exports.\n\
             type Item struct{ N int }\n\nfunc Leaf(n int) int { return n + 1 }\n",
        );
        repo.write(
            "b/b.go",
            "package b\n\nimport (\n\t\"fmt\"\n\n\t\"scratch/a\"\n)\n\n\
             func Use() a.Item {\n\tvar it a.Item\n\tit.N = a.Leaf(1)\n\t\
             fmt.Sprint(it)\n\treturn it\n}\n",
        );
        std::fs::remove_file(repo.root.join("d/old.go")).expect("delete d/old.go");
        {
            let git = git2::Repository::open(&repo.root).unwrap();
            let mut index = git.index().unwrap();
            index.update_all(["*"], None).unwrap();
            index.write().unwrap();
        }
        repo.write("d/new.go", "package d\n\nfunc New() int { return 9 }\n");
        repo.commit_all("change a/a.go, delete d/old.go, add d/new.go");
        assert!(repo.is_clean(), "the changed tree must be clean");

        // A non-force changed-tree scan takes the incremental path and spawns
        // only the changed language's frontend, in one round.
        let log = scan(&["scan", "."]);
        assert!(
            log.contains("[scan] incremental:"),
            "the changed tree must take the incremental path: {log}"
        );
        assert!(
            !log.contains("forced rebuild"),
            "the changed-tree scan must not be a forced rebuild: {log}"
        );
        assert_eq!(
            spawns(&log),
            vec!["go".to_string()],
            "the signature-change edit must spawn only the changed language go, once in one \
             round (no cascade re-spawn), sparing md/misc: {log}"
        );

        // Copy the incremental scan's published database aside so the --force
        // oracle lands in its own db.lbug file.
        let snapshot_dir = std::env::temp_dir().join(format!(
            "apg-incremental-equals-force-every-table-snapshot-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&snapshot_dir);
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        let incremental_db = snapshot_dir.join("incremental.lbug");
        std::fs::copy(&db_path, &incremental_db).unwrap_or_else(|e| {
            panic!(
                "copy {} to {}: {e}",
                db_path.display(),
                incremental_db.display()
            )
        });
        let incremental = every_table_snapshot(&incremental_db);

        // The oracle: a --force scan of the same tree into the repo's db.lbug.
        let force_log = scan(&["scan", ".", "--force"]);
        assert!(
            force_log.contains("forced rebuild"),
            "the oracle scan must be a forced full scan: {force_log}"
        );
        let forced = every_table_snapshot(&db_path);

        // Non-vacuity: both sides must populate every interesting table and
        // carry the changed-language rows, so an empty equality cannot pass.
        for (arm, snap) in [("incremental", &incremental), ("--force", &forced)] {
            assert!(
                !snap.is_empty(),
                "the {arm} every-table oracle must enumerate rows: {snap:?}"
            );
            for prefix in [
                "NODE:Language:",
                "NODE:Module:",
                "NODE:File:",
                "NODE:Struct:",
                "NODE:Function:",
                "NODE:UnresolvedTarget:",
                "NODE:Scan:",
                "REL:Contains:",
                "REL:Calls:",
                "REL:Uses:",
                "REL:UnresolvedCall:",
            ] {
                assert!(
                    snap.keys().any(|k| k.starts_with(prefix)),
                    "the {arm} every-table oracle must enumerate a populated {prefix} table: {snap:?}"
                );
            }
            for needle in [
                "go.scratch/a.Leaf",
                "go.scratch/a.Item",
                "go.scratch/b.Use",
                "go.scratch/c.Keep",
                "go.scratch/d.New",
                "README.md",
            ] {
                assert!(
                    snap.keys().any(|k| k.contains(needle)),
                    "the {arm} every-table oracle must carry `{needle}`: {snap:?}"
                );
            }
            assert!(
                !snap.keys().any(|k| k.contains("go.scratch/d.Old")),
                "the {arm} every-table oracle must not carry the deleted d/old.go symbol: {snap:?}"
            );
        }

        // Every table, every row, with multiplicity: the changed-language
        // incremental scan's database must equal the --force scan's.
        let mut discrepancies: Vec<String> = Vec::new();
        for (row, count) in &incremental {
            match forced.get(row) {
                Some(other) if other == count => {}
                Some(other) => {
                    discrepancies.push(format!("count {row}: incremental {count}, --force {other}"))
                }
                None => discrepancies.push(format!("only incremental: {row} x{count}")),
            }
        }
        for (row, count) in &forced {
            if !incremental.contains_key(row) {
                discrepancies.push(format!("only --force: {row} x{count}"));
            }
        }
        assert!(
            discrepancies.is_empty(),
            "the changed-language incremental scan's database must equal a --force scan on every \
             table; {} discrepanc(ies):\n{}",
            discrepancies.len(),
            discrepancies.join("\n")
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&snapshot_dir);
    }

    /// requirements.requirement.prepare-targets-a-language-without-a-complete-fact-set:
    /// the prepare path decides reuse from each language's stored fact set — a
    /// language whose stored set is absent or incomplete is a scan target, while
    /// a language with a complete set is reused.
    ///
    /// A scratch `/tmp` Go + Markdown tree cold-scans and records a complete fact
    /// set for every present language. The test then empties the Go
    /// language-refs row while leaving every Go unit row (and the whole Markdown
    /// fact set) in place, so the Go set is incomplete against its observed files
    /// yet a per-file `has_unit` reuse check would still trust every Go unit.
    /// `prepare` must promote every Go file into its target set and keep every
    /// Markdown file a reuse candidate — the per-language decision, never a
    /// per-file one.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/spawned apg/go frontend/fact store); run via cargo test-e2e"]
    fn prepare_targets_a_language_without_a_complete_fact_set() {
        use apg::cache::{CacheKey, ScanConfigKey, language_fact_set_complete};
        use apg::testutil::{ApgCommand, Repo};
        use std::collections::BTreeMap;

        let repo = Repo::new("prepare-targets-incomplete-fact-set");
        let home = std::env::temp_dir().join(format!(
            "apg-prepare-targets-incomplete-fact-set-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();

        // Fixture: Go (the language whose stored fact set is made incomplete)
        // beside Markdown (the language with a complete fact set to reuse).
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("a/a.go", "package a\n\nfunc A() int { return 1 }\n");
        repo.write("b/b.go", "package b\n\nfunc B() int { return 2 }\n");
        repo.write("README.md", "# scratch\n\nreuse the complete language\n");
        repo.commit_all("fixture: Go + Markdown tree");
        assert!(repo.is_clean(), "the fixture tree must be clean");

        // The cold full scan records every present language's complete fact set
        // and reports the language selection the prepare's cache key derives
        // from.
        let cold = ApgCommand::new(&["scan", "."])
            .cwd(&repo.root)
            .env("HOME", &home_s)
            .output();
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );
        let cold_err = String::from_utf8_lossy(&cold.stderr).into_owned();
        let languages: Vec<String> = cold_err
            .lines()
            .find_map(|line| line.strip_prefix("Languages: "))
            .expect("the scan reports its language selection")
            .split(", ")
            .map(str::to_string)
            .collect();

        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
        let record: ScanRecord = postcard::from_bytes(
            &store
                .scan(worktree_id(&repo.root))
                .expect("the cold scan records this worktree's scan row"),
        )
        .expect("decode the scan record");
        let config = ScanConfigKey {
            languages,
            classification: apg::cache::classification_digest(
                apg::classify::ApgConfig::load(&repo.root).as_ref(),
            ),
            ..Default::default()
        };
        assert_eq!(
            CacheKey::compute(&config),
            record.cache_key,
            "the fixture must rebuild the cold scan's cache key"
        );

        // Baseline: both languages carry a complete stored fact set.
        let go_before = store
            .language_fact_set("go", &record.cache_key)
            .expect("the cold scan records the go fact set");
        let md_before = store
            .language_fact_set("md", &record.cache_key)
            .expect("the cold scan records the md fact set");
        let go_observed: BTreeMap<String, String> = go_before.refs.clone();
        let md_observed: BTreeMap<String, String> = md_before.refs.clone();
        assert_eq!(
            go_before.units, go_observed,
            "a baseline fact set has units equal to its refs"
        );
        assert!(
            !go_observed.is_empty() && !md_observed.is_empty(),
            "both languages' baseline fact sets hold their observed files"
        );
        assert!(
            language_fact_set_complete("go", Some(&go_before), &go_observed),
            "the cold scan's go fact set must be complete"
        );
        assert!(
            language_fact_set_complete("md", Some(&md_before), &md_observed),
            "the cold scan's md fact set must be complete"
        );
        // Every Go unit row survives the corruption below: a per-file `has_unit`
        // reuse check would still trust all of them.
        for (rel, oid) in &go_observed {
            assert!(
                store.has_unit("go", rel, oid, &record.cache_key),
                "the baseline stores a go unit row for {rel}"
            );
        }

        // Corrupt ONE language's stored fact set: empty the go language-refs row
        // so the go set no longer matches its observed files, leaving its unit
        // rows and the md fact set untouched.
        store
            .put_language_refs("go", &record.cache_key, &BTreeMap::new())
            .unwrap();
        store.save_index().unwrap();
        let go_corrupted = store
            .language_fact_set("go", &record.cache_key)
            .expect("the incomplete go fact set is still a stored set");
        assert_eq!(
            go_corrupted.units, go_observed,
            "the corruption keeps every go unit row"
        );
        assert!(
            go_corrupted.refs.is_empty(),
            "the corruption empties the go language-refs row: {:?}",
            go_corrupted.refs
        );
        assert!(
            !language_fact_set_complete("go", Some(&go_corrupted), &go_observed),
            "the corrupted go fact set must be incomplete"
        );
        let md_after = store
            .language_fact_set("md", &record.cache_key)
            .expect("the md fact set survives the go corruption");
        assert_eq!(
            md_after, md_before,
            "the md fact set must stay complete and untouched"
        );
        assert!(
            language_fact_set_complete("md", Some(&md_after), &md_observed),
            "the md fact set must remain complete"
        );
        drop(store);

        // Prepare over the unchanged tree (db.lbug present, so no full-scan
        // fallback): the incomplete go set targets every Go file, the complete md
        // set stays reused.
        let prepared = apg::incremental::prepare(&repo.root, &repo.apg_root(), &config, false);
        assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
        let reused: BTreeSet<String> = prepared
            .reuse_candidates
            .iter()
            .map(|f| f.rel.clone())
            .collect();
        for file in go_observed.keys() {
            assert!(
                prepared.targets_rel.contains(file),
                "an incomplete fact set must target its language's observed file ({file}): {:?}",
                prepared.targets_rel
            );
            assert!(
                !reused.contains(file),
                "a targeted file is re-emitted, never spliced ({file}): {reused:?}"
            );
        }
        for file in md_observed.keys() {
            assert!(
                !prepared.targets_rel.contains(file),
                "a complete fact set must be reused, not targeted ({file}): {:?}",
                prepared.targets_rel
            );
            assert!(
                reused.contains(file),
                "a complete language's file stays a reuse candidate ({file}): {reused:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A SPEC-ONLY change — one durable node file added under `apg/layers/**`
    /// with no source-file change — still takes the non-force changed-tree scan
    /// through the one full-store assembly and publishes exactly what a
    /// `--force` rebuild publishes: the authored row lands in the assembled
    /// database and every table, every row, with multiplicity, matches the
    /// `--force` scan. The `Scan` row's wall-clock `scanned_at` and the rel
    /// properties encoding are normalised, as in the sibling oracle.
    /// Scratch `/tmp` repo + candidate binary + spawned Go frontend: e2e.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/spawned apg/go frontend/fact store/db.lbug/git); run via cargo test-e2e"]
    fn spec_only_change_assembles_like_a_full_rebuild() {
        use apg::testutil::{ApgCommand, Repo};
        use std::collections::BTreeMap;

        /// Every row of every table in a DB file, keyed by
        /// `"<NODE|REL>:<table>:<cells>"` with its multiplicity so a lost or
        /// duplicated row fails. The `Scan` row's wall-clock `scanned_at` and
        /// the rel properties encoding are normalised so the two arms compare
        /// semantics rather than storage detail.
        fn every_table_snapshot(path: &std::path::Path) -> BTreeMap<String, usize> {
            let db = lbug::Database::new(path, apg::testutil::fixture_db_config().read_only(true))
                .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
            let conn = lbug::Connection::new(&db).unwrap();
            let (names, tables) =
                apg::artifacts::probe::query_rows(&conn, "CALL show_tables() RETURN name, type")
                    .unwrap();
            let name_i = apg::artifacts::probe::column_index(&names, "name").unwrap();
            let type_i = apg::artifacts::probe::column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = apg::artifacts::probe::cell(&table_row, name_i);
                let kind = apg::artifacts::probe::cell(&table_row, type_i);
                let (tnames, trows) = apg::artifacts::probe::query_rows(
                    &conn,
                    &format!("CALL table_info('{table}') RETURN *"),
                )
                .unwrap();
                let prop_i = apg::artifacts::probe::column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> = trows
                    .iter()
                    .map(|r| apg::artifacts::probe::cell(r, prop_i))
                    .collect();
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
            drop(conn);
            drop(db);
            out
        }

        let repo = Repo::new("spec-only-change-full-rebuild");
        let home = std::env::temp_dir().join(format!(
            "apg-spec-only-change-full-rebuild-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let db_path = repo.root.join("apg/.trans/db.lbug");
        let scan = |args: &[&str]| -> String {
            let out = ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .output();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stderr).into_owned()
        };

        // Fixture: a Go source tree, no authored spec yet.
        repo.write("go.mod", "module scratch\n\ngo 1.21\n");
        repo.write("a/a.go", "package a\n\nfunc A() int { return 1 }\n");
        repo.commit_all("fixture: Go tree");
        assert!(repo.is_clean(), "the fixture tree must be clean");

        // The cold scan establishes the recorded scan row and full-loads.
        let cold_log = scan(&["scan", "."]);
        assert!(
            cold_log.contains("[load] writing parquet load files"),
            "the cold scan must full-load: {cold_log}"
        );
        assert!(
            !cold_log.contains("forced rebuild"),
            "the cold scan must not be a forced rebuild: {cold_log}"
        );

        // SPEC-ONLY change: add one durable node under `apg/layers/**` and
        // commit it; no source file changes.
        let authored_fqn = "global.constraint.spec-only-change";
        let mut node = apg::testutil::node("global", "constraint", "spec-only-change");
        node.body = "A spec-only change still assembles the full store.".to_string();
        apg::layers::write_node(&repo.apg_root(), &node).unwrap();
        repo.commit_all("spec-only: add a global constraint");
        assert!(repo.is_clean(), "the spec-only tree must be clean");

        // The non-force scan falls through the freshness fast path and runs the
        // one full-store assembly + full bulk load.
        let log = scan(&["scan", "."]);
        assert!(
            !log.contains("forced rebuild"),
            "the spec-only scan must not be a forced rebuild: {log}"
        );
        assert!(
            !log.contains("[scan] fast-path"),
            "a changed durable tree must not fast-path: {log}"
        );
        assert!(
            log.contains("graph (full load):") && log.contains("[load] writing parquet load files"),
            "the spec-only changed-tree scan must run the full-store assembly and bulk load: {log}"
        );

        // Copy the non-force scan's published database aside so the `--force`
        // oracle lands in its own db.lbug file.
        let snapshot_dir = std::env::temp_dir().join(format!(
            "apg-spec-only-change-full-rebuild-snapshot-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&snapshot_dir);
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        let nonforced_db = snapshot_dir.join("nonforced.lbug");
        std::fs::copy(&db_path, &nonforced_db).unwrap_or_else(|e| {
            panic!(
                "copy {} to {}: {e}",
                db_path.display(),
                nonforced_db.display()
            )
        });
        let nonforced = every_table_snapshot(&nonforced_db);

        // The oracle: a `--force` scan of the same tree into the repo's db.lbug.
        let force_log = scan(&["scan", ".", "--force"]);
        assert!(
            force_log.contains("forced rebuild"),
            "the oracle scan must be a forced full scan: {force_log}"
        );
        let forced = every_table_snapshot(&db_path);

        // Non-vacuity + authored-row presence: both arms must carry the
        // authored constraint and the scanned Go symbol, so an empty equality
        // cannot pass.
        for (arm, snap) in [("non-force", &nonforced), ("--force", &forced)] {
            assert!(
                !snap.is_empty(),
                "the {arm} every-table oracle must enumerate rows: {snap:?}"
            );
            assert!(
                snap.keys()
                    .any(|k| k.starts_with("NODE:Constraint:") && k.contains(authored_fqn)),
                "the {arm} database must carry the authored constraint {authored_fqn}: {snap:?}"
            );
            for needle in ["go.scratch/a.A", "a/a.go"] {
                assert!(
                    snap.keys().any(|k| k.contains(needle)),
                    "the {arm} every-table oracle must carry `{needle}`: {snap:?}"
                );
            }
        }

        // Every table, every row, with multiplicity: the spec-only changed-tree
        // scan's database must equal the `--force` rebuild's.
        let mut discrepancies: Vec<String> = Vec::new();
        for (row, count) in &nonforced {
            match forced.get(row) {
                Some(other) if other == count => {}
                Some(other) => {
                    discrepancies.push(format!("count {row}: non-force {count}, --force {other}"))
                }
                None => discrepancies.push(format!("only non-force: {row} x{count}")),
            }
        }
        for (row, count) in &forced {
            if !nonforced.contains_key(row) {
                discrepancies.push(format!("only --force: {row} x{count}"));
            }
        }
        assert!(
            discrepancies.is_empty(),
            "the spec-only changed-tree scan's database must equal a --force rebuild on every \
             table; {} discrepanc(ies):\n{}",
            discrepancies.len(),
            discrepancies.join("\n")
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&snapshot_dir);
    }
}
