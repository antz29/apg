use super::*;
use crate::classify::ApgConfig;
use crate::graph::Graph;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn located_node(kind: NodeKind, path: &str) -> Node {
    Node {
        kind,
        location: Some(Location {
            path: PathBuf::from(path),
            start: 0,
            end: 1,
            start_line: 1,
            end_line: 1,
        }),
        code_type: "src".into(),
        ..Node::default()
    }
}

fn module_node() -> Node {
    Node {
        kind: NodeKind::Module,
        ..Node::default()
    }
}

/// A body id whose 32 bytes are all `byte` — one distinct id per byte value.
fn body_id(byte: u8) -> BodyId {
    [byte; 32]
}

/// One stored unit row plus its key, with the format/config/lang
/// parts fixed so the caller varies only the identity a manifest matches on.
fn unit(rel: &str, oid: &str, body: u8, writer_root: &str) -> (UnitKey, UnitRow) {
    (
        UnitKey {
            format: FACTS_FORMAT_VERSION,
            jsonl_schema: JSONL_SCHEMA_VERSION.into(),
            projection: PROJECTION_RULES_VERSION.into(),
            config_digest: "cfg".into(),
            lang: "go".into(),
            rel: rel.into(),
            oid: oid.into(),
        },
        UnitRow {
            body: body_id(body),
            inputs: String::new(),
            writer_root: writer_root.into(),
        },
    )
}

/// One language's stored module-scaffolding row, addressed by the digest of the
/// live worktree manifest `entries` observes for that language.
fn scaffolding(
    lang: &str,
    entries: &BTreeMap<String, String>,
    body: u8,
) -> (ScaffoldingKey, BodyId) {
    (
        ScaffoldingKey {
            format: FACTS_FORMAT_VERSION,
            jsonl_schema: JSONL_SCHEMA_VERSION.into(),
            projection: PROJECTION_RULES_VERSION.into(),
            config_digest: "cfg".into(),
            lang: lang.into(),
            inputs_digest: ModuleScaffolding::inputs_digest(lang, entries),
        },
        body_id(body),
    )
}

/// A live worktree manifest with one `repo-relative path -> blob OID` entry.
fn manifest(rel: &str, oid: &str) -> BTreeMap<String, String> {
    [(rel.to_string(), oid.to_string())].into_iter().collect()
}

/// A pure in-memory fixture graph for the single-pass index property: one
/// module over three files, a module hierarchy edge (module -> module), a
/// call/use across files, an unresolved target shared by two files, two
/// edges in one file to the SAME unresolved target (within-fragment dedup),
/// and a File node with no declarations.
fn index_fixture() -> Graph {
    let mut g = Graph::default();
    g.nodes.insert("m".into(), module_node());
    g.nodes.insert("m.sub".into(), module_node());
    g.contains.insert(("m".into(), "m.sub".into()));

    // File a: a struct + two functions, one call and one use, and two
    // unresolved edges to the SAME target.
    g.nodes
        .insert("/r/a.go".into(), located_node(NodeKind::File, "/r/a.go"));
    g.nodes
        .insert("m.a.A".into(), located_node(NodeKind::Struct, "/r/a.go"));
    g.nodes
        .insert("m.a.F".into(), located_node(NodeKind::Function, "/r/a.go"));
    g.nodes
        .insert("m.a.F2".into(), located_node(NodeKind::Function, "/r/a.go"));
    g.contains.insert(("m".into(), "/r/a.go".into()));
    g.contains.insert(("/r/a.go".into(), "m.a.A".into()));
    g.contains.insert(("/r/a.go".into(), "m.a.F".into()));
    g.contains.insert(("/r/a.go".into(), "m.a.F2".into()));
    g.calls.insert(("m.a.F".into(), "m.b.G".into()));
    g.uses.insert(("m.a.F".into(), "m.b.B".into()));
    g.unresolved_calls
        .insert(("m.a.F".into(), "fmt.Println".into(), "func(...)".into()));
    g.unresolved_calls
        .insert(("m.a.F2".into(), "fmt.Println".into(), "func(...)".into()));
    g.unresolved_uses.insert(("m.a.A".into(), "os.File".into()));

    // File b: the call/use targets plus an unresolved edge to the SAME
    // target a carries (its own row, no cross-file coupling).
    g.nodes
        .insert("/r/b.go".into(), located_node(NodeKind::File, "/r/b.go"));
    g.nodes
        .insert("m.b.B".into(), located_node(NodeKind::Struct, "/r/b.go"));
    g.nodes
        .insert("m.b.G".into(), located_node(NodeKind::Function, "/r/b.go"));
    g.contains.insert(("m".into(), "/r/b.go".into()));
    g.contains.insert(("/r/b.go".into(), "m.b.B".into()));
    g.contains.insert(("/r/b.go".into(), "m.b.G".into()));
    g.calls.insert(("m.b.G".into(), "m.a.F".into()));
    g.uses.insert(("m.b.G".into(), "m.a.A".into()));
    g.unresolved_calls
        .insert(("m.b.G".into(), "fmt.Println".into(), "func(...)".into()));

    // The unresolved-target rows the fragments carry.
    g.nodes.insert(
        "fmt.Println".into(),
        Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some("stdlib".into()),
            ..Node::default()
        },
    );
    g.nodes.insert(
        "os.File".into(),
        Node {
            kind: NodeKind::UnresolvedTarget,
            category: Some("external".into()),
            ..Node::default()
        },
    );

    // A File node with no declarations (only the module -> file edge).
    g.nodes.insert(
        "/r/empty.go".into(),
        located_node(NodeKind::File, "/r/empty.go"),
    );
    g.contains.insert(("m".into(), "/r/empty.go".into()));
    g
}

mod unit {
    use super::*;

    /// `rebase` promotes the checkout-relative
    /// cache model to the repo-relative identity base. A stored identity
    /// (the form the cache now writes) passes through verbatim regardless of
    /// the reading worktree; a legacy ABSOLUTE path is stripped of its
    /// writer root to its `/`-separated tail — never re-joined onto the
    /// reader's root, so a unit written in one worktree composes in another.
    #[test]
    fn rebase_yields_repo_relative_identity_for_both_worktrees() {
        // A stored repo-relative identity is portable: two reader roots (two
        // worktrees at the same commit) yield the SAME identity.
        assert_eq!(rebase("/writer/wt", "/reader/wt", "src/a.rs"), "src/a.rs");
        assert_eq!(rebase("/writer/wt", "/other/wt", "src/a.rs"), "src/a.rs");
        // An identifier (a Module/Struct/Function fqn) passes through too.
        assert_eq!(rebase("/writer/wt", "/reader/wt", "go.pkg.F"), "go.pkg.F");
        // A legacy absolute path is stripped to its repo-relative tail.
        assert_eq!(
            rebase("/writer/wt", "/reader/wt", "/writer/wt/src/a.rs"),
            "src/a.rs"
        );
        // An absolute spelling of the READER's own tree normalizes to the
        // same repo-relative tail too (task-6: cross-checkout reuse never
        // leaks a checkout path).
        assert_eq!(
            rebase("/writer/wt", "/reader/wt", "/reader/wt/src/a.rs"),
            "src/a.rs"
        );
        // An absolute path outside the writer root is left alone (no root to
        // strip).
        assert_eq!(
            rebase("/writer/wt", "/reader/wt", "/elsewhere/a.rs"),
            "/elsewhere/a.rs"
        );
    }

