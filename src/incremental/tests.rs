use super::*;
use crate::graph::NodeKind;
use crate::impact::{OverloadIndex, Signature, dep_index_rel};
use crate::testutil::located;
use std::collections::BTreeSet;

/// One persisted exported function signature — the shape
/// `impact::signatures_of_graph` writes into a `SignatureMap`.
fn persisted_sig(fqn: &str, parent: &str) -> Signature {
    Signature {
        kind: "function".to_string(),
        fqn: fqn.to_string(),
        params: Vec::new(),
        parent: parent.to_string(),
    }
}

mod unit {
    use super::*;

    #[test]
    fn language_of_maps_extensions() {
        assert_eq!(language_of("a.go"), "go");
        assert_eq!(language_of("A.java"), "java");
        assert_eq!(language_of("x.rs"), "rust");
        assert_eq!(language_of("x.tsx"), "ts");
        assert_eq!(language_of("x.cs"), "csharp");
        // Every C#-frontend-claimed extension lands in the csharp target set.
        assert_eq!(language_of("x.csx"), "csharp");
        assert_eq!(language_of("Views/Index.cshtml"), "csharp");
        assert_eq!(language_of("Pages/App.razor"), "csharp");
        // ...in any letter case, like the frontend's `DiscoverFiles`.
        assert_eq!(language_of("Views/Home.CSHTML"), "csharp");
        assert_eq!(language_of("x.CS"), "csharp");
        assert_eq!(language_of("x.Csx"), "csharp");
        assert_eq!(language_of("Pages/App.Razor"), "csharp");
        // `.py`/`.pyi` classify under the scan-side id `py` (phase-08
        // task-23), so the win-B target filter matches them.
        assert_eq!(language_of("x.py"), "py");
        assert_eq!(language_of("x.pyi"), "py");
        assert_eq!(language_of("x.cpp"), "cpp");
        // Every extension `cpplib.is_cpp_ext` accepts classifies as cpp, so a
        // changed header/impl lands in the C++ target list (feedback-99).
        assert_eq!(language_of("x.cc"), "cpp");
        assert_eq!(language_of("x.cxx"), "cpp");
        assert_eq!(language_of("x.c++"), "cpp");
        assert_eq!(language_of("x.h"), "cpp");
        assert_eq!(language_of("x.hpp"), "cpp");
        assert_eq!(language_of("x.hh"), "cpp");
        assert_eq!(language_of("x.hxx"), "cpp");
        assert_eq!(language_of("x.tpp"), "cpp");
        assert_eq!(language_of("x.ipp"), "cpp");
        // COBOL sources and copybooks land in the `cobol` bucket in any case.
        assert_eq!(language_of("PAYROLL.cob"), "cobol");
        assert_eq!(language_of("ledger.cbl"), "cobol");
        assert_eq!(language_of("ledger.CBL"), "cobol");
        assert_eq!(language_of("x.cobol"), "cobol");
        assert_eq!(language_of("copy/REC.Cpy"), "cobol");
        assert_eq!(language_of("x.md"), "md");
        // A tracked `.opencode/agents/` definition is the agent frontend's
        // claim, so it lands in the agent stream's target set ahead of the
        // `.md` mapping; other Markdown stays on `md`.
        assert_eq!(language_of(".opencode/agents/implementer.md"), "agent");
        assert_eq!(language_of("docs/implementer.md"), "md");
        // apg-0.17.0 phase-03 task-17: the structural stream mappings mirror
        // the bundled scanner's `stream_for_path` taxonomy — extension-keyed
        // and filename-keyed — so each structural stream gets its own
        // changed-file target set.
        assert_eq!(language_of("run.sh"), "sh");
        assert_eq!(language_of("run.bash"), "sh");
        assert_eq!(language_of("run.zsh"), "sh");
        assert_eq!(language_of("ci.yaml"), "yaml");
        assert_eq!(language_of("ci.yml"), "yaml");
        assert_eq!(language_of("data.json"), "json");
        assert_eq!(language_of("package-lock.json"), "json");
        assert_eq!(language_of("config.toml"), "toml");
        assert_eq!(language_of("Cargo.lock"), "toml");
        assert_eq!(language_of("pom.xml"), "xml");
        // MSBuild project/property/target files, .NET config and resources are
        // XML, in any letter case.
        assert_eq!(language_of("App.csproj"), "xml");
        assert_eq!(language_of("Lib.vbproj"), "xml");
        assert_eq!(language_of("Native.vcxproj"), "xml");
        assert_eq!(language_of("Db.sqlproj"), "xml");
        assert_eq!(language_of("Directory.Build.props"), "xml");
        assert_eq!(language_of("Directory.Build.targets"), "xml");
        assert_eq!(language_of("app.config"), "xml");
        assert_eq!(language_of("Strings.resx"), "xml");
        assert_eq!(language_of("App.CSPROJ"), "xml");
        assert_eq!(language_of("Web.Config"), "xml");
        assert_eq!(language_of("Strings.ResX"), "xml");
        // `.sql` is the SQL frontend's claim in any case; `.sqlproj` stays XML
        // and look-alike extensions stay residual.
        assert_eq!(language_of("dbo/Tables/Orders.sql"), "sql");
        assert_eq!(language_of("X.SQL"), "sql");
        assert_eq!(language_of("y.Sql"), "sql");
        assert_eq!(language_of("App.sqlproj"), "xml");
        assert_eq!(language_of("Legacy.SQLPROJ"), "xml");
        assert_eq!(language_of("q.sqlx"), "misc");
        assert_eq!(language_of("q.psql"), "misc");
        // `.ps1`/`.psm1`/`.psd1` are the PowerShell frontend's claim in any
        // case; near-miss extensions stay residual.
        assert_eq!(language_of("build.ps1"), "ps");
        assert_eq!(language_of("mod/Util.psm1"), "ps");
        assert_eq!(language_of("mod/Mod.psd1"), "ps");
        assert_eq!(language_of("LEGACY.PS1"), "ps");
        assert_eq!(language_of("x/Y.Psm1"), "ps");
        assert_eq!(language_of("Z.PSD1"), "ps");
        assert_eq!(language_of("x.ps"), "misc");
        assert_eq!(language_of("x.ps1xml"), "misc");
        assert_eq!(language_of("App.sln"), "sln");
        assert_eq!(language_of("Legacy.SLN"), "sln");
        assert_eq!(language_of("Dockerfile"), "dockerfile");
        assert_eq!(language_of("app.dockerfile"), "dockerfile");
        assert_eq!(language_of("Makefile"), "makefile");
        assert_eq!(language_of("makefile"), "makefile");
        assert_eq!(language_of("GNUmakefile"), "makefile");
        assert_eq!(language_of("rules.mk"), "makefile");
        assert_eq!(language_of("app.ini"), "ini");
        assert_eq!(language_of("app.cfg"), "ini");
        assert_eq!(language_of("app.conf"), "ini");
        assert_eq!(language_of("build.properties"), "ini");
        assert_eq!(language_of(".editorconfig"), "ini");
        assert_eq!(language_of(".gitconfig"), "ini");
        assert_eq!(language_of(".env"), "ini");
        assert_eq!(language_of(".env.local"), "ini");
        // The residual — unknown extension, extension-less, dotfile, fixture
        // or binary — is the `misc` stream, matching the scanner's residual.
        assert_eq!(language_of("x.unknown"), "misc");
        assert_eq!(language_of("LICENSE"), "misc");
        assert_eq!(language_of(".gitignore"), "misc");
        assert_eq!(language_of("fixtures/blob.bin"), "misc");
    }

