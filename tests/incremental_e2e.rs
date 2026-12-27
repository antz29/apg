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
        let (_, rows) =
            apg::splice::query_rows(&conn, &format!("MATCH (n:{label}) RETURN n.{property}"))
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
    #[ignore = "e2e tier: real I/O (temp dir/state files/git); run via cargo test-e2e"]
    fn state_round_trips_and_is_checkout_relative() {
        let dir = std::env::temp_dir().join(format!("apg-inc-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("wt");
        std::fs::create_dir_all(root.join("src")).unwrap();

        let mut g = Graph::default();
        g.nodes.insert(
            "m.A".into(),
            located(NodeKind::Struct, &root.join("src/a.go").to_string_lossy()),
        );
        g.nodes.insert(
            "m.B".into(),
            located(NodeKind::Struct, &root.join("src/b.go").to_string_lossy()),
        );
        g.uses.insert(("m.B".into(), "m.A".into()));
        let state = State::from_graph(&g, &root);
        assert_eq!(
            state.dep_edges_rel,
            vec![("src/b.go".to_string(), "src/a.go".to_string())]
        );
        assert!(state.signatures.contains_key("src/a.go"));
        state.save(&dir, &root).unwrap();

        let loaded = State::load(&dir, &root);
        assert_eq!(loaded.dep_edges_rel, state.dep_edges_rel);
        assert_eq!(loaded.signatures, state.signatures);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/state files/git); run via cargo test-e2e"]
    fn cascade_targets_only_on_a_signature_change() {
        let dir = std::env::temp_dir().join(format!("apg-cascade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("wt");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::create_dir_all(root.join("c")).unwrap();
        let apath = root.join("a/a.go").to_string_lossy().into_owned();
        let bpath = root.join("b/b.go").to_string_lossy().into_owned();
        let cpath = root.join("c/c.go").to_string_lossy().into_owned();

        // The stored baseline: a.Leaf() — no params; b calls a; c calls b.
        let mut old = Graph::default();
        let mut fa = located(NodeKind::Function, &apath);
        fa.params = vec![];
        old.nodes.insert("scratch/a.Leaf".into(), fa);
        let mut fb = located(NodeKind::Function, &bpath);
        fb.params = vec![];
        old.nodes.insert("scratch/b.Foo".into(), fb);
        let mut fc = located(NodeKind::Function, &cpath);
        fc.params = vec![];
        old.nodes.insert("scratch/c.Bar".into(), fc);
        old.calls
            .insert(("scratch/b.Foo".into(), "scratch/a.Leaf".into()));
        old.calls
            .insert(("scratch/c.Bar".into(), "scratch/b.Foo".into()));
        State::from_graph(&old, &root).save(&dir, &root).unwrap();

        // Body-only: a.Leaf keeps its (empty) params ⇒ no cascade.
        let body = old.clone();
        let stage1 = BTreeSet::from(["a/a.go".to_string()]);
        assert!(
            extra_cascade_targets(&dir, &root, &body, &stage1).is_empty(),
            "a body-only change must not cascade"
        );

        // Signature change: a.Leaf gains a param ⇒ b and c cascade.
        let mut sig = old.clone();
        sig.nodes.get_mut("scratch/a.Leaf").unwrap().params = vec!["int".into()];
        let extra = extra_cascade_targets(&dir, &root, &sig, &stage1);
        assert!(extra.contains("b/b.go"), "{extra:?}");
        assert!(extra.contains("c/c.go"), "{extra:?}");
        assert!(!extra.contains("a/a.go"), "the seed is already stage-1");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/state files/git/database); run via cargo test-e2e"]
    fn no_previous_export_forces_full_scan_only_when_filtering() {
        // Eligibility is the previous DATABASE rule (feedback-92), asserted
        // where `prepare` decides it: with a non-empty target set an absent
        // `db.lbug`, an unreadable one, or one carrying pending state (a dirty
        // row or a pending-removal identity) forces the full scan — no
        // unusable previous database may seed the full-universe seam. Under the
        // per-language spawn rule an unchanged language is skipped, so its
        // scaffolding must replay from the store (the `record` helper writes a
        // complete `go` scaffolding record): a skipped language's files are not
        // promoted into the target set, so an EMPTY target set leaves the full
        // spool as the universe and reuse stays available; a clean database
        // keeps the ordinary delta.
        use apg::cache::{CacheKey, Manifest, ModuleScaffolding, ScanConfigKey};
        use apg::delta::{FullScanReason, ScanRecord};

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
            // Model a COMPLETE store: a fact unit per recorded manifest file,
            // so `prepare`'s per-file completeness promotion re-emits none of
            // them (the empty-manifest cases add no unit and are unaffected).
            let mut facts = FactStore::at(store.to_path_buf()).load();
            for (rel, oid) in &manifest.entries {
                let frag = FileFragment {
                    rel_path: rel.clone(),
                    blob_oid: oid.clone(),
                    lang: language_of(rel).to_string(),
                    ..Default::default()
                };
                facts.put(&frag, &manifest.root, &key).unwrap();
            }
            // A complete `go` language scaffolding record under the current
            // input digest, so the skipped-language replay check finds `go`
            // reproducible and promotes none of its files into the target set.
            facts
                .put_scaffolding(
                    "go",
                    &ModuleScaffolding {
                        modules: vec!["go.a".into()],
                        languages: vec!["go".into()],
                        language_edges: vec![("go".into(), "go.a".into())],
                        ..Default::default()
                    },
                    &key,
                    &ModuleScaffolding::inputs_digest("go", &manifest.entries),
                )
                .unwrap();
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
        // available despite the absent database.
        {
            let (dir, repo_dir, apg_root, store, sha) = fixture("no-targets");
            record(&store, &sha, Manifest::build(&repo_dir));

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

    /// An incremental scan records ONLY the target files'
    /// fact units, while a full-scan control records every located file's
    /// unit and the baseline writes (manifest / ScanRecord / portable
    /// index/state) still land. Real temp-dir FactStore — e2e by the
    /// boundaries law.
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

        // (a) incremental: a target set of K of the F located files (plus the
        // graph-absent one) writes exactly those K units, not all F.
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
        assert_eq!(a.len(), 2, "exactly the two graph-carried targets");
        for rel in ["src/a.go", "src/c.go"] {
            assert!(
                a.has(
                    "go",
                    rel,
                    manifest.oid(rel).unwrap(),
                    &digest_of(rel),
                    &cache_key
                ),
                "target {rel} must have a unit"
            );
        }
        for rel in ["src/b.go", "src/d.go", "src/e.go"] {
            assert!(
                !a.has(
                    "go",
                    rel,
                    manifest.oid(rel).unwrap(),
                    &digest_of(rel),
                    &cache_key
                ),
                "unchanged non-target {rel} must have NO unit"
            );
        }
        // (d) a target the assembled graph does not carry is skipped even with
        // a manifest OID: no stale unit is invented.
        assert!(
            a.candidate("go", "src/missing.go", "oid-missing", &cache_key)
                .is_none(),
            "no unit for a graph-absent target"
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

        // (c) the baseline rows still land after the runs, and re-running
        // with a target set leaves a reused unit's fragment/inputs digest
        // unchanged.
        let id = worktree_id(&scan_root);
        assert!(
            Manifest::load(&store_b, &scan_root).is_some(),
            "manifest row"
        );
        assert!(ScanRecord::load(&store_b, &scan_root).is_some(), "scan row");
        assert!(b.deps(id).is_some(), "deps row");
        assert!(b.signatures(id).is_some(), "signatures row");
        assert!(b.overloads(id).is_some(), "overloads row");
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

        // A one-target run against a FRESH store writes exactly one unit —
        // the scoping is not an artefact of units persisting from an earlier
        // full run.
        let store_c = dir.join("store-c");
        record(
            &store_c, &cache_key, &scan_root, &g, &manifest, "sha-d", &one, true,
        )
        .unwrap();
        let cc = FactStore::at(store_c.clone()).load();
        assert_eq!(cc.len(), 1, "a one-target run writes exactly one unit");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An incremental `record` merges the target-only delta
    /// graph into the full baseline's persisted index — the merged
    /// `deps.json`/`signatures.json`/`overloads.json` reproduce a full-graph
    /// `State::from_graph` rebuild — and merges each TOUCHED language's stored
    /// module scaffolding (retiring a module whose every file was a target and
    /// that the delta no longer carries) while a SKIPPED language's record stays
    /// byte-identical. A delta whose scaffolding extraction equals the stored
    /// record still re-keys that record under the moved input digest so a
    /// skipped-language prepare finds it instead of promoting every file. Real
    /// temp-dir FactStore — e2e by the boundaries law.
    #[test]
    #[ignore = "e2e tier: real I/O (temp-dir FactStore on disk); run via cargo test-e2e"]
    fn delta_record_merges_the_index_and_keeps_skipped_scaffolding() {
        use apg::cache::{CacheKey, Manifest, ModuleScaffolding, ScanConfigKey};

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

        // A skipped language's scaffolding is only ever written by a full scan;
        // capture it to prove the delta path never touches it. The record is
        // addressed by the digest of the file set the full scan observed.
        let digest = |lang: &str| ModuleScaffolding::inputs_digest(lang, &manifest.entries);
        let java_before = FactStore::at(store_root.clone())
            .load()
            .scaffolding("java", &cache_key, &digest("java"))
            .expect("the full scan wrote the skipped language");

        // The target-only delta graph: `src/a.go`/`src/c.go` re-emitted with a
        // changed signature and a cross-cut call into an unchanged file's
        // declaration; `src/old.go` was deleted, so the delta does not carry it.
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
        // file set is unchanged), so the delta record must re-address the
        // touched language's scaffolding under the POST-delta input digest
        // while reading the stored record under the pre-delta one. `java`'s
        // file set did not move, so its digest is unchanged.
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
            true,
        )
        .unwrap();

        let id = worktree_id(&scan_root);
        let persisted = FactStore::at(store_root.clone()).load();
        assert!(persisted.deps(id).is_some(), "deps row");
        assert!(persisted.signatures(id).is_some(), "signatures row");
        assert!(persisted.overloads(id).is_some(), "overloads row");

        // The full NEW graph the delta is a target-only slice of: the same tree
        // with `src/old.go` gone and the two targets re-declared.
        let mut full = Graph::default();
        let mut a = located(NodeKind::Function, &abs("src/a.go"));
        a.params = vec!["int".into()];
        full.nodes.insert("go.svc.A".into(), a);
        full.nodes.insert(
            "go.svc.B".into(),
            located(NodeKind::Function, &abs("src/b.go")),
        );
        let mut c = located(NodeKind::Function, &abs("src/c.go"));
        c.params = vec!["string".into()];
        full.nodes.insert("go.mixed.C".into(), c);
        full.nodes.insert(
            "go.mixed.D".into(),
            located(NodeKind::Function, &abs("src/d.go")),
        );
        full.nodes.insert(
            "java.core.J".into(),
            located(NodeKind::Function, &abs("src/J.java")),
        );
        full.calls.insert(("go.svc.A".into(), "go.svc.B".into()));
        full.calls.insert(("go.svc.B".into(), "go.svc.A".into()));
        full.calls
            .insert(("go.mixed.C".into(), "go.mixed.D".into()));
        full.calls
            .insert(("go.mixed.D".into(), "go.mixed.C".into()));
        let truth = State::from_graph(&full, &scan_root);

        // The merged index reproduces the full-graph rebuild. Dep edges and
        // signatures compare directly; overload scopes are sorted on the merge
        // path, so compare their members as SETS.
        let merged = State::load(&store_root, &scan_root);
        assert_eq!(merged.dep_edges_rel, truth.dep_edges_rel);
        assert_eq!(merged.signatures, truth.signatures);
        assert_eq!(merged.overloads.file_scopes, truth.overloads.file_scopes);
        let scopes_as_sets = |index: &apg::impact::OverloadIndex| {
            index
                .scopes
                .iter()
                .map(|(scope, members)| {
                    (
                        scope.clone(),
                        members.iter().cloned().collect::<BTreeSet<String>>(),
                    )
                })
                .collect::<std::collections::BTreeMap<String, BTreeSet<String>>>()
        };
        assert_eq!(
            scopes_as_sets(&merged.overloads),
            scopes_as_sets(&truth.overloads)
        );

        // The target's own dependency entries are dropped and replaced from the
        // delta (`src/a.go` no longer reaches the retired `old.go`, it now
        // reaches `b.go` through the unchanged file's signature).
        assert!(
            merged
                .dep_edges_rel
                .contains(&("src/a.go".to_string(), "src/b.go".to_string()))
        );
        assert!(
            !merged
                .dep_edges_rel
                .contains(&("src/a.go".to_string(), "src/old.go".to_string()))
        );
        // A surviving target's second-half entry (non-target `d.go` depend on
        // target `c.go`) is kept.
        assert!(
            merged
                .dep_edges_rel
                .contains(&("src/d.go".to_string(), "src/c.go".to_string()))
        );
        // A dependency on the deleted/renamed-away file is gone.
        assert!(
            !merged
                .dep_edges_rel
                .contains(&("src/b.go".to_string(), "src/old.go".to_string()))
        );

        // The touched `go` scaffolding merged: the retired module is gone, the
        // module with a surviving non-target file and the legacy module (no
        // `files` entry) survive, and each edge/language edge to the retired
        // module is dropped.
        let store = FactStore::at(store_root.clone()).load();
        let go = store
            .scaffolding("go", &cache_key, &post_digest("go"))
            .expect("the touched language has a record under the post-delta digest");
        assert!(go.modules.contains(&"go.svc".to_string()), "{go:?}");
        assert!(go.modules.contains(&"go.mixed".to_string()), "{go:?}");
        assert!(
            go.modules.contains(&"go.root".to_string()),
            "a legacy module with no `files` entry survives: {go:?}"
        );
        assert!(
            !go.modules.contains(&"go.retired".to_string()),
            "a module whose only file was a target and that the delta lacks is retired: {go:?}"
        );
        assert!(
            !go.files.contains_key("go.root"),
            "the legacy module keeps its absent `files` entry: {go:?}"
        );
        assert_eq!(
            go.files["go.svc"],
            vec!["src/a.go".to_string(), "src/b.go".to_string()],
            "a target module keeps its surviving non-target file"
        );
        assert_eq!(
            go.files["go.mixed"],
            vec!["src/c.go".to_string(), "src/d.go".to_string()]
        );
        assert!(
            go.edges
                .contains(&("go.root".to_string(), "go.svc".to_string()))
        );
        assert!(
            !go.edges
                .contains(&("go.root".to_string(), "go.retired".to_string())),
            "an edge to a retired module is dropped: {go:?}"
        );
        assert!(
            go.language_edges
                .contains(&("go".to_string(), "go.mixed".to_string()))
        );
        assert!(
            !go.language_edges
                .contains(&("go".to_string(), "go.retired".to_string())),
            "a language edge to a retired module is dropped: {go:?}"
        );

        // The merge is keyed on the post-delta digest: the pre-delta address
        // still holds the unmerged baseline (retired module included), so a
        // regression writing it back under the old digest would leave
        // `go.retired` at the address the next scan reads.
        let pre = store
            .scaffolding("go", &cache_key, &digest("go"))
            .expect("the pre-delta row survives until collection");
        assert!(
            pre.modules.contains(&"go.retired".to_string()),
            "the merged record was re-addressed, not written under the pre-delta digest: {pre:?}"
        );

        // The skipped language's stored scaffolding is unchanged.
        let java_after = FactStore::at(store_root.clone())
            .load()
            .scaffolding("java", &cache_key, &digest("java"))
            .unwrap();
        assert_eq!(
            java_after, java_before,
            "a skipped language's scaffolding stays unchanged"
        );

        // An empty-target delta scan (no frontend spawned, authored-only delta
        // graph) still takes the delta-merge arm: the stored deps/signatures/
        // overloads and the scaffolding survive instead of being wiped by a
        // full-scan `State::from_graph` over the empty graph.
        let state_before = State::load(&store_root, &scan_root);
        record(
            &store_root,
            &cache_key,
            &scan_root,
            &Graph::default(),
            &post_manifest,
            "sha-empty-delta",
            &BTreeSet::new(),
            true,
        )
        .unwrap();
        let state_after = State::load(&store_root, &scan_root);
        assert_eq!(
            state_after.dep_edges_rel, state_before.dep_edges_rel,
            "an empty-target delta keeps the stored dep edges"
        );
        assert_eq!(
            state_after.signatures, state_before.signatures,
            "an empty-target delta keeps the stored signatures"
        );
        assert_eq!(
            scopes_as_sets(&state_after.overloads),
            scopes_as_sets(&state_before.overloads),
            "an empty-target delta keeps the stored overloads"
        );
        let after_empty = FactStore::at(store_root.clone()).load();
        assert_eq!(
            after_empty
                .scaffolding("go", &cache_key, &post_digest("go"))
                .unwrap(),
            go,
            "an empty-target delta keeps the touched language's scaffolding"
        );
        assert_eq!(
            after_empty
                .scaffolding("java", &cache_key, &digest("java"))
                .unwrap(),
            java_before,
            "an empty-target delta keeps the skipped language's scaffolding"
        );

        // A body-only edit leaves the module scaffolding unchanged: a delta
        // graph whose extraction equals the stored record merges to that same
        // record (`merged == stored`) while the manifest OID moves
        // (`digest != previous`). The record must still be re-keyed under the
        // post-delta digest — the key a skipped-language `prepare` looks up
        // before deciding whether to promote every file of the language.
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
        let extracted = ModuleScaffolding::extract(&scaffolding_delta, &scan_root);
        assert_eq!(
            extracted
                .get("go")
                .expect("the delta extracts go scaffolding"),
            &go,
            "the delta graph extracts to the stored scaffolding (`merged == stored`)"
        );
        record(
            &store_root,
            &cache_key,
            &scan_root,
            &scaffolding_delta,
            &post2_manifest,
            "sha-rekey-delta",
            &BTreeSet::new(),
            true,
        )
        .unwrap();
        let after_rekey = FactStore::at(store_root.clone()).load();
        let prepare_lookup = after_rekey
            .scaffolding("go", &cache_key, &post2_digest("go"))
            .expect(
                "a scaffolding-equal delta re-keys the record under the moved digest so \
                 the skipped-language prepare lookup finds it instead of promoting every file",
            );
        assert_eq!(
            prepare_lookup, go,
            "the re-keyed record is the unchanged stored scaffolding"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (temp dir/state files/git/database); run via cargo test-e2e"]
    fn ps_change_narrows_targets_to_the_changed_file_set() {
        // prepare() does not widen targets: a ps change re-targets only the
        // changed file set, so unchanged ps files stay reuse candidates. The ps
        // stream is emitted whole by psfrontend's own self-walk, not by a
        // prepare-side target widening; a non-ps change pulls in no ps file.
        use apg::cache::{CacheKey, Manifest, ModuleScaffolding, ScanConfigKey};
        use apg::impact::OverloadIndex;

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
        // manifest + ScanRecord, the persisted overload state and a clean
        // previous database.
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
            // Model a COMPLETE store: a fact unit per manifest file, so
            // `prepare`'s per-file completeness promotion re-emits none of the
            // unchanged files. The ps stream is emitted whole by psfrontend's
            // own self-walk, so prepare adds no per-file ps widening.
            let mut facts = FactStore::at(store.clone()).load();
            for (rel, oid) in &manifest.entries {
                let frag = FileFragment {
                    rel_path: rel.clone(),
                    blob_oid: oid.clone(),
                    lang: language_of(rel).to_string(),
                    ..Default::default()
                };
                facts.put(&frag, &repo_dir.to_string_lossy(), &key).unwrap();
            }
            // Each language's scaffolding record, addressed by its own observed
            // file set: `prepare` promotes a language with no record for exactly
            // its inputs, so without one a non-ps change would pull that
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
            let scaffolding = ModuleScaffolding::extract(&scaffold, &repo_dir);
            let digests: std::collections::BTreeMap<String, String> = scaffolding
                .keys()
                .map(|lang| {
                    (
                        lang.clone(),
                        ModuleScaffolding::inputs_digest(lang, &manifest.entries),
                    )
                })
                .collect();
            for (lang, record) in &scaffolding {
                facts
                    .put_scaffolding(lang, record, &key, &digests[lang])
                    .unwrap();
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

            let mut g = Graph::default();
            g.nodes.insert(
                "ps.a.ps1.F".into(),
                located(
                    NodeKind::Function,
                    &repo_dir.join("a.ps1").to_string_lossy(),
                ),
            );
            g.nodes.insert(
                "go.x.X".into(),
                located(NodeKind::Function, &repo_dir.join("x.go").to_string_lossy()),
            );
            State {
                overloads: OverloadIndex::from_graph(&g, &repo_dir),
                ..Default::default()
            }
            .save(&store, &repo_dir)
            .unwrap();
            apg::testutil::touch_db(&apg_root);
            (dir, repo_dir, apg_root, repo)
        };

        // (1) Renaming F to G in a.ps1 narrows targets_rel to that one changed
        // file; the unchanged ps files become reuse candidates.
        {
            let (dir, repo_dir, apg_root, repo) = fixture("rename");
            std::fs::write(repo_dir.join("a.ps1"), "function G { 1 }\n").unwrap();
            commit(&repo, "rename F to G");

            let prepared = prepare(&repo_dir, &apg_root, &config, false);
            assert!(prepared.full_scan.is_none(), "{:?}", prepared.full_scan);
            let changed: BTreeSet<String> = ["a.ps1".to_string()].into();
            assert_eq!(
                prepared.targets_rel, changed,
                "targets narrow to the changed file, no unchanged ps/x.go/README.md"
            );
            let reused: BTreeSet<String> = prepared
                .reuse_candidates
                .iter()
                .map(|r| r.rel.clone())
                .collect();
            assert!(
                ps_files
                    .difference(&changed)
                    .all(|rel| reused.contains(rel)),
                "the unchanged ps files stay reuse candidates: {reused:?}"
            );
            assert!(
                !reused.contains("a.ps1"),
                "the changed file is not reused: {reused:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // (2) A non-ps change (README.md, then x.go) pulls in no ps file, and
        // every ps file stays a reuse candidate.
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

    /// An ordinary (non-`--force`) reuse scan must not trust a
    /// present-but-incomplete module scaffolding record: the warm probe's
    /// completeness predicate misses, the untrusted Go record promotes the Go
    /// files into the target set, the language's frontend reruns, and the
    /// published database carries the modules the record omitted — with no
    /// `spec drift` abort.
    ///
    /// A scratch `/tmp` Go repo (`go.mod` module `scratch`, packages `a` and
    /// `b`) extracts a pure-intermediate `go.scratch` Module — no `File` child,
    /// so only the scaffolding record can carry it. One cold scan records the
    /// complete scaffolding; the test then rewrites that record under the exact
    /// inputs digest the next scan computes, dropping the pure-intermediate
    /// module and one file-anchored package module (so a declaration the reused
    /// units carry loses its last recorded prefix) and every edge naming them.
    /// `db.lbug` is discarded (the fact store kept) so the scan passes the
    /// freshness fast path and reaches the warm probe. The probe must miss —
    /// no `warm cache` line, the Go frontend runs — and with `db.lbug`
    /// discarded the promoted Go target set meets the absent previous database,
    /// so the scan takes the full-scan fallback (`FullScanReason::NoPreviousDatabase`
    /// — the `[scan] no usable previous worktree database … — full scan` line)
    /// instead of `[scan] incremental:` and publishes the dropped Modules
    /// without a `spec drift` abort. The poisoned record is asserted module-less
    /// before the scan (the negative control): a trusted record would have
    /// published without them.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn incomplete_record_is_not_trusted_by_a_reuse_scan() {
        use apg::cache::{Manifest, ModuleScaffolding};
        use apg::testutil::{ApgCommand, Repo};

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
        let correct = store
            .scaffolding("go", &record.cache_key, &digest)
            .expect("the cold scan records the go scaffolding under the observed inputs");
        // A pure-intermediate module has no `File` child, so only the
        // scaffolding record can carry it.
        let intermediate = correct
            .modules
            .iter()
            .find(|m| !correct.files.contains_key(*m))
            .expect("the Go fixture carries a pure-intermediate module")
            .clone();
        // A file-anchored package module: dropping it together with the
        // intermediate leaves its reused unit's declaration with no recorded
        // module prefix, which is what makes the record detectably incomplete.
        let leaf = correct
            .files
            .keys()
            .find(|m| **m != intermediate)
            .expect("the Go fixture carries a file-anchored package module")
            .clone();

        // The poisoned record: the same inputs digest, both modules and every
        // edge naming them dropped.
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

    /// requirements.requirement.reused-stream-reproduces-every-node: the
    /// record-completeness verdict drives the incremental prepare's promotion,
    /// not merely the warm probe. A partial scan skips a language whose
    /// scaffolding record reproduces its observed modules; a present-but-
    /// incomplete record must instead promote that language's files into the
    /// target set, so its frontend re-emits (and re-records) it, and a promoted
    /// file is never left in the reuse plan.
    ///
    /// A scratch `/tmp` Go repo (`go.mod` module `scratch`, packages `a` and
    /// `b`, plus a `README.md`) lets one cold scan record every language's
    /// complete scaffolding. The test then edits `README.md` only — the `md`
    /// stream is the scan's sole changed language, so `go` has no targeted file
    /// and is exactly the language the promotion block decides on — and poisons
    /// the `go` record under the inputs digest the next `prepare` computes,
    /// dropping the pure-intermediate module together with one file-anchored
    /// package module and every edge naming them. With `db.lbug` still present,
    /// `prepare` is a partial incremental scan, so both arms run on the same
    /// tree state and differ only in the record: the poisoned arm promotes both
    /// Go files into the target set (and out of the reuse candidates), the
    /// control arm — the complete record restored — keeps them reuse
    /// candidates, so the promotion is attributable to the record's
    /// incompleteness, never to the edit.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/fact store); run via cargo test-e2e"]
    fn incomplete_record_promotes_its_language_into_the_target_set() {
        use apg::cache::{CacheKey, Manifest, ModuleScaffolding, ScanConfigKey};
        use apg::testutil::{ApgCommand, Repo};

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
        // state the promotion block decides on.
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
        // edge naming them dropped.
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
        drop(store);

        // The poisoned arm: the record cannot reproduce its language, so every
        // Go file is promoted into the target set and none stays reusable.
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
        // restored keeps the language skipped — the promotion is the record's
        // incompleteness, never the edit.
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
    /// foreign or partial, and a reused unit that names a language root as an
    /// unresolved target, both make the recorded Language set untrustworthy.
    /// The warm probe must miss and the affected language's frontend must
    /// rerun, so the published Language set equals a `--force` rebuild's —
    /// `json` present as a real `Language` (never replaced by an
    /// `UnresolvedTarget` placeholder) and no spurious `dockerfile` root or
    /// foreign module leaking out of the poisoned record.
    ///
    /// A scratch `/tmp` repo (`README.md` + `data.json`, plus the fixture's own
    /// `.gitignore`) records the `md`/`json`/`misc` structural streams on one
    /// cold scan. Two arms then poison the reuse state in isolation, each with
    /// `db.lbug` discarded (the fact store kept) so the scan passes the
    /// unchanged-tree fast path and reaches the warm probe:
    ///
    /// - a foreign `json` scaffolding record — it attests a `dockerfile`
    ///   Language and a module rooted there — which a trusted replay would
    ///   splice into the graph;
    /// - a genuine record beside an `unresolved` node naming `json` injected
    ///   into the unchanged `README.md` unit, which a warm assembly would admit
    ///   before the skipped json root.
    ///
    /// Each arm's untrusted record or shadowing unit promotes the json stream
    /// and reruns the json frontend (no `warm cache`), and with `db.lbug`
    /// discarded the absent previous database takes the full-scan fallback
    /// (`FullScanReason::NoPreviousDatabase` — the `[scan] no usable previous
    /// worktree database … — full scan` line) instead of `[scan] incremental:`;
    /// each arm's published Language set and code identities must match a
    /// subsequent `--force` rebuild's. Both poisons are then re-posed for the
    /// ordinary `prepare`: with a changed `README.md` as the sole stage-1
    /// target, a foreign record or a shadowing unchanged unit must promote the
    /// json stream out of reuse into the target set.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/struct frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn foreign_partial_record_never_publishes_a_wrong_language_set() {
        use apg::cache::{CacheKey, FragNode, Manifest, ModuleScaffolding, ScanConfigKey};
        use apg::testutil::{ApgCommand, Repo};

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
            let (_, rows) = apg::splice::query_rows(&conn, query).unwrap();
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

        // Discard only the derived index, keeping the fact store: a fresh
        // `db.lbug` on an unchanged tree returns on the fast path before the
        // warm probe ever sees the record.
        let discard_db = || {
            for suffix in ["", ".wal", ".shm"] {
                let _ = std::fs::remove_file(repo.root.join(format!("apg/.trans/db.lbug{suffix}")));
            }
        };

        // Arm 1 — a foreign record and no shadowing unit. The json scaffolding
        // attests another Language and roots a module there, so a trusted
        // replay would splice that foreign module into the graph.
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
            "the foreign record promotes the json stream and, with db.lbug discarded, the absent previous database must take the full-scan fallback: {foreign_err}"
        );
        assert!(
            !foreign_err.contains("[scan] incremental:"),
            "the promoted target set with an absent previous database must not log an incremental prepare: {foreign_err}"
        );
        assert!(
            foreign_err.contains("[scan] running json frontend"),
            "the foreign record's language must rerun rather than be reused: {foreign_err}"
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
            "a foreign record's module must never be spliced into the graph: {foreign_code:?}"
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

        // The prepare arms — the incremental prepare's own promotion decision.
        // A changed README makes `md` the sole stage-1 target, so `json` keeps a
        // non-empty observed set with no target of its own and is exactly the
        // language the promotion block decides on.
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

        let store = FactStore::resolve(&repo.apg_root()).expect("reopen the shared fact store");
        store
            .put_scaffolding("json", &foreign, &cache_key, &json_digest)
            .unwrap();
        store.save_index().unwrap();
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
            "a foreign record must promote the json stream: {:?}",
            prepared.targets_rel
        );
        assert!(
            !prepared
                .reuse_candidates
                .iter()
                .any(|f| f.rel == "data.json"),
            "a promoted json file is re-emitted, never spliced: {:?}",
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
            "a promoted json file is re-emitted, never spliced: {:?}",
            prepared.reuse_candidates
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Delta scaling on a real scratch repo (candidate binary only): at a FIXED
    /// tracked-file scale, both a one-file and a wider (several-file) committed
    /// post-commit delta finish under a fixed wall bound (a serial-pass noise
    /// tolerance documented on `WALL_BOUND_MS`), and the
    /// `ingest-assembly` phase does not grow with delta width — assembly
    /// consumes the spawned go frontend's emitted stream (all ten Go files in
    /// both deltas), so it has no delta term. Under the per-language spawn rule
    /// both committed Go deltas spawn ONLY the go frontend (the misc `go.mod`
    /// and `.gitignore` are skipped and their facts reused) and take the splice
    /// path (`[load] splice:` / `full load skipped`, never the whole-base
    /// full-load fallback line), while a `--force` scan of the SAME tree runs a
    /// from-scratch full load (`[load] Database::new`). The measured figures
    /// are printed on one stable, greppable line for the gate report to quote.
    /// Self-contained (`global.constraint.self-contained-tests`): scratch `/tmp`
    /// repo only.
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

        // The cold full scan: no seed to splice, so it full-loads and records
        // the baseline database and fact store the deltas diff against.
        let (_, _, _, cold_err) = scan(&["scan", "."]);
        assert!(
            !cold_err.contains("[load] splice:") && cold_err.contains("[load] Database::new"),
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
            one_err.contains("[load] splice:") && one_err.contains("full load skipped"),
            "a committed one-file Go delta must take the splice path: {one_err}"
        );
        assert!(
            !one_err.contains("[load] full-load fallback"),
            "the per-language delta must never take the full-load fallback: {one_err}"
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
            wide_err.contains("[load] splice:") && wide_err.contains("full load skipped"),
            "a committed wide Go delta must take the splice path: {wide_err}"
        );
        assert!(
            !wide_err.contains("[load] full-load fallback"),
            "the per-language delta must never take the full-load fallback: {wide_err}"
        );

        // A `--force` scan of the SAME tree: discard the index and rebuild from
        // scratch — the from-scratch full load the delta's splice is measured
        // against.
        let (_, _, force_db_ns, force_err) = scan(&["scan", ".", "--force"]);
        assert!(
            force_err.contains("[load] Database::new")
                && !(force_err.contains("[load] splice:")
                    && force_err.contains("full load skipped")),
            "--force must run the from-scratch full load, never the splice: {force_err}"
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

        // (2) Assembly has NO delta term: at a fixed tracked-file scale the
        // spawned go frontend's emitted stream (all ten Go files in both
        // deltas) drives `ingest-assembly`, so a six-file delta must not grow
        // it proportionally to delta width (6x). Allow a 2x + 2 ms bracket for
        // scheduling noise; the point is no width growth.
        let assembly_cap_ns = one_asm_ns.saturating_mul(2).saturating_add(2_000_000);
        assert!(
            wide_asm_ns <= assembly_cap_ns,
            "ingest-assembly must not grow with delta width: one={one_asm_ns}ns wide={wide_asm_ns}ns (cap {assembly_cap_ns}ns)"
        );

        // (3) Both deltas spliced (asserted above), the force scan ran the
        // from-scratch full load. Print all figures.
        println!(
            "delta scaling: one_file_wall_ms={one_wall_ms} wide_wall_ms={wide_wall_ms} \
             one_assembly_ns={one_asm_ns} wide_assembly_ns={wide_asm_ns} \
             splice_db_load_ns={one_db_ns} force_db_load_ns={force_db_ns} \
             wide_splice_db_load_ns={wide_db_ns}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The changed-tree per-language spawn selection: a scan spawns only the
    /// installed frontends whose language owns a stage-1 target — the
    /// changed/removed paths mapped through `language_of` plus the manifest claim
    /// selector (`manifest_language`), bucketed by `language_bucket` — then only
    /// the cascade and whole-language target languages in stage 2; a skipped
    /// language's facts and module scaffolding survive from the fact store, and
    /// each targeted scan's database equals a `--force` rebuild on every table.
    ///
    /// A scratch `/tmp` Go + SQL tree (plus the fixture's `README.md` and
    /// `.gitignore`) has four installed present-file languages — `go`, `sql`,
    /// `md`, `misc` — and a Go reverse-dependency cut (`b/b.go` calls `a/a.go`'s
    /// untouched `Keep`, so `a/a.go`'s `Leaf` signature change cascades to
    /// `b/b.go`). Four changed-tree arms:
    ///
    /// 1. a `README.md` edit — the plain changed-path mapping: only `md` spawns,
    ///    while the skipped `go`/`sql`/`misc` facts and module scaffolding
    ///    survive from the store;
    /// 2. a `go.mod` edit — the manifest claim selector: `misc` from `language_of`
    ///    plus `go` from `manifest_language`, so only `go` and `misc` spawn;
    /// 3. a Go `Leaf` signature change — stage 1 spawns only `go`, the signature
    ///    early cutoff cascades to `b/b.go`, and stage 2 re-spawns only `go`;
    /// 4. a Go `Leaf` signature change beside a removed `Db/Other.sql` — stage 1
    ///    spawns `go` and `sql`; the cascade pulls `b/b.go` and the SQL
    ///    whole-language widening pulls the tracked `.sql` files, so stage 2
    ///    re-spawns only `go` and `sql` (never `md`/`misc`), and the deleted
    ///    file's rows are gone.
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
                apg::splice::query_rows(&conn, "CALL show_tables() RETURN name, type").unwrap();
            let name_i = apg::splice::column_index(&names, "name").unwrap();
            let type_i = apg::splice::column_index(&names, "type").unwrap();
            let mut out: BTreeMap<String, usize> = BTreeMap::new();
            for table_row in tables {
                let table = apg::splice::cell(&table_row, name_i);
                let kind = apg::splice::cell(&table_row, type_i);
                let (tnames, trows) =
                    apg::splice::query_rows(&conn, &format!("CALL table_info('{table}') RETURN *"))
                        .unwrap();
                let prop_i = apg::splice::column_index(&tnames, "name").unwrap();
                let mut props: Vec<String> =
                    trows.iter().map(|r| apg::splice::cell(r, prop_i)).collect();
                props.sort();
                let (_, rows) = if kind == "REL" {
                    let mut columns: Vec<String> = vec!["a.fqn".into(), "b.fqn".into()];
                    columns.extend(props.iter().map(|p| format!("r.`{p}`")));
                    apg::splice::query_rows(
                        &conn,
                        &format!("MATCH (a)-[r:{table}]->(b) RETURN {}", columns.join(", ")),
                    )
                    .unwrap()
                } else {
                    let columns: Vec<String> = props.iter().map(|p| format!("n.`{p}`")).collect();
                    apg::splice::query_rows(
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
        // The spawns split at the signature-cascade line: stage 1 before it,
        // stage 2 after it (and whether the cascade line appeared at all).
        let cascade_spawns = |log: &str| -> (Vec<String>, Vec<String>, bool) {
            let (mut before, mut after) = (Vec::new(), Vec::new());
            let mut cascaded = false;
            for line in log.lines() {
                if line.contains("signature change cascades to") {
                    cascaded = true;
                    continue;
                }
                if let Some(lang) = line
                    .strip_prefix("[scan] running ")
                    .and_then(|rest| rest.strip_suffix(" frontend..."))
                {
                    if cascaded {
                        after.push(lang.to_string());
                    } else {
                        before.push(lang.to_string());
                    }
                }
            }
            (before, after, cascaded)
        };
        let db_fqns = |query: &str| -> BTreeSet<String> {
            let db =
                lbug::Database::new(&db_path, apg::testutil::fixture_db_config().read_only(true))
                    .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
            let conn = lbug::Connection::new(&db).unwrap();
            let (_, rows) = apg::splice::query_rows(&conn, query).unwrap();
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
        assert!(
            !log.contains("signature change cascades to"),
            "a README.md edit must not cascade: {log}"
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

        // ---- (3) The signature cascade: stage 1 go, stage 2 go ------------
        repo.write(
            "a/a.go",
            "package a\n\nfunc Leaf(x, y int) int { return x + y }\n\nfunc Keep() int { return 42 }\n",
        );
        repo.commit_all("change the Leaf signature");
        let log = scan(&["scan", "."]);
        let (stage1, stage2, cascaded) = cascade_spawns(&log);
        assert!(
            cascaded && log.contains("[scan] signature change cascades to 1 dependent file(s)"),
            "the Leaf signature change must cascade to the one dependent file b/b.go: {log}"
        );
        assert_eq!(
            stage1,
            vec!["go".to_string()],
            "stage 1 must spawn only the changed language go: {log}"
        );
        assert_eq!(
            stage2,
            vec!["go".to_string()],
            "stage 2 must re-spawn only the cascade language go: {log}"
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
        assert_force_equal("signature change cascade");

        // ---- (4) Cascade + whole-language sql widening + removed path ------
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
        let (stage1, stage2, cascaded) = cascade_spawns(&log);
        assert!(
            cascaded && log.contains("[scan] signature change cascades to 1 dependent file(s)"),
            "the Leaf signature change must cascade to b/b.go: {log}"
        );
        assert_eq!(
            stage1,
            vec!["go".to_string(), "sql".to_string()],
            "stage 1 must spawn go (changed signature) and sql (the removed .sql path): {log}"
        );
        assert_eq!(
            stage2,
            vec!["go".to_string(), "sql".to_string()],
            "stage 2 must re-spawn only the cascade language go and the whole-language sql \
             target language, never md/misc: {log}"
        );
        assert!(
            !spawns(&log)
                .iter()
                .any(|lang| lang == "md" || lang == "misc"),
            "the skipped md and misc frontends must never spawn: {log}"
        );
        assert!(
            db_fqns("MATCH (f:File {fqn: 'Db/Other.sql'}) RETURN f.fqn").is_empty(),
            "the deleted Db/Other.sql rows must be gone from the database"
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
        assert_force_equal("cascade + whole-language sql");

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }
}