    /// The cache key is the version/format/config identity: the store's
    /// explicit facts format version beside the JSONL schema, the ingestor
    /// projection rules and the scan-config digest. A format change alone moves
    /// the token; a binary version bump cannot, because the running package
    /// version is not a key input.
    #[test]
    fn cache_key_tracks_version_schema_projection_and_config() {
        let base = ScanConfigKey {
            languages: vec!["go".into()],
            excludes: vec![],
            modules: vec![],
            classification: classification_digest(None),
            frontends: Default::default(),
        };
        let k = CacheKey::compute(&base);
        // The store's explicit facts format version is folded in, beside the
        // pinned schema/projection versions and the config digest.
        assert_eq!(k.format, FACTS_FORMAT_VERSION);
        assert_eq!(k.jsonl_schema, JSONL_SCHEMA_VERSION);
        assert_eq!(k.projection, PROJECTION_RULES_VERSION);
        assert!(!k.config.is_empty());
        // A config drift (an added exclude) changes the key.
        let mut cfg2 = base.clone();
        cfg2.excludes.push("vendor".into());
        let k2 = CacheKey::compute(&cfg2);
        assert!(!k.matches(&k2));
        // Ordering of the config lists never matters (sorted rendering).
        let mut cfg3 = base.clone();
        cfg3.languages.push("java".into());
        let mut cfg4 = ScanConfigKey {
            languages: vec!["java".into(), "go".into()],
            ..base.clone()
        };
        let _ = &mut cfg4;
        assert_eq!(
            CacheKey::compute(&cfg3).config,
            CacheKey::compute(&cfg4).config
        );
        // Identical configs render identical keys.
        assert!(CacheKey::compute(&base).matches(&CacheKey::compute(&base)));
        // A format-version change alone moves the token and the identity.
        let mut format_bumped = k.clone();
        format_bumped.format += 1;
        assert_ne!(format_bumped.token(), k.token());
        assert!(!format_bumped.matches(&k));
        // The key carries no binary-version component, so a package version
        // bump can never move the token: `compute` (the only production
        // constructor) supplies the facts format version.
        let rendered = serde_json::to_value(&k).unwrap();
        for part in ["format", "jsonl_schema", "projection", "config"] {
            assert!(rendered.get(part).is_some(), "missing key part {part}");
        }
        assert!(rendered.get("binary_version").is_none());
    }

    /// The classification identity is part of the global cache key. Code-type
    /// classification is built-in-only, so the key folds a built-in identity
    /// constant plus the config `ignore` list — never the removed
    /// `default`/`types`/`structural` keys. Equal inputs fold to equal keys and
    /// the digest is deterministic; the ignore list (added, removed or
    /// reordered) moves the key, a legacy config carrying the removed keys
    /// digests the same as one without them, and the existing
    /// language/exclude/module identity is unchanged.
    #[test]
    fn cache_key_folds_the_classification_config() {
        let key = |cfg: Option<&ApgConfig>| {
            CacheKey::compute(&ScanConfigKey {
                languages: vec!["go".into()],
                excludes: vec![],
                modules: vec![],
                classification: classification_digest(cfg),
                frontends: Default::default(),
            })
        };
        let with_ignore = |ignore: Vec<String>| ApgConfig {
            cache: None,
            ignore,
            durable: false,
            frontends: Default::default(),
        };

        // (a) Equal inputs → the same key; an absent config folds the same
        // built-in identity and empty ignore list as a bare config.
        let bare = ApgConfig::default();
        let ka = key(Some(&bare));
        let digest_a = classification_digest(Some(&bare));
        assert!(ka.matches(&key(Some(&ApgConfig::default()))));
        assert_eq!(classification_digest(None), digest_a);
        assert!(ka.matches(&key(None)));

        // (b) The built-in identity constant is folded in (the digest is a
        // non-empty identity), and each differing ignore list moves the digest
        // and the key.
        assert!(!digest_a.is_empty());
        let ignore_changed = with_ignore(vec!["target/".into()]);
        let digest_ignore = classification_digest(Some(&ignore_changed));
        assert_ne!(digest_ignore, digest_a);
        let key_ignore = key(Some(&ignore_changed));
        assert_ne!(key_ignore.config, ka.config);
        assert!(!ka.matches(&key_ignore));
        assert_eq!(
            classification_digest(Some(&with_ignore(vec!["target/".into()]))),
            digest_ignore
        );
        assert!(key(Some(&with_ignore(vec!["target/".into()]))).matches(&key_ignore));
        assert_ne!(
            classification_digest(Some(&with_ignore(vec!["target/".into(), "*.log".into()]))),
            classification_digest(Some(&with_ignore(vec!["*.log".into(), "target/".into()])))
        );

        // (c) The removed `default`/`types`/`structural` keys are ignored: a
        // legacy config carrying them digests the same as one without them.
        let legacy: ApgConfig = serde_json::from_str(
            r#"{"default":"lib","types":[{"name":"test","globs":["**/tests/**"],"names":["Test*"]}],"structural":{"include":["**/*.yml"],"exclude":["vendor/**"],"code_type":"cfg"}}"#,
        )
        .unwrap();
        assert_eq!(classification_digest(Some(&legacy)), digest_a);
        assert!(key(Some(&legacy)).matches(&ka));

        // (d) The language/exclude/module identity still holds: each moves the
        // key on its own, independent of the classification digest, while an
        // identical config stays stable.
        let base = ScanConfigKey {
            languages: vec!["go".into()],
            excludes: vec![],
            modules: vec![],
            classification: digest_a,
            frontends: Default::default(),
        };
        let built = CacheKey::compute(&base);
        let mut lang = base.clone();
        lang.languages.push("java".into());
        assert!(!built.matches(&CacheKey::compute(&lang)));
        let mut excl = base.clone();
        excl.excludes.push("vendor".into());
        assert!(!built.matches(&CacheKey::compute(&excl)));
        let mut mods = base.clone();
        mods.modules.push("core".into());
        assert!(!built.matches(&CacheKey::compute(&mods)));
        assert!(built.matches(&CacheKey::compute(&base)));
    }