    /// Terraform and Bicep are claim-only streams: their simple and compound
    /// suffixes route to `terraform`/`bicep` ahead of the extension map (so
    /// `.tf.json` cannot fall to `json` and `.terraform.lock.hcl` cannot fall
    /// to `misc`), a path under a `.terraform` directory stays residual, and a
    /// plain `.hcl` / every other `.json` keeps its existing stream.
    #[test]
    fn language_of_maps_terraform_and_bicep() {
        // Simple Terraform suffixes, in any letter case.
        assert_eq!(language_of("main.tf"), "terraform");
        assert_eq!(language_of("prod.tfvars"), "terraform");
        assert_eq!(language_of("main.tofu"), "terraform");
        assert_eq!(language_of("MAIN.TF"), "terraform");
        // Compound suffixes must not fall through to `json`/`misc`.
        assert_eq!(language_of("main.tf.json"), "terraform");
        assert_eq!(language_of("prod.tfvars.json"), "terraform");
        assert_eq!(language_of("main.tofu.json"), "terraform");
        assert_eq!(language_of("x.tftest.hcl"), "terraform");
        assert_eq!(language_of("x.tofutest.hcl"), "terraform");
        assert_eq!(language_of(".terraform.lock.hcl"), "terraform");
        assert_eq!(language_of("Prod.TFVARS.JSON"), "terraform");
        assert_eq!(language_of("X.TFTEST.HCL"), "terraform");
        // Bicep sources, in any letter case.
        assert_eq!(language_of("main.bicep"), "bicep");
        assert_eq!(language_of("prod.bicepparam"), "bicep");
        assert_eq!(language_of("MAIN.BICEP"), "bicep");
        // A `.terraform` directory holds downloaded modules, provider plugins
        // and state, so everything under one stays residual...
        assert_eq!(language_of(".terraform/modules/m/main.tf"), "misc");
        assert_eq!(language_of(".terraform/providers/x"), "misc");
        // ...while plain `.hcl` and every non-Terraform `.json` stay put.
        assert_eq!(language_of("plain.hcl"), "misc");
        assert_eq!(language_of("config.json"), "json");
        assert_eq!(language_of("package.json"), "json");
        assert_eq!(language_of("app.tf.jsonc"), "misc");
    }

    #[test]
    fn function_params_flow_to_signatures() {
        let mut g = Graph::default();
        let mut n = located(NodeKind::Function, "/r/a.go");
        n.params = vec!["int".into()];
        g.nodes.insert("m.Leaf".into(), n);
        let sigs = signatures_of_graph(&g, Path::new("/r"));
        let set = &sigs["a.go"];
        let sig = set.iter().find(|s| s.fqn == "m.Leaf").unwrap();
        assert_eq!(sig.params, vec!["int".to_string()]);
    }

    #[test]
    fn absolute_joins_relative_only() {
        let root = Path::new("/r");
        assert_eq!(absolute(root, "src/a.go"), "/r/src/a.go");
        assert_eq!(absolute(root, "/abs/a.go"), "/abs/a.go");
    }

    /// The incremental path merges a target-only delta graph into the persisted
    /// `State` instead of rebuilding it: the targets' entries are replaced from
    /// the delta while the unchanged files' entries — including a
    /// `(dependent, target)` edge that still points at a surviving target —
    /// survive.
    #[test]
    fn merge_delta_replaces_target_entries() {
        let root = Path::new("/r");
        // The persisted pre-merge state. `a.go` and `gone.go` are the target
        // files: `a.go` is re-emitted (and keeps `b.go` as a dependency through
        // the unchanged file's signature), `gone.go` was deleted and the delta
        // graph no longer carries it.
        let mut signatures = std::collections::BTreeMap::new();
        signatures.insert(
            "a.go".to_string(),
            BTreeSet::from([persisted_sig("m.S.old", "m.S")]),
        );
        signatures.insert(
            "b.go".to_string(),
            BTreeSet::from([persisted_sig("m.S.peer", "m.S")]),
        );
        signatures.insert(
            "c.go".to_string(),
            BTreeSet::from([persisted_sig("m.c", "m")]),
        );
        signatures.insert(
            "gone.go".to_string(),
            BTreeSet::from([persisted_sig("m.gone", "m")]),
        );
        signatures.insert(
            "y.go".to_string(),
            BTreeSet::from([persisted_sig("m.y", "m")]),
        );

        let mut overloads = OverloadIndex::default();
        overloads.scopes.insert(
            "m.S".to_string(),
            vec!["m.S.old".to_string(), "m.S.peer".to_string()],
        );
        overloads.scopes.insert(
            "m".to_string(),
            vec!["m.c".to_string(), "m.gone".to_string(), "m.y".to_string()],
        );
        for (file, scope) in [
            ("a.go", "m.S"),
            ("b.go", "m.S"),
            ("c.go", "m"),
            ("gone.go", "m"),
            ("y.go", "m"),
        ] {
            overloads
                .file_scopes
                .insert(file.to_string(), BTreeSet::from([scope.to_string()]));
        }

        let mut state = State {
            // `a.go` referenced `c.go` before the edit; `y.go` referenced the
            // target `a.go` and the deleted `gone.go`.
            dep_edges_rel: vec![
                ("a.go".to_string(), "c.go".to_string()),
                ("y.go".to_string(), "a.go".to_string()),
                ("y.go".to_string(), "b.go".to_string()),
                ("y.go".to_string(), "gone.go".to_string()),
            ],
            signatures,
            overloads,
        };

        // The target-only delta graph: `a.go` re-emitted, now declaring
        // `m.S.new` under `m.S` and calling `m.S.peer` in the unchanged `b.go`
        // (which the delta graph does not carry); `gone.go` is absent.
        let mut delta = Graph::default();
        delta
            .nodes
            .insert("/r/a.go".to_string(), located(NodeKind::File, "/r/a.go"));
        delta.nodes.insert(
            "m.S.new".to_string(),
            located(NodeKind::Function, "/r/a.go"),
        );
        delta
            .calls
            .insert(("m.S.new".to_string(), "m.S.peer".to_string()));

        let targets: BTreeSet<String> = ["a.go".to_string(), "gone.go".to_string()].into();
        state.merge_delta(&delta, root, &targets);

        // `a.go`'s stale `(a.go, c.go)` edge is dropped and replaced by the
        // delta's `(a.go, b.go)` — resolved through the unchanged file's
        // signature. `(y.go, a.go)` survives because `a.go` is a target the
        // delta still carries; `(y.go, gone.go)` is dropped.
        assert_eq!(
            state.dep_edges_rel,
            vec![
                ("a.go".to_string(), "b.go".to_string()),
                ("y.go".to_string(), "a.go".to_string()),
                ("y.go".to_string(), "b.go".to_string()),
            ]
        );
        let merged = dep_index_rel(&state.dep_edges_rel);
        assert_eq!(merged.forward["a.go"], BTreeSet::from(["b.go".to_string()]));
        assert_eq!(merged.reverse["a.go"], BTreeSet::from(["y.go".to_string()]));

        // The target's signature entry is replaced from the delta; `b.go`'s
        // survives and the deleted target contributes none.
        assert_eq!(
            state.signatures["a.go"]
                .iter()
                .map(|s| s.fqn.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["m.S.new"])
        );
        assert!(state.signatures["b.go"].iter().any(|s| s.fqn == "m.S.peer"));
        assert!(!state.signatures.contains_key("gone.go"));

        // The touched `m.S` scope keeps its non-target member, drops the
        // retired FQN and gains the delta's — sorted. `m` (touched only through
        // the deleted target) loses just the retired FQN.
        assert_eq!(
            state.overloads.scopes["m.S"],
            vec!["m.S.new".to_string(), "m.S.peer".to_string()]
        );
        assert_eq!(
            state.overloads.scopes["m"],
            vec!["m.c".to_string(), "m.y".to_string()]
        );

        // `file_scopes`: the target's entry is replaced, the non-targets
        // survive, the deleted target contributes none.
        assert_eq!(
            state.overloads.file_scopes["a.go"],
            BTreeSet::from(["m.S".to_string()])
        );
        assert_eq!(
            state.overloads.file_scopes["b.go"],
            BTreeSet::from(["m.S".to_string()])
        );
        assert!(!state.overloads.file_scopes.contains_key("gone.go"));
    }