    /// Each selected frontend's opaque option map is folded into the key by
    /// id, so a changed `frontends.<id>` map (e.g. the COBOL dialect value)
    /// moves the key while an identical map leaves it untouched, and adding
    /// any option map to a bare key moves it. The core names no frontend
    /// property — the map's JSON text is opaque to it.
    #[test]
    fn cache_key_folds_the_frontend_options() {
        let base = ScanConfigKey {
            languages: vec!["cobol".into()],
            ..Default::default()
        };
        let key = |id: &str, json: &str| {
            let mut frontends = BTreeMap::new();
            frontends.insert(id.to_string(), json.to_string());
            CacheKey::compute(&ScanConfigKey {
                frontends,
                ..base.clone()
            })
        };
        // (a) An identical per-id map folds to the same key.
        assert!(
            key("cobol", r#"{"dialect":"cobol85"}"#)
                .matches(&key("cobol", r#"{"dialect":"cobol85"}"#))
        );
        // (b) A changed value for the same frontend id moves the key.
        assert!(
            !key("cobol", r#"{"dialect":"cobol85"}"#)
                .matches(&key("cobol", r#"{"dialect":"ibm"}"#))
        );
        // (c) A non-empty map differs from the bare key with no frontends.
        assert!(!key("cobol", r#"{"dialect":"cobol85"}"#).matches(&CacheKey::compute(&base)));
    }

    #[test]
    fn manifest_diff_reports_added_modified_removed() {
        let mut older = Manifest::default();
        older.entries.insert("a.go".into(), "oid-a".into());
        older.entries.insert("b.go".into(), "oid-b".into());
        let mut newer = Manifest::default();
        newer.entries.insert("a.go".into(), "oid-a".into()); // unchanged
        newer.entries.insert("b.go".into(), "oid-b2".into()); // modified
        newer.entries.insert("c.go".into(), "oid-c".into()); // added
        let d = older.diff(&newer);
        assert!(d.added.contains("c.go"));
        assert!(d.modified.contains("b.go"));
        assert!(d.removed.is_empty());
        assert_eq!(d.changed().len(), 2);
        // A deletion is reported as removed.
        let d2 = newer.diff(&older);
        assert!(d2.removed.contains("c.go"));
        assert!(d2.modified.contains("b.go"));
        assert!(d2.added.is_empty());
    }

    /// The single-pass per-file index is falsifiably ONE
    /// traversal (its visit counters equal the graph's own sizes and do not
    /// grow as fragments are derived) and byte-identical to the unchanged
    /// pre-fix `from_graph` per-file scan oracle.
    #[test]
    fn file_index_visits_each_node_and_edge_once_and_matches_reference_fragments() {
        let g = index_fixture();
        let index = FileIndex::build(&g);
        let edge_total = g.contains.len()
            + g.calls.len()
            + g.uses.len()
            + g.unresolved_calls.len()
            + g.unresolved_uses.len();

        // (a) ONE traversal: the counters equal the graph's own sizes.
        assert_eq!(index.node_visits(), g.nodes.len());
        assert_eq!(index.edge_visits(), edge_total);

        // (b) equivalence for EVERY indexed file, against the unchanged
        // pre-fix `from_graph` oracle.
        let files = index.files();
        assert!(files.contains("/r/a.go"), "{files:?}");
        assert!(files.contains("/r/b.go"), "{files:?}");
        assert!(files.contains("/r/empty.go"), "{files:?}");
        let mut with_declarations = 0usize;
        for abs in &files {
            let reference = FileFragment::from_graph(&g, abs, "rel", "oid", "go");
            let got = FileFragment::from_index(&index, abs, "rel", "oid", "go");
            assert_eq!(got, reference, "index fragment differs for {abs}");
            if !got.nodes.is_empty() {
                with_declarations += 1;
            }
        }
        assert!(
            with_declarations >= 3,
            "the fixture must exercise real fragments"
        );

        // Deriving every fragment did NOT re-traverse the graph — the
        // counters stay frozen at their build-time values.
        assert_eq!(index.node_visits(), g.nodes.len());
        assert_eq!(index.edge_visits(), edge_total);

        // The unresolved-carrying fragment keeps its carried target rows, and
        // two edges to the same target dedup to ONE row within the fragment.
        let a = FileFragment::from_index(&index, "/r/a.go", "a.go", "oid-a", "go");
        let unresolved: Vec<&str> = a
            .nodes
            .iter()
            .filter(|n| n.kind == "unresolved")
            .map(|n| n.fqn.as_str())
            .collect();
        assert!(unresolved.contains(&"fmt.Println"), "{unresolved:?}");
        assert!(unresolved.contains(&"os.File"), "{unresolved:?}");
        assert_eq!(
            unresolved.iter().filter(|f| **f == "fmt.Println").count(),
            1,
            "within-fragment dedup: {unresolved:?}"
        );
        assert_eq!(a.modules, vec!["m".to_string()]);
        // Two files referencing the SAME unresolved target each carry their
        // own row; neither leaks the other's declarations.
        let b = FileFragment::from_index(&index, "/r/b.go", "b.go", "oid-b", "go");
        assert!(b.nodes.iter().any(|n| n.fqn == "fmt.Println"));
        assert!(
            !b.nodes.iter().any(|n| n.fqn == "m.a.A"),
            "no cross-file coupling"
        );
        assert!(
            !a.nodes.iter().any(|n| n.fqn == "m.b.B"),
            "no cross-file coupling"
        );

        // (c) a path the graph does not carry yields the empty fragment, and a
        // Module/Contains-only graph visits its objects but keys no file.
        let missing = FileFragment::from_index(&index, "/r/nope.go", "nope.go", "oid", "go");
        assert_eq!(
            missing,
            FileFragment::from_graph(&g, "/r/nope.go", "nope.go", "oid", "go")
        );
        assert!(missing.nodes.is_empty() && missing.edges.is_empty() && missing.modules.is_empty());

        let mut scaffold = Graph::default();
        scaffold.nodes.insert("m".into(), module_node());
        scaffold.nodes.insert("m.sub".into(), module_node());
        scaffold.contains.insert(("m".into(), "m.sub".into()));
        let sidx = FileIndex::build(&scaffold);
        assert_eq!(sidx.node_visits(), 2);
        assert_eq!(sidx.edge_visits(), 1);
        let sfrag = FileFragment::from_index(&sidx, "/r/x.go", "x.go", "oid", "go");
        assert_eq!(
            sfrag,
            FileFragment::from_graph(&scaffold, "/r/x.go", "x.go", "oid", "go")
        );
        assert!(sfrag.nodes.is_empty() && sfrag.edges.is_empty() && sfrag.modules.is_empty());
    }

    /// An Agent node is a *located* node of its definition
    /// file's fact unit — both extraction paths keep the `agent.<file-stem>`
    /// row, whose `kind_str` is `agent` — and a unit that round-trips through
    /// the cache's serde shape projects that row back to `NodeKind::Agent`
    /// with its definition file and line span intact.
    #[test]
    fn agent_node_stays_in_its_file_fact_unit_and_round_trips_the_kind() {
        let path = "/r/.opencode/agents/go-frontend-implementer.md";
        let mut g = Graph::default();
        g.nodes
            .insert("agent..opencode/agents".into(), module_node());
        g.nodes
            .insert(path.into(), located_node(NodeKind::File, path));
        g.contains
            .insert(("agent..opencode/agents".into(), path.into()));
        g.nodes.insert(
            "agent.go-frontend-implementer".into(),
            Node {
                kind: NodeKind::Agent,
                location: Some(Location {
                    path: PathBuf::from(path),
                    start: 0,
                    end: 0,
                    start_line: 1,
                    end_line: 274,
                }),
                code_type: "docs".into(),
                ..Node::default()
            },
        );

        // (a) The unit keeps its Agent node, and the one-pass index agrees with
        // the pre-fix per-graph scan.
        let reference = FileFragment::from_graph(&g, path, "rel.md", "oid", "agent");
        let index = FileIndex::build(&g);
        let indexed = FileFragment::from_index(&index, path, "rel.md", "oid", "agent");
        assert_eq!(indexed, reference);
        let row = indexed
            .nodes
            .iter()
            .find(|n| n.fqn == "agent.go-frontend-implementer")
            .expect("the fact unit keeps its Agent node");
        assert_eq!(row.kind, "agent");
        assert_eq!(kind_str(NodeKind::Agent), "agent");
        assert_eq!(row.code_type, "docs");

        // (b) The stored unit round-trips, and `to_node` restores the Agent
        // kind rather than degrading to the unresolved fallback.
        let stored = serde_json::to_string(&indexed).expect("the unit serializes");
        let reread: FileFragment = serde_json::from_str(&stored).expect("the unit deserializes");
        assert_eq!(reread, indexed);
        let (_, nodes, _) = reread.project("", "");
        let node = nodes
            .iter()
            .find(|(fqn, _)| fqn == "agent.go-frontend-implementer")
            .map(|(_, node)| node)
            .expect("the projected unit carries its Agent node");
        assert_eq!(node.kind, NodeKind::Agent);
        let loc = node.location.as_ref().expect("the Agent node is located");
        assert_eq!(loc.path, PathBuf::from(path));
        assert_eq!((loc.start_line, loc.end_line), (1, 274));
        assert_eq!(node.code_type, "docs");
    }

    /// A namespace-less file's
    /// Language→File containment rides its own fact unit (both extraction
    /// paths agree), the Language root never enters `modules`, and the
    /// Language→Module scaffolding edge rides no file's unit.
    #[test]
    fn language_file_contains_rides_its_file_fragment() {
        let bare = "/r/Program.cs";
        let named = "/r/Lib/Widget.cs";
        let mut g = Graph::default();
        g.nodes.insert(
            "csharp".into(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
        );
        g.nodes.insert("csharp.Lib".into(), module_node());
        g.contains.insert(("csharp".into(), "csharp.Lib".into()));
        g.nodes
            .insert(bare.into(), located_node(NodeKind::File, bare));
        g.nodes.insert(
            "csharp.Program".into(),
            located_node(NodeKind::Struct, bare),
        );
        g.contains.insert(("csharp".into(), bare.into()));
        g.contains.insert((bare.into(), "csharp.Program".into()));
        g.nodes
            .insert(named.into(), located_node(NodeKind::File, named));
        g.nodes.insert(
            "csharp.Lib.Widget".into(),
            located_node(NodeKind::Struct, named),
        );
        g.contains.insert(("csharp.Lib".into(), named.into()));
        g.contains
            .insert((named.into(), "csharp.Lib.Widget".into()));

        let index = FileIndex::build(&g);
        let frag = |abs: &str| {
            let got = FileFragment::from_index(&index, abs, "rel", "oid", "csharp");
            assert_eq!(
                got,
                FileFragment::from_graph(&g, abs, "rel", "oid", "csharp"),
                "index fragment differs for {abs}"
            );
            got
        };
        let b = frag(bare);
        let n = frag(named);

        let has = |f: &FileFragment, from: &str, to: &str| {
            f.edges
                .iter()
                .any(|e| e.kind == "contains" && e.from == from && e.to == to)
        };
        assert!(has(&b, "csharp", bare), "{:?}", b.edges);
        assert!(b.inputs.contains("csharp"), "{:?}", b.inputs);
        assert!(b.modules.is_empty(), "{:?}", b.modules);
        assert_eq!(n.modules, vec!["csharp.Lib".to_string()]);
        for f in [&b, &n] {
            assert!(!has(f, "csharp", "csharp.Lib"), "{:?}", f.edges);
        }
    }

    /// A `uses` edge's properties ride its
    /// fact unit — both extraction paths, the serde round-trip and `project`
    /// keep them; a property-less edge (or a stored edge predating the
    /// field) carries the empty map.
    #[test]
    fn uses_edge_properties_ride_the_fact_unit() {
        use crate::layers::NodeProperties;
        let kind = |k: &str| NodeProperties::from([("kind".to_string(), k.to_string())]);
        let (sql, cob, cpy) = ("/r/p.sql", "/r/A.cob", "/r/lib/STMTS.cpy");
        let mut g = Graph::default();
        for (fqn, k, path) in [
            (sql, NodeKind::File, sql),
            ("sql.db.AddOrder", NodeKind::Function, sql),
            ("sql.db.Orders", NodeKind::Struct, sql),
            ("sql.db.OrderRow", NodeKind::Struct, sql),
            ("sql.db.Plain", NodeKind::Function, sql),
            (cob, NodeKind::File, cob),
            ("cobol.A", NodeKind::Struct, cob),
            (cpy, NodeKind::File, cpy),
        ] {
            g.nodes.insert(fqn.into(), located_node(k, path));
        }
        let props = [
            ("sql.db.AddOrder", "sql.db.Orders", kind("write")),
            ("sql.db.OrderRow", "sql.db.Orders", kind("type")),
            ("cobol.A", cpy, kind("copy")),
            ("sql.db.Plain", "sql.db.Orders", NodeProperties::new()),
        ];
        for (from, to, p) in &props {
            g.uses.insert((from.to_string(), to.to_string()));
            if !p.is_empty() {
                g.edge_properties
                    .insert(("uses", from.to_string(), to.to_string()), p.clone());
            }
        }

        let index = FileIndex::build(&g);
        let units: Vec<FileFragment> = [sql, cob]
            .into_iter()
            .map(|abs| {
                let got = FileFragment::from_index(&index, abs, "rel", "oid", "sql");
                assert_eq!(got, FileFragment::from_graph(&g, abs, "rel", "oid", "sql"));
                let reread: FileFragment =
                    serde_json::from_str(&serde_json::to_string(&got).expect("serializes"))
                        .expect("deserializes");
                assert_eq!(reread, got);
                got
            })
            .collect();
        for (from, to, p) in &props {
            let carried = |edges: &[FragEdge]| {
                edges
                    .iter()
                    .find(|e| e.kind == "uses" && e.from == *from && e.to == *to)
                    .map(|e| e.properties.clone())
            };
            let unit = units
                .iter()
                .find(|u| carried(&u.edges).is_some())
                .unwrap_or_else(|| panic!("no unit carries {from} -> {to}"));
            assert_eq!(carried(&unit.edges).as_ref(), Some(p), "{from} -> {to}");
            let (_, _, projected) = unit.project("", "");
            assert_eq!(
                carried(&projected).as_ref(),
                Some(p),
                "projected {from} -> {to}"
            );
        }

        // A stored-unit edge predating the `properties` field reads as empty.
        let legacy: FragEdge =
            serde_json::from_str(r#"{"kind":"uses","from":"a","to":"b","target_type":""}"#)
                .expect("a legacy edge deserializes");
        assert!(legacy.properties.is_empty());
    }

    /// A mixed file-bearing and
    /// intermediate hierarchy records its `Language` root and a
    /// `Language -> Module` edge for **every** module — the intermediate one
    /// included, though no file of its own anchors it — and a file-rooted
    /// language (files carried directly by its root, no `Module` at all)
    /// records a root-only entry.
    #[test]
    fn module_scaffolding_records_a_language_root_for_every_module() {
        let (root, mid, leaf) = ("godemo", "godemo/mid", "godemo/mid/leaf");
        let (a, b) = ("/x/go/a.go", "/x/go/mid/leaf/b.go");
        let mut g = Graph::default();
        g.nodes.insert(
            "go".into(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
        );
        for m in [root, mid, leaf] {
            g.nodes.insert(m.into(), module_node());
        }
        g.nodes.insert(a.into(), located_node(NodeKind::File, a));
        g.nodes.insert(b.into(), located_node(NodeKind::File, b));
        g.contains.insert((root.into(), mid.into()));
        g.contains.insert((mid.into(), leaf.into()));
        g.contains.insert((root.into(), a.into()));
        g.contains.insert((leaf.into(), b.into()));
        // A file-rooted language: its root carries the file, with no Module.
        g.nodes.insert(
            "csharp".into(),
            Node {
                kind: NodeKind::Language,
                ..Node::default()
            },
        );
        g.nodes.insert(
            "/x/csharp/Program.cs".into(),
            located_node(NodeKind::File, "/x/csharp/Program.cs"),
        );
        g.contains
            .insert(("csharp".into(), "/x/csharp/Program.cs".into()));

        let by_lang = ModuleScaffolding::extract(&g, Path::new("/x"));

        let go = &by_lang["go"];
        assert_eq!(go.languages, vec!["go".to_string()]);
        assert_eq!(
            go.modules,
            vec![root.to_string(), mid.to_string(), leaf.to_string()]
        );
        assert_eq!(
            go.language_edges,
            vec![
                ("go".to_string(), root.to_string()),
                ("go".to_string(), mid.to_string()),
                ("go".to_string(), leaf.to_string()),
            ]
        );
        // The file-rooted language has no component to walk: root only.
        let csharp = &by_lang["csharp"];
        assert_eq!(csharp.languages, vec!["csharp".to_string()]);
        assert!(csharp.modules.is_empty(), "{csharp:?}");
        assert!(csharp.language_edges.is_empty(), "{csharp:?}");
    }

    /// The toolchain cache root is the
    /// checkout's own `apg/.trans/cache`, resolved from the apg root alone —
    /// two distinct checkouts therefore resolve two distinct roots, and no
    /// part of the path comes from the git common dir.
    #[test]
    fn toolchain_cache_root_is_the_checkout_apg_trans_cache() {
        let checkout = cache_root(Path::new("/checkout/apg"));
        assert_eq!(checkout, Path::new("/checkout/apg/.trans/cache"));
        // A trailing separator on the apg root changes nothing.
        assert_eq!(cache_root(Path::new("/checkout/apg/")), checkout);
        // A different checkout yields a different root.
        let other = cache_root(Path::new("/other-checkout/apg"));
        assert_eq!(other, Path::new("/other-checkout/apg/.trans/cache"));
        assert_ne!(checkout, other);
        // The root is checkout-local: no git common dir, no fact-store root.
        assert!(!checkout.to_string_lossy().contains(".git"));
        assert!(!checkout.to_string_lossy().contains("facts"));
    }

    /// Each language's directory is a direct
    /// child of the cache root — `<root>/<language>`, with no cache-key or
    /// version segment — so the Go, Java and TypeScript caches sit side by
    /// side under one checkout-local root.
    #[test]
    fn toolchain_language_dir_is_a_direct_child_with_no_cache_key() {
        let root = cache_root(Path::new("/checkout/apg"));
        for language in ["go", "java", "ts"] {
            let dir = language_dir(&root, language);
            assert_eq!(dir, root.join(language));
            assert!(dir.starts_with(&root));
            // Exactly one segment below the root: no cache-key segment.
            assert_eq!(dir.components().count(), root.components().count() + 1);
        }
        assert_eq!(
            language_dir(&root, "go"),
            Path::new("/checkout/apg/.trans/cache/go")
        );
        assert_eq!(
            language_dir(&root, "java").join("surface.tsv"),
            Path::new("/checkout/apg/.trans/cache/java/surface.tsv")
        );
        assert_eq!(
            language_dir(&root, "ts").join("tsconfig.tsbuildinfo"),
            Path::new("/checkout/apg/.trans/cache/ts/tsconfig.tsbuildinfo")
        );
    }

    /// The grace window is inclusive at its
    /// boundary (`now - at == grace` is still live, one second more is not),
    /// a brand-new intent is live, and an `at` later than the clock (worktree
    /// clock skew) counts as unexpired rather than as an ancient intent.
    #[test]
    fn intent_grace_cutoff_is_inclusive_and_clock_skew_is_live() {
        assert_eq!(INTENT_GRACE_SECS, 15 * 60);
        let grace = INTENT_GRACE_SECS;
        let at = 1_000_000;
        // Zero elapsed age: a brand-new intent is live.
        assert!(intent_live(at, at, grace));
        // The boundary is included; one second past it expires.
        assert!(intent_live(at, at + grace, grace));
        assert!(!intent_live(at, at + grace + 1, grace));
        // A timestamp ahead of the clock is skew, not age: saturating
        // subtraction keeps it inside the window.
        assert!(intent_live(at, at - 1, grace));
        assert!(intent_live(u64::MAX, 0, grace));
        // A zero window admits only the same instant (and the future).
        assert!(intent_live(at, at, 0));
        assert!(!intent_live(at, at + 1, 0));
    }

    /// A live manifest reaches the unit whose
    /// `(rel, oid)` it records, and that unit roots its body. Every other unit
    /// is collected whatever its body does — a manifest entry for the same path
    /// with a different OID reaches nothing.
    #[test]
    fn manifest_roots_its_unit_and_body_while_unreached_rows_are_collected() {
        let (a_key, a_row) = unit("src/a.go", "oid-a", 1, "/wt");
        let (b_key, b_row) = unit("src/b.go", "oid-b", 2, "/wt");
        let view = View {
            bodies: vec![body_id(1), body_id(2)],
            units: vec![(a_key, a_row), (b_key.clone(), b_row)],
            scaffolding: vec![],
            manifests: vec![manifest("src/a.go", "oid-a"), manifest("src/b.go", "stale")],
            intent_roots: BTreeSet::new(),
        };
        assert_eq!(
            collectable(&view),
            Collection {
                bodies: vec![body_id(2)],
                units: vec![b_key],
                scaffolding: vec![],
            }
        );
    }

    /// Live module scaffolding is global, not per worktree: a row some live
    /// worktree's observed file set addresses roots the body it references, so no
    /// scaffolding row is collected while it is still advertised.
    #[test]
    fn scaffolding_roots_its_body_and_no_scaffolding_row_is_collected() {
        let files = manifest("src/live.go", "oid-live");
        let view = View {
            bodies: vec![body_id(1), body_id(2)],
            units: vec![],
            scaffolding: vec![scaffolding("go", &files, 1)],
            manifests: vec![files],
            intent_roots: BTreeSet::new(),
        };
        assert_eq!(
            collectable(&view),
            Collection {
                bodies: vec![body_id(2)],
                units: vec![],
                scaffolding: vec![],
            }
        );
    }

    /// A superseded scaffolding row — one no live worktree's observed file set
    /// addresses — is collected even when the body it references survives under
    /// a live row: the live worktree's record is kept, and the shared body is
    /// not collected.
    #[test]
    fn superseded_scaffolding_row_is_collected_while_a_live_record_is_kept() {
        let live_files = manifest("src/live.go", "oid-live");
        let stale_files = manifest("src/stale.go", "oid-stale");
        let (live_key, live_body) = scaffolding("go", &live_files, 1);
        let (stale_key, stale_body) = scaffolding("go", &stale_files, 1);
        let view = View {
            bodies: vec![body_id(1)],
            units: vec![],
            // Both rows reference the same body, so collecting the stale row
            // must not collect the body the live row still reaches.
            scaffolding: vec![(live_key, live_body), (stale_key.clone(), stale_body)],
            manifests: vec![live_files],
            intent_roots: BTreeSet::new(),
        };
        assert_eq!(
            collectable(&view),
            Collection {
                bodies: vec![],
                units: vec![],
                scaffolding: vec![stale_key],
            }
        );
    }

    /// A body shared on content can survive
    /// under another root while the unit row that recorded it is collected —
    /// that row still cannot be reused, so it is deleted with no dangling body.
    #[test]
    fn unreached_unit_is_collected_even_when_its_body_survives() {
        let (key, row) = unit("src/a.go", "oid-a", 1, "/wt");
        let files = manifest("src/other.go", "oid-other");
        let view = View {
            bodies: vec![body_id(1)],
            units: vec![(key.clone(), row)],
            scaffolding: vec![scaffolding("go", &files, 1)],
            manifests: vec![files],
            intent_roots: BTreeSet::new(),
        };
        let collection = collectable(&view);
        assert!(collection.bodies.is_empty());
        assert_eq!(collection.units, vec![key]);
        assert!(collection.scaffolding.is_empty());
    }

    /// An unexpired intent roots only the
    /// units whose recorded `writer_root` is that worktree's checkout root —
    /// the store knows the writing root per unit, never per body.
    #[test]
    fn unexpired_intent_roots_the_units_its_worktree_wrote() {
        let (mine, mine_row) = unit("src/a.go", "oid-a", 1, "/wt-a");
        let (theirs, theirs_row) = unit("src/b.go", "oid-b", 2, "/wt-b");
        let view = View {
            bodies: vec![body_id(1), body_id(2)],
            units: vec![(mine, mine_row), (theirs.clone(), theirs_row)],
            scaffolding: vec![],
            manifests: vec![],
            intent_roots: BTreeSet::from(["/wt-a".to_string()]),
        };
        assert_eq!(
            collectable(&view),
            Collection {
                bodies: vec![body_id(2)],
                units: vec![theirs],
                scaffolding: vec![],
            }
        );
    }

    /// The two degenerate views collect
    /// nothing — an empty store, and one where every stored row is reached.
    #[test]
    fn empty_and_fully_reached_views_collect_nothing() {
        let empty = collectable(&View::default());
        assert!(empty.is_empty());
        assert_eq!(empty, Collection::default());

        let (key, row) = unit("src/a.go", "oid-a", 1, "/wt");
        let files = manifest("src/a.go", "oid-a");
        let all_reached = View {
            bodies: vec![body_id(1)],
            units: vec![(key, row)],
            scaffolding: vec![scaffolding("go", &files, 1)],
            manifests: vec![files],
            intent_roots: BTreeSet::new(),
        };
        let collection = collectable(&all_reached);
        assert!(collection.is_empty(), "{collection:?}");
    }

    /// Wholesale replacement names only the replaced language: its outcome
    /// drops only that language's superseded entries (and reads nothing from
    /// any other language's stored set), leaving every other language's stored
    /// fact set untouched — whether the other language's set differs or the
    /// replaced language has no stored set at all.
    #[test]
    fn wholesale_replacement_spares_other_language_fact_sets_table() {
        let entries = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(path, oid)| ((*path).to_string(), (*oid).to_string()))
                .collect()
        };
        let scaffolding = |lang: &str, module: &str| ModuleScaffolding {
            modules: vec![module.to_string()],
            edges: vec![],
            languages: vec![lang.to_string()],
            language_edges: vec![(lang.to_string(), module.to_string())],
            files: BTreeMap::new(),
        };
        let stored_rust = LanguageFactSet {
            lang: "rust".into(),
            units: entries(&[("src/a.rs", "old-a"), ("src/b.rs", "old-b")]),
            scaffolding: Some(scaffolding("rust", "rust.apg")),
            refs: entries(&[("src/a.rs", "old-a"), ("src/b.rs", "old-b")]),
        };
        let stored_py = LanguageFactSet {
            lang: "py".into(),
            units: entries(&[("pkg/m.py", "py-m")]),
            scaffolding: Some(scaffolding("py", "py.pkg")),
            refs: entries(&[("pkg/m.py", "py-m")]),
        };
        let emitted_rust = LanguageFactSet {
            lang: "rust".into(),
            units: entries(&[("src/a.rs", "new-a")]),
            scaffolding: Some(scaffolding("rust", "rust.apg.extra")),
            refs: entries(&[("src/a.rs", "new-a")]),
        };
        let make_view = |other_py: &LanguageFactSet| FactSetView {
            fact_sets: BTreeMap::from([
                ("rust".to_string(), stored_rust.clone()),
                ("py".to_string(), other_py.clone()),
            ]),
            observed: BTreeMap::from([
                ("rust".to_string(), entries(&[("src/a.rs", "new-a")])),
                ("py".to_string(), entries(&[("pkg/m.py", "py-m")])),
            ]),
        };

        let view = make_view(&stored_py);
        let replacement = fact_set_replacement_decision("rust", &emitted_rust, &view);

        assert_eq!(replacement.lang, "rust");
        assert_eq!(replacement.fact_set, emitted_rust);
        assert_eq!(
            replacement.dropped_units,
            entries(&[("src/a.rs", "old-a"), ("src/b.rs", "old-b")])
        );
        assert_eq!(
            replacement.dropped_refs,
            entries(&[("src/a.rs", "old-a"), ("src/b.rs", "old-b")])
        );
        assert!(replacement.dropped_scaffolding);
        assert!(!replacement.dropped_units.contains_key("pkg/m.py"));
        assert!(!replacement.dropped_refs.contains_key("pkg/m.py"));

        // The decision reads no other language's stored set: a different `py`
        // set yields the same outcome, and `py`'s stored set stays untouched.
        assert_eq!(view.fact_sets.get("py"), Some(&stored_py));
        let mut other_py = stored_py.clone();
        other_py.units = entries(&[("pkg/other.py", "other")]);
        assert_eq!(
            fact_set_replacement_decision("rust", &emitted_rust, &make_view(&other_py)),
            replacement
        );

        // A language with no stored set is replaced with nothing dropped, still
        // sparing the other language's stored set.
        let mut absent_view = view.clone();
        absent_view.fact_sets.remove("rust");
        let fresh = fact_set_replacement_decision("rust", &emitted_rust, &absent_view);
        assert_eq!(
            fresh,
            FactSetReplacement {
                lang: "rust".into(),
                fact_set: emitted_rust.clone(),
                ..FactSetReplacement::default()
            }
        );
        assert_eq!(absent_view.fact_sets.get("py"), Some(&stored_py));
    }

    /// A scanner run for language L drops L's superseded fact entries: stored
    /// units and refs whose path is absent from the emitted set or whose blob
    /// OID differs from the emitted one, and a stored module scaffolding that
    /// is absent from or differs from the emitted set. The replacement's
    /// dropped sets are exactly those superseded stored entries, and the
    /// resulting stored fact set equals the emitted one.
    #[test]
    fn superseded_fact_entries_are_dropped_table() {
        struct Case<'a> {
            name: &'a str,
            stored_units: &'a [(&'a str, &'a str)],
            stored_refs: &'a [(&'a str, &'a str)],
            stored_scaffolding: Option<&'a str>,
            emitted_units: &'a [(&'a str, &'a str)],
            emitted_refs: &'a [(&'a str, &'a str)],
            emitted_scaffolding: Option<&'a str>,
            dropped_units: &'a [(&'a str, &'a str)],
            dropped_refs: &'a [(&'a str, &'a str)],
            dropped_scaffolding: bool,
        }
        let entries = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(path, oid)| ((*path).to_string(), (*oid).to_string()))
                .collect()
        };
        let scaffolding = |module: &str| ModuleScaffolding {
            modules: vec![module.to_string()],
            edges: vec![],
            languages: vec!["rust".to_string()],
            language_edges: vec![("rust".to_string(), module.to_string())],
            files: BTreeMap::new(),
        };
        let cases = [
            Case {
                name: "unchanged entries are not dropped",
                stored_units: &[("src/a.rs", "oid-a")],
                stored_refs: &[("src/a.rs", "oid-a")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[("src/a.rs", "oid-a")],
                emitted_refs: &[("src/a.rs", "oid-a")],
                emitted_scaffolding: Some("rust.apg"),
                dropped_units: &[],
                dropped_refs: &[],
                dropped_scaffolding: false,
            },
            Case {
                name: "changed OID drops the superseded unit and ref",
                stored_units: &[("src/a.rs", "old-a")],
                stored_refs: &[("src/a.rs", "old-a")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[("src/a.rs", "new-a")],
                emitted_refs: &[("src/a.rs", "new-a")],
                emitted_scaffolding: Some("rust.apg"),
                dropped_units: &[("src/a.rs", "old-a")],
                dropped_refs: &[("src/a.rs", "old-a")],
                dropped_scaffolding: false,
            },
            Case {
                name: "removed path is dropped",
                stored_units: &[("src/a.rs", "oid-a"), ("src/b.rs", "oid-b")],
                stored_refs: &[("src/a.rs", "oid-a"), ("src/b.rs", "oid-b")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[("src/a.rs", "oid-a")],
                emitted_refs: &[("src/a.rs", "oid-a")],
                emitted_scaffolding: Some("rust.apg"),
                dropped_units: &[("src/b.rs", "oid-b")],
                dropped_refs: &[("src/b.rs", "oid-b")],
                dropped_scaffolding: false,
            },
            Case {
                name: "added path is not dropped",
                stored_units: &[("src/a.rs", "oid-a")],
                stored_refs: &[("src/a.rs", "oid-a")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[("src/a.rs", "oid-a"), ("src/c.rs", "oid-c")],
                emitted_refs: &[("src/a.rs", "oid-a"), ("src/c.rs", "oid-c")],
                emitted_scaffolding: Some("rust.apg"),
                dropped_units: &[],
                dropped_refs: &[],
                dropped_scaffolding: false,
            },
            Case {
                name: "changed OID, removed path and added path together",
                stored_units: &[("src/a.rs", "old-a"), ("src/b.rs", "old-b")],
                stored_refs: &[("src/a.rs", "old-a"), ("src/b.rs", "old-b")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[("src/a.rs", "new-a"), ("src/c.rs", "new-c")],
                emitted_refs: &[("src/a.rs", "new-a"), ("src/c.rs", "new-c")],
                emitted_scaffolding: Some("rust.apg"),
                dropped_units: &[("src/a.rs", "old-a"), ("src/b.rs", "old-b")],
                dropped_refs: &[("src/a.rs", "old-a"), ("src/b.rs", "old-b")],
                dropped_scaffolding: false,
            },
            Case {
                name: "refs are dropped independently of units",
                stored_units: &[("src/a.rs", "old-a")],
                stored_refs: &[("src/a.rs", "old-a"), ("src/b.rs", "old-b")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[("src/a.rs", "new-a")],
                emitted_refs: &[("src/a.rs", "new-a")],
                emitted_scaffolding: Some("rust.apg"),
                dropped_units: &[("src/a.rs", "old-a")],
                dropped_refs: &[("src/a.rs", "old-a"), ("src/b.rs", "old-b")],
                dropped_scaffolding: false,
            },
            Case {
                name: "superseded scaffolding is dropped",
                stored_units: &[("src/a.rs", "oid-a")],
                stored_refs: &[("src/a.rs", "oid-a")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[("src/a.rs", "oid-a")],
                emitted_refs: &[("src/a.rs", "oid-a")],
                emitted_scaffolding: Some("rust.apg.extra"),
                dropped_units: &[],
                dropped_refs: &[],
                dropped_scaffolding: true,
            },
            Case {
                name: "absent stored scaffolding is not dropped",
                stored_units: &[("src/a.rs", "oid-a")],
                stored_refs: &[("src/a.rs", "oid-a")],
                stored_scaffolding: None,
                emitted_units: &[("src/a.rs", "oid-a")],
                emitted_refs: &[("src/a.rs", "oid-a")],
                emitted_scaffolding: Some("rust.apg"),
                dropped_units: &[],
                dropped_refs: &[],
                dropped_scaffolding: false,
            },
            Case {
                name: "emitted set without scaffolding drops stored scaffolding",
                stored_units: &[("src/a.rs", "oid-a")],
                stored_refs: &[("src/a.rs", "oid-a")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[("src/a.rs", "oid-a")],
                emitted_refs: &[("src/a.rs", "oid-a")],
                emitted_scaffolding: None,
                dropped_units: &[],
                dropped_refs: &[],
                dropped_scaffolding: true,
            },
            Case {
                name: "removed all entries drops every stored unit and ref",
                stored_units: &[("src/a.rs", "oid-a"), ("src/b.rs", "oid-b")],
                stored_refs: &[("src/a.rs", "oid-a"), ("src/b.rs", "oid-b")],
                stored_scaffolding: Some("rust.apg"),
                emitted_units: &[],
                emitted_refs: &[],
                emitted_scaffolding: Some("rust.apg"),
                dropped_units: &[("src/a.rs", "oid-a"), ("src/b.rs", "oid-b")],
                dropped_refs: &[("src/a.rs", "oid-a"), ("src/b.rs", "oid-b")],
                dropped_scaffolding: false,
            },
        ];

        for case in &cases {
            let stored = LanguageFactSet {
                lang: "rust".into(),
                units: entries(case.stored_units),
                scaffolding: case.stored_scaffolding.map(scaffolding),
                refs: entries(case.stored_refs),
            };
            let emitted = LanguageFactSet {
                lang: "rust".into(),
                units: entries(case.emitted_units),
                scaffolding: case.emitted_scaffolding.map(scaffolding),
                refs: entries(case.emitted_refs),
            };
            let view = FactSetView {
                fact_sets: BTreeMap::from([("rust".to_string(), stored)]),
                observed: BTreeMap::from([("rust".to_string(), emitted.units.clone())]),
            };

            let replacement = fact_set_replacement_decision("rust", &emitted, &view);

            assert_eq!(replacement.lang, "rust", "{}", case.name);
            assert_eq!(
                replacement.dropped_units,
                entries(case.dropped_units),
                "{}",
                case.name
            );
            assert_eq!(
                replacement.dropped_refs,
                entries(case.dropped_refs),
                "{}",
                case.name
            );
            assert_eq!(
                replacement.dropped_scaffolding, case.dropped_scaffolding,
                "{}",
                case.name
            );
            assert_eq!(
                replacement.fact_set, emitted,
                "resulting stored fact set equals the emitted set: {}",
                case.name
            );
        }
    }

    /// Language fact-set completeness is judged at language granularity: a
    /// language's stored fact set is complete only as a whole against its
    /// observed files and module scaffolding — an absent set, a missing, extra
    /// or stale unit or ref, or a missing or foreign-language scaffolding all
    /// read incomplete, while the exactly matching whole set reads complete.
    #[test]
    fn language_fact_set_completeness_is_per_language_table() {
        let entries = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(path, oid)| ((*path).to_string(), (*oid).to_string()))
                .collect()
        };
        let scaffolding = |lang: &str, module: &str| ModuleScaffolding {
            modules: vec![module.to_string()],
            edges: vec![],
            languages: vec![lang.to_string()],
            language_edges: vec![(lang.to_string(), module.to_string())],
            files: BTreeMap::new(),
        };
        let observed = entries(&[("src/a.rs", "oid-a"), ("src/b.rs", "oid-b")]);
        let complete = LanguageFactSet {
            lang: "rust".into(),
            units: observed.clone(),
            scaffolding: Some(scaffolding("rust", "rust.apg")),
            refs: observed.clone(),
        };
        assert!(
            language_fact_set_complete("rust", Some(&complete), &observed),
            "the exactly matching whole set is complete"
        );

        let cases = vec![
            ("absent set is incomplete", None, false),
            (
                "missing unit is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.units.remove("src/b.rs");
                    set
                }),
                false,
            ),
            (
                "missing ref is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.refs.remove("src/b.rs");
                    set
                }),
                false,
            ),
            (
                "extra unit is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.units.insert("src/c.rs".into(), "oid-c".into());
                    set
                }),
                false,
            ),
            (
                "extra ref is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.refs.insert("src/c.rs".into(), "oid-c".into());
                    set
                }),
                false,
            ),
            (
                "stale unit OID is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.units.insert("src/a.rs".into(), "old-a".into());
                    set
                }),
                false,
            ),
            (
                "stale ref OID is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.refs.insert("src/a.rs".into(), "old-a".into());
                    set
                }),
                false,
            ),
            (
                "missing scaffolding is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.scaffolding = None;
                    set
                }),
                false,
            ),
            (
                "empty-language scaffolding is incomplete",
                Some({
                    let mut set = complete.clone();
                    if let Some(scaffolding) = set.scaffolding.as_mut() {
                        scaffolding.languages.clear();
                        scaffolding.language_edges.clear();
                    }
                    set
                }),
                false,
            ),
            (
                "foreign-language scaffolding is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.scaffolding = Some(scaffolding("py", "rust.apg"));
                    set
                }),
                false,
            ),
            (
                "foreign-module scaffolding is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.scaffolding = Some(scaffolding("rust", "py.pkg"));
                    set
                }),
                false,
            ),
            (
                "foreign language edge is incomplete",
                Some({
                    let mut set = complete.clone();
                    if let Some(scaffolding) = set.scaffolding.as_mut() {
                        scaffolding.language_edges = vec![("rust".into(), "py.pkg".into())];
                    }
                    set
                }),
                false,
            ),
            (
                "set for another language is incomplete",
                Some({
                    let mut set = complete.clone();
                    set.lang = "py".into();
                    set
                }),
                false,
            ),
        ];

        for (name, fact_set, expected) in &cases {
            assert_eq!(
                language_fact_set_complete("rust", fact_set.as_ref(), &observed),
                *expected,
                "{name}"
            );
        }
    }

    /// Prepare targets every language whose stored fact set is absent or
    /// incomplete and reuses every language whose stored fact set is complete:
    /// a language is targeted when it has no stored set or its set is partial
    /// (missing unit or ref, missing, foreign or mislabelled scaffolding),
    /// stale (a differing unit or ref OID) or superseded (an extra stored
    /// entry), while a complete language is omitted from the target set.
    #[test]
    fn prepare_targets_a_language_without_a_complete_fact_set_table() {
        let entries = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(path, oid)| ((*path).to_string(), (*oid).to_string()))
                .collect()
        };
        let scaffolding = |lang: &str, module: &str| ModuleScaffolding {
            modules: vec![module.to_string()],
            edges: vec![],
            languages: vec![lang.to_string()],
            language_edges: vec![(lang.to_string(), module.to_string())],
            files: BTreeMap::new(),
        };
        let complete = |lang: &str, file: &str, oid: &str, module: &str| {
            let entries = entries(&[(file, oid)]);
            LanguageFactSet {
                lang: lang.into(),
                units: entries.clone(),
                scaffolding: Some(scaffolding(lang, module)),
                refs: entries,
            }
        };
        let languages = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| (*name).to_string()).collect()
        };

        let rust_observed = entries(&[("src/a.rs", "oid-a")]);
        let py_observed = entries(&[("pkg/m.py", "py-m")]);
        let complete_view = FactSetView {
            fact_sets: BTreeMap::from([
                (
                    "rust".to_string(),
                    complete("rust", "src/a.rs", "oid-a", "rust.apg"),
                ),
                (
                    "py".to_string(),
                    complete("py", "pkg/m.py", "py-m", "py.pkg"),
                ),
            ]),
            observed: BTreeMap::from([
                ("rust".to_string(), rust_observed),
                ("py".to_string(), py_observed),
            ]),
        };

        let cases: Vec<(&str, FactSetView, BTreeSet<String>)> = vec![
            (
                "complete sets for every language are reused, nothing targeted",
                complete_view.clone(),
                languages(&[]),
            ),
            (
                "empty view targets nothing",
                FactSetView::default(),
                languages(&[]),
            ),
            (
                "absent stored fact set is targeted while complete languages are reused",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets.remove("rust");
                    view
                },
                languages(&["rust"]),
            ),
            (
                "languages observed with no stored set are targeted",
                FactSetView {
                    fact_sets: BTreeMap::new(),
                    observed: complete_view.observed.clone(),
                },
                languages(&["rust", "py"]),
            ),
            (
                "missing stored unit is targeted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets
                        .get_mut("rust")
                        .unwrap()
                        .units
                        .remove("src/a.rs");
                    view
                },
                languages(&["rust"]),
            ),
            (
                "missing stored ref is targeted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets
                        .get_mut("rust")
                        .unwrap()
                        .refs
                        .remove("src/a.rs");
                    view
                },
                languages(&["rust"]),
            ),
            (
                "stale stored unit OID is targeted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets
                        .get_mut("rust")
                        .unwrap()
                        .units
                        .insert("src/a.rs".into(), "old-a".into());
                    view
                },
                languages(&["rust"]),
            ),
            (
                "stale stored ref OID is targeted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets
                        .get_mut("rust")
                        .unwrap()
                        .refs
                        .insert("src/a.rs".into(), "old-a".into());
                    view
                },
                languages(&["rust"]),
            ),
            (
                "extra stored unit is targeted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets
                        .get_mut("rust")
                        .unwrap()
                        .units
                        .insert("src/extra.rs".into(), "oid-extra".into());
                    view
                },
                languages(&["rust"]),
            ),
            (
                "missing scaffolding is targeted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets.get_mut("rust").unwrap().scaffolding = None;
                    view
                },
                languages(&["rust"]),
            ),
            (
                "foreign-language scaffolding is targeted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets.get_mut("rust").unwrap().scaffolding =
                        Some(scaffolding("py", "rust.apg"));
                    view
                },
                languages(&["rust"]),
            ),
            (
                "set labelled for another language is targeted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets.get_mut("rust").unwrap().lang = "py".into();
                    view
                },
                languages(&["rust"]),
            ),
            (
                "stored set with no observed files is targeted",
                {
                    let mut view = complete_view.clone();
                    view.observed.remove("rust");
                    view
                },
                languages(&["rust"]),
            ),
            (
                "every incomplete language is targeted and complete ones omitted",
                {
                    let mut view = complete_view.clone();
                    view.fact_sets.remove("py");
                    view.observed
                        .insert("go".to_string(), entries(&[("main.go", "go-main")]));
                    view
                },
                languages(&["py", "go"]),
            ),
        ];

        for (name, view, expected) in &cases {
            assert_eq!(&target_languages(view), expected, "{name}");
        }
    }
}