    #[test]
    fn reuse_universe_runs_only_when_the_local_seed_is_not_the_recorded_scan() {
        let previous = |scanned: &[&str]| crate::artifacts::PreviousScan {
            scanned: scanned.iter().map(|s| s.to_string()).collect(),
            planned: BTreeSet::new(),
            kinds: Default::default(),
            agents: Vec::new(),
            content_key: Some("k".to_string()),
        };
        let full = previous(&["a.rs", "b.go"]);
        let rust_only = previous(&["a.rs"]);
        let files: Vec<(String, String, String)> = [
            ("a.rs", "rust", "o1"),
            ("b.go", "go", "o2"),
            ("README.md", "md", "o3"),
        ]
        .iter()
        .map(|(r, l, o)| (r.to_string(), l.to_string(), o.to_string()))
        .collect();
        let has_unit = |_: &str, rel: &str, _: &str| rel != "README.md";
        let k = Some("k");

        // Same scan, every recorded unit already local: skip the union.
        assert!(!reuse_universe_needed(Some(&full), k, k, &files, has_unit));
        assert!(!reuse_universe_needed(Some(&full), k, k, &[], has_unit));
        // Stale/absent keys or no captured previous database: union.
        assert!(reuse_universe_needed(
            Some(&full),
            Some("a"),
            Some("b"),
            &files,
            has_unit
        ));
        assert!(reuse_universe_needed(
            Some(&full),
            None,
            k,
            &files,
            has_unit
        ));
        assert!(reuse_universe_needed(
            Some(&full),
            k,
            None,
            &files,
            has_unit
        ));
        assert!(reuse_universe_needed(
            Some(&full),
            None,
            None,
            &files,
            has_unit
        ));
        assert!(reuse_universe_needed(None, k, k, &files, has_unit));
        // Equal keys but coverage missing (narrower local scan / README.md unit).
        assert!(reuse_universe_needed(
            Some(&rust_only),
            k,
            k,
            &files,
            has_unit
        ));
        assert!(reuse_universe_needed(
            Some(&full),
            k,
            k,
            &files,
            |_: &str, _: &str, _: &str| true
        ));
    }
}

/// An in-memory manifest holding `paths` (OIDs irrelevant to widening).
fn manifest_of(paths: &[&str]) -> crate::cache::Manifest {
    crate::cache::Manifest {
        root: String::new(),
        entries: paths
            .iter()
            .map(|p| (p.to_string(), "oid".to_string()))
            .collect(),
    }
}