mod int {
    use super::*;

    /// The decision tables compose over one injected fact-set view: a complete
    /// language is reused, an incomplete and an absent language are targeted,
    /// and each targeted language's wholesale replacement drops exactly its own
    /// superseded entries, spares the complete language's set, and yields a set
    /// the completeness judgement then reads complete — so a re-run of
    /// `target_languages` over the replaced view reuses every language.
    #[test]
    fn fact_set_decision_tables_over_injected_view() {
        let entries = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(path, oid)| ((*path).to_string(), (*oid).to_string()))
                .collect()
        };
        let scaffolding = |lang: &str, module: &str| ModuleScaffolding {
            modules: vec![module.to_string()],
            edges: vec![],
            languages: vec![lang.to_string()],
            language_edges: vec![(lang.to_string(), module.to_string())],
            files: BTreeMap::new(),
        };
        let languages = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| (*name).to_string()).collect()
        };

        let rust_observed = entries(&[("src/a.rs", "oid-a"), ("src/b.rs", "oid-b")]);
        let py_observed = entries(&[("pkg/m.py", "new-m"), ("pkg/n.py", "new-n")]);
        let go_observed = entries(&[("main.go", "go-main")]);

        let complete_rust = LanguageFactSet {
            lang: "rust".into(),
            units: rust_observed.clone(),
            scaffolding: Some(scaffolding("rust", "rust.apg")),
            refs: rust_observed.clone(),
        };
        let stale_py = LanguageFactSet {
            lang: "py".into(),
            units: entries(&[("pkg/m.py", "old-m"), ("pkg/old.py", "old-oid")]),
            scaffolding: Some(scaffolding("py", "py.pkg.old")),
            refs: entries(&[("pkg/m.py", "old-m"), ("pkg/old.py", "old-oid")]),
        };

        let view = FactSetView {
            fact_sets: BTreeMap::from([
                ("rust".to_string(), complete_rust.clone()),
                ("py".to_string(), stale_py.clone()),
            ]),
            observed: BTreeMap::from([
                ("rust".to_string(), rust_observed.clone()),
                ("py".to_string(), py_observed.clone()),
                ("go".to_string(), go_observed.clone()),
            ]),
        };

        // The completeness judgement is what the target selection reads: the
        // complete `rust` set is omitted, the stale `py` set and the absent `go`
        // set are targeted.
        assert!(language_fact_set_complete(
            "rust",
            view.fact_sets.get("rust"),
            &rust_observed
        ));
        assert!(!language_fact_set_complete(
            "py",
            view.fact_sets.get("py"),
            &py_observed
        ));
        assert!(!language_fact_set_complete(
            "go",
            view.fact_sets.get("go"),
            &go_observed
        ));
        let targets = target_languages(&view);
        assert_eq!(targets, languages(&["py", "go"]));

        // Each targeted language is replaced wholesale from its emitted set,
        // derived from what the scan observed for that language.
        let emitted =
            |lang: &str, observed: &BTreeMap<String, String>, module: &str| LanguageFactSet {
                lang: lang.into(),
                units: observed.clone(),
                scaffolding: Some(scaffolding(lang, module)),
                refs: observed.clone(),
            };
        let py_emitted = emitted("py", &py_observed, "py.pkg");
        let go_emitted = emitted("go", &go_observed, "go.main");

        let py_replacement = fact_set_replacement_decision("py", &py_emitted, &view);
        assert_eq!(py_replacement.lang, "py");
        assert_eq!(py_replacement.fact_set, py_emitted);
        assert_eq!(
            py_replacement.dropped_units,
            entries(&[("pkg/m.py", "old-m"), ("pkg/old.py", "old-oid")])
        );
        assert_eq!(
            py_replacement.dropped_refs,
            entries(&[("pkg/m.py", "old-m"), ("pkg/old.py", "old-oid")])
        );
        assert!(py_replacement.dropped_scaffolding);
        assert!(!py_replacement.dropped_units.contains_key("src/a.rs"));
        assert!(!py_replacement.dropped_refs.contains_key("src/a.rs"));

        let go_replacement = fact_set_replacement_decision("go", &go_emitted, &view);
        assert_eq!(
            go_replacement,
            FactSetReplacement {
                lang: "go".into(),
                fact_set: go_emitted.clone(),
                ..FactSetReplacement::default()
            }
        );

        // Replacing the targeted languages spares the complete language's
        // stored set, and every language's replacement reads complete against
        // its observed files — so the next target selection reuses them all.
        let mut replaced = view.clone();
        replaced
            .fact_sets
            .insert("py".into(), py_replacement.fact_set.clone());
        replaced
            .fact_sets
            .insert("go".into(), go_replacement.fact_set.clone());
        assert_eq!(replaced.fact_sets.get("rust"), Some(&complete_rust));
        for (lang, observed) in &replaced.observed {
            assert!(
                language_fact_set_complete(lang, replaced.fact_sets.get(lang), observed),
                "{lang} reads complete after its replacement"
            );
        }
        assert_eq!(target_languages(&replaced), languages(&[]));
    }
}