/// Owned target set from string literals.
fn set_of(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

/// The manifest and terraform member list the `terraform::widen_targets` int
/// tests share.
const TERRAFORM_MANIFEST: &[&str] = &[
    "main.tf",
    "prod.tfvars",
    "main.tf.json",
    "prod.tfvars.json",
    "main.tofu",
    "main.tofu.json",
    "x.tftest.hcl",
    "x.tofutest.hcl",
    ".terraform.lock.hcl",
    "sub/net.tf",
    "plain.hcl",
    "config.json",
    "main.go",
];

/// The manifest the `bicep::widen_targets` int tests share.
const BICEP_MANIFEST: &[&str] = &[
    "main.bicep",
    "modules/net.bicep",
    "prod.bicepparam",
    "main.go",
];

mod int {
    use super::*;

    /// `terraform::widen_targets` (with the real `incremental::language_of`)
    /// leaves a set holding no terraform file exactly as given, the empty set
    /// included.
    #[test]
    fn terraform_widen_targets_leaves_a_terraform_free_set_unchanged() {
        let manifest = manifest_of(TERRAFORM_MANIFEST);
        for given in [set_of(&["a.go", "README.md"]), set_of(&[])] {
            let mut targets = given.clone();
            crate::terraform::widen_targets(&mut targets, &manifest);
            assert_eq!(targets, given);
        }
    }

    /// One terraform target widens to every manifest terraform file; non-terraform
    /// targets (including `plain.hcl`, `config.json` and `main.go`) are never
    /// added, and a deleted terraform path absent from the manifest is kept.
    ///
    /// Real scan-level spliced-vs-full graph parity is the e2e tier
    /// (`tests/splice_e2e.rs` and the scan e2e binaries); this int test pins the
    /// target-set condition that parity depends on — after widening, the set's
    /// terraform members equal the full manifest terraform set.
    #[test]
    fn terraform_widen_targets_widens_one_terraform_file_to_every_manifest_terraform_file() {
        let manifest = manifest_of(TERRAFORM_MANIFEST);
        let terraform_files = [
            "main.tf",
            "prod.tfvars",
            "main.tf.json",
            "prod.tfvars.json",
            "main.tofu",
            "main.tofu.json",
            "x.tftest.hcl",
            "x.tofutest.hcl",
            ".terraform.lock.hcl",
            "sub/net.tf",
        ];

        let mut targets = set_of(&["a.go", "sub/net.tf"]);
        crate::terraform::widen_targets(&mut targets, &manifest);
        let mut want = set_of(&terraform_files);
        want.insert("a.go".to_string());
        assert_eq!(targets, want);

        // The manifest's terraform files and the widened set's terraform members
        // are exactly the same set (the spliced-vs-full parity condition).
        let widened: BTreeSet<String> = targets
            .iter()
            .filter(|t| crate::incremental::language_of(t) == "terraform")
            .cloned()
            .collect();
        let in_manifest: BTreeSet<String> = manifest
            .entries
            .keys()
            .filter(|k| crate::incremental::language_of(k) == "terraform")
            .cloned()
            .collect();
        assert_eq!(widened, in_manifest);

        // A deleted terraform target absent from the manifest stays beside the
        // widened manifest terraform files.
        let mut targets = set_of(&["gone.tf"]);
        crate::terraform::widen_targets(&mut targets, &manifest);
        let mut want = set_of(&terraform_files);
        want.insert("gone.tf".to_string());
        assert_eq!(targets, want);
    }

    /// One bicep target widens to every manifest bicep file, adding no non-bicep
    /// manifest file, and a bicep-free set is left untouched. Real scan-level
    /// spliced-vs-full graph parity is the e2e tier (`tests/splice_e2e.rs` and
    /// the scan e2e binaries); this int test pins the target-set condition it
    /// depends on.
    #[test]
    fn bicep_widen_targets_widens_one_bicep_file_to_every_manifest_bicep_file() {
        let manifest = manifest_of(BICEP_MANIFEST);

        let mut targets = set_of(&["modules/net.bicep"]);
        crate::bicep::widen_targets(&mut targets, &manifest);
        assert_eq!(
            targets,
            set_of(&["main.bicep", "modules/net.bicep", "prod.bicepparam"])
        );

        for given in [set_of(&["main.go", "README.md"]), set_of(&[])] {
            let mut targets = given.clone();
            crate::bicep::widen_targets(&mut targets, &manifest);
            assert_eq!(targets, given);
        }
    }
}
