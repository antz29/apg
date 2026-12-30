use super::*;
mod unit {
    use super::*;

    use crate::classify::ApgConfig;

    /// The `apg --help` text documents the strict `add|update|rm` surface for
    /// node/edge and the grouped plan surface (`phase|task`, `planned`, and the
    /// `task status`/`stamp` leaves), no longer names the retired plan-level
    /// verbs or the top-level `apg stamp` line, and leaves the `apg review`
    /// line unchanged. It also pins the per-worktree live session model — lazy
    /// start, one held connection with one queue, idle close, the hidden
    /// `apg session serve --worktree <path>` process and the write-then-durable
    /// `--durable` request — the `--force` rebuild text against the
    /// database-only artifact, and the write-through per-stream scan
    /// targeting.
    #[test]
    fn help_text_documents_strict_surface_and_preserves_review() {
        let help = help_text();
        // node/edge document add|update|rm; the plan block documents the
        // grouped `phase|task`/`planned` surface instead.
        assert!(help.contains("apg node <sub>"), "node block present");
        assert!(help.contains("apg edge <sub>"), "edge block present");
        // Per-worktree live session: one lazily started, idle-closing
        // `apg session serve --worktree <path>` process per worktree, and the
        // write-then-durable `--durable` request. The retired per-invocation
        // read-only-session and lifecycle wording is gone.
        for documented in [
            "per-worktree live session",
            "apg session serve --worktree <path>",
            "hidden subcommand",
            "No session starts ahead of time",
            "session.lock startup flock",
            "spawns the detached",
            "timeout (default 300 s",
            "it stops accepting connections,",
            "drains the queued requests and every pending",
            "the next request lazily starts",
            "Write-then-durable",
            "--durable (boolean, default false",
        ] {
            assert!(
                help.contains(documented),
                "the help documents the live-session contract {documented:?}: {help}"
            );
        }
        for retired in [
            "Each invocation opens a read-only session",
            "per-invocation",
            "apg session <sub>",
            "apg session start",
            "apg session save",
            "apg session end",
            "apg session abort",
            "single-writer coordinator",
            "session.sock",
            "pending state",
        ] {
            assert!(
                !help.contains(retired),
                "the help carries no retired {retired:?} wording: {help}"
            );
        }
        assert!(help.contains("apg plan <sub>"), "plan block present");
        // The plan surface is the grouped grammar: the `phase`/`task`/`planned`
        // groups with the `task status` and `stamp` leaves.
        let plan_block = help
            .lines()
            .skip_while(|l| !l.contains("apg plan <sub>"))
            .take_while(|l| !l.contains("apg project <sub>"))
            .collect::<Vec<_>>()
            .join("\n");
        for documented in [
            "phase|task add|update|rm",
            "planned add|rm",
            "task status <project> <task-fqn> <state>",
            "planned|started|done|cancelled",
            "stamp <project> <name>",
            "render|verify <project>",
            "--assigned-to/--implements",
        ] {
            assert!(
                plan_block.contains(documented),
                "the grouped plan surface documents {documented:?}: {plan_block}"
            );
        }
        // The retired plan-level spellings and the retired top-level `apg stamp`
        // line are absent; the grouped forms above spell none of them.
        for retired in [
            "apg plan add ",
            "apg plan update ",
            "apg plan rm ",
            "apg plan start",
            "apg plan done",
            "apg plan cancel",
            "apg plan note",
            "apg plan complete",
            "apg plan review",
            "apg stamp <project>",
        ] {
            assert!(
                !help.contains(retired),
                "the retired plan spelling {retired:?} is gone: {help}"
            );
        }
        assert!(
            help.contains("add/update/rm (type-as-argument"),
            "the node surface names add/update/rm"
        );
        assert!(
            help.contains("add/update/rm (kind/from/to"),
            "the edge surface names add/update/rm"
        );
        // The retired plan verbs are gone.
        assert!(!help.contains("plan init"), "plan init is retired: {help}");
        assert!(!help.contains("plan link"), "plan link is retired: {help}");
        // The review block is untouched: the same header + the exact five-verb
        // dispatch line.
        let review_block = help
            .lines()
            .skip_while(|l| !l.contains("apg review <sub>"))
            .take(2)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            review_block.contains("Writer↔reviewer feedback cycle:"),
            "the apg review header must be unchanged: {review_block}"
        );
        assert!(
            review_block.contains("add/action/resolve/reject/list"),
            "the apg review verbs must be unchanged: {review_block}"
        );
        // The `apg spec` block names the three shipped conflict verbs
        // alongside `lint`: git's merge driver, the unmerged-file report, and
        // the conflict-scoped resolve (with its real --side/--field/--edge
        // flags).
        let spec_block = help
            .lines()
            .skip_while(|l| !l.contains("apg spec <sub>"))
            .take_while(|l| !l.contains("apg node <sub>"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            spec_block.contains("merge-driver <base> <ours> <theirs>"),
            "the spec block names the merge driver: {spec_block}"
        );
        assert!(
            spec_block.contains("apg spec merge-driver %O %A %B"),
            "the spec block names the registered merge-driver command: {spec_block}"
        );
        assert!(
            spec_block.contains("conflicts — report each unmerged apg/layers/**"),
            "the spec block names the conflicts report: {spec_block}"
        );
        assert!(
            spec_block.contains("resolve <fqn> [--side base|ours|theirs]"),
            "the spec block names the resolve verb and its --side flag: {spec_block}"
        );
        assert!(
            spec_block.contains("[--field body|properties.<key>=<side>]...")
                && spec_block.contains("[--edge out|in:<kind>:<other>=<side>]..."),
            "the spec block names the resolve --field and --edge flags: {spec_block}"
        );
        // scan-force phase-01 task-3: the SCAN OPTIONS block documents `--force`
        // as the from-scratch rebuild that discards the database (`db.lbug`)
        // and re-runs the present-file languages' frontends; the retired
        // `graph.jsonl` export is not named.
        let scan_options = help
            .lines()
            .skip_while(|l| !l.contains("SCAN OPTIONS:"))
            .collect::<Vec<_>>()
            .join("\n");
        let force_line = scan_options
            .lines()
            .skip_while(|l| !l.contains("--force"))
            .take(4)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            force_line.contains("Rebuild from scratch"),
            "the scan options document --force as a from-scratch rebuild: {force_line}"
        );
        assert!(
            force_line.contains("db.lbug"),
            "the --force line names the discarded database: {force_line}"
        );
        assert!(
            !force_line.contains("graph.jsonl"),
            "the --force line does not name the retired graph.jsonl export: {force_line}"
        );
        assert!(
            force_line.contains("re-run the present-file languages' frontends")
                && force_line.contains("recorded facts"),
            "the --force line names the present-file languages' frontend re-run over the fact store: {force_line}"
        );
        assert!(
            !force_line.contains("re-run every frontend"),
            "the --force line drops the retired every-frontend re-run wording: {force_line}"
        );
        // The scan is flagless: the retired runtime source filters
        // (`--language`, `--exclude-path`, `--module`, positional blacklist)
        // are gone from the help.
        assert!(
            !scan_options.contains("--language"),
            "the retired --language flag is gone: {scan_options}"
        );
        assert!(
            !scan_options.contains("--exclude-path"),
            "the retired --exclude-path flag is gone: {scan_options}"
        );
        assert!(
            !scan_options.contains("--module"),
            "the retired --module flag is gone: {scan_options}"
        );
        assert!(
            !scan_options.contains("<blacklist"),
            "the retired positional blacklist is gone: {scan_options}"
        );
        // phase-10 task-28: the scan help states the write-through per-stream
        // model — a stream's frontend spawns when its stored record diverges
        // (file-map diff, trigger baseline, scanner version or config digest)
        // or it has no record, while unchanged current streams are served from
        // their stored fact set with zero frontend spawn.
        assert!(
            scan_options.contains("Each scan is write-through per stream")
                && scan_options.contains("a stream is targeted")
                && scan_options.contains("when its per-stream stored record diverges"),
            "the scan options document per-stream record-divergence targeting: {scan_options}"
        );
        for divergence in [
            "file-map diff",
            "trigger-baseline change",
            "scanner-version",
            "config-digest",
        ] {
            assert!(
                scan_options.contains(divergence),
                "the scan options name the {divergence:?} record divergence: {scan_options}"
            );
        }
        assert!(
            scan_options.contains("or it has no record"),
            "the scan options name a missing record as a spawn reason: {scan_options}"
        );
        assert!(
            scan_options.contains("unchanged current streams are served")
                && scan_options.contains("from their stored fact set with zero frontend spawn"),
            "the scan options serve unchanged current streams from the stored fact set with zero frontend spawn: {scan_options}"
        );
        assert!(
            !scan_options.contains("Every installed frontend runs over the whole base tree"),
            "the scan options no longer claim every installed frontend runs on every scan: {scan_options}"
        );
        assert!(
            scan_options
                .contains("Every installed frontend, once spawned, scans the whole base tree"),
            "the scan options scope the whole-base scan to an already-spawned frontend: {scan_options}"
        );
        // phase-09: `--durable` is documented on the CLI read surfaces —
        // `apg query` (usage line), `apg scan` (SCAN OPTIONS) and the
        // `apg project` commands (start|merge|sync|delete|data).
        let query_usage = help
            .lines()
            .find(|l| l.contains("apg query [--json]"))
            .unwrap_or_else(|| panic!("the help carries the apg query usage line: {help}"));
        assert!(
            query_usage.contains("[--durable]"),
            "the apg query usage line documents --durable: {query_usage}"
        );
        let scan_durable = scan_options
            .lines()
            .find(|l| l.contains("--durable"))
            .unwrap_or_else(|| panic!("SCAN OPTIONS document --durable: {scan_options}"));
        assert!(
            scan_durable.contains("durable barrier"),
            "the SCAN OPTIONS --durable line documents the durable barrier: {scan_durable}"
        );
        let project_block = help
            .lines()
            .skip_while(|l| !l.contains("apg project <sub>"))
            .take_while(|l| !l.contains("apg review <sub>"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            project_block.contains("start, merge, sync, delete and data accept")
                && project_block.contains("--durable (boolean, default false)"),
            "the project block documents --durable on start|merge|sync|delete|data: {project_block}"
        );
    }

    /// The pure scan-time toolchain mapping and the named,
    /// actionable error text. The mapping is exactly the per-language
    /// scan-time tool set (`go`; a JDK's `java`; `cargo` + `rustc`; `node`
    /// for both `ts` and `js`) and nothing for the four self-contained
    /// frontends; the error names the language, the missing tool, and its
    /// install hint — no panic, no I/O.
    #[test]
    fn scan_time_tools_and_error_text() {
        assert_eq!(scan_time_tools("go"), &["go"][..], "go needs the go tool");
        assert_eq!(scan_time_tools("java"), &["java"][..], "java needs a JDK");
        assert_eq!(
            scan_time_tools("rust"),
            &["cargo", "rustc"][..],
            "rust needs cargo + rustc"
        );
        assert_eq!(scan_time_tools("ts"), &["node"][..], "ts needs node");
        assert_eq!(scan_time_tools("js"), &["node"][..], "js needs node");
        for lang in ["cpp", "csharp", "py", "md"] {
            assert!(
                scan_time_tools(lang).is_empty(),
                "{lang} is self-contained at scan time"
            );
        }
        assert!(
            scan_time_tools("unknown-lang").is_empty(),
            "an unknown language never demands a tool"
        );

        let go = scan_time_tool_error("go", "go");
        assert!(go.contains("`go` frontend"), "names the language: {go}");
        assert!(go.contains("required tool `go`"), "names the tool: {go}");
        assert!(go.contains("brew install go"), "carries the hint: {go}");

        let rust = scan_time_tool_error("rust", "cargo");
        assert!(rust.contains("`cargo`"), "names the tool: {rust}");
        assert!(
            rust.contains("brew install rust"),
            "carries the hint: {rust}"
        );

        let java = scan_time_tool_error("java", "java");
        assert!(java.contains("JDK"), "carries the JDK hint: {java}");

        let node = scan_time_tool_error("ts", "node");
        assert!(node.contains("`node`"), "names node: {node}");
        assert!(
            node.contains("brew install node"),
            "carries the hint: {node}"
        );
    }

    /// The discovered-work protocol: implementation-discovered work is
    /// re-planned (a planned node plus a `creates` task) before it is
    /// implemented. The embedded coordinator/authoring prompts must carry it
    /// so the rule cannot be silently dropped from the distributed agents.
    #[test]
    fn discovered_work_is_replanned_before_it_is_implemented() {
        fn agent(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, c)| *c)
                .unwrap_or_else(|| panic!("{name} is in the embedded AGENTS set"))
        }
        assert!(
            agent("codebase-navigator.md")
                .contains("discovered work is planned before it is implemented"),
            "the coordinator prompt must state the discovered-work order"
        );
        assert!(
            agent("agent-builder.md").contains("stops before editing"),
            "the agent-builder template must carry the stop-and-report clause"
        );
        assert!(
            agent("plan-writer.md").contains("declared before the code exists"),
            "the plan-writer prompt must carry the planned-before-code rule"
        );
        assert!(
            agent("requirements-writer.md").contains("divergence discovered during implementation"),
            "the requirements-writer prompt must carry the reconciliation route for discovered divergence"
        );
    }

    /// `builtin_code_type`'s JS rules are **extension-
    /// keyed, not stream-id-keyed** — the bundle-filename rule fires under
    /// BOTH the `ts` id (a mixed/TS-detected repo scans its incidental
    /// JavaScript under `ts`) and the `js` id. A bare `.cjs` suffix is never
    /// a bundle marker; only a real `min`/`bundle` filename infix (or a
    /// `gen|generated|dist|build|out` path segment) classifies generated.
    ///
    /// `classify_code_type` is metadata-only — it never drops a node — so
    /// every case additionally asserts the file stays a recognised in-graph
    /// code type (present, never filtered out).
    #[test]
    fn builtin_code_type_js_rules_are_extension_keyed() {
        let cases: &[(&str, &str)] = &[
            // Bundle filename markers: generated under both ids.
            ("/proj/src/app.min.js", "generated"),
            ("/proj/dist/app.min.js", "generated"),
            ("/proj/build/app.bundle.js", "generated"),
            ("/proj/src/app.min.jsx", "generated"),
            ("/proj/src/widget.min.mjs", "generated"),
            ("/proj/src/widget.bundle.mjs", "generated"),
            ("/proj/dist/app.min.cjs", "generated"),
            ("/proj/dist/app.bundle.cjs", "generated"),
            // A bare `.cjs`/`.js`/`.mjs` suffix is NEVER generated.
            ("/proj/src/index.js", "src"),
            ("/proj/src/util.mjs", "src"),
            ("/proj/src/index.cjs", "src"),
            ("/proj/src/x.cjs", "src"),
            ("/proj/src/widget.jsx", "src"),
            // test/vendor mirror the ts arm.
            ("/proj/tests/app.js", "test"),
            ("/proj/vendor/app.mjs", "external"),
        ];
        for (path, expected) in cases {
            for id in ["ts", "js"] {
                let got = classify::classify_code_type(path, id);
                assert_eq!(
                    got, *expected,
                    "{id} id: {path} must classify {expected}, got {got}"
                );
                assert!(
                    ["src", "test", "generated", "external"].contains(&got.as_str()),
                    "{id} id: {path} must stay an in-graph code type (never dropped), got {got}"
                );
            }
        }
        // The JS filename test suffixes now classify `test` under BOTH the
        // `ts` id (folded in — the one stream a JS file is scanned under) and
        // the tolerated `js` id, so the fold loses no classification.
        for (path, expected) in [
            ("/proj/src/app.test.js", "test"),
            ("/proj/src/app.spec.mjs", "test"),
            ("/proj/src/app_test.cjs", "test"),
        ] {
            for id in ["ts", "js"] {
                assert_eq!(
                    classify::classify_code_type(path, id),
                    expected,
                    "{id} id: {path} must classify {expected}"
                );
            }
        }
    }

    /// The `py` code-type arm. An ordinary module is
    /// `src`; a `*_test.py` (or `test_*.py`, or a `test/` segment) is
    /// `test`; a hand-written `.pyi` stub is `src` — NEVER `generated`
    /// (the `.d.ts` analog, a declaration is authored source) — UNLESS it
    /// sits under a `gen`/`generated` tree, which is `generated`; a
    /// `third_party/` file is `external`. `classify_code_type` is
    /// metadata-only — it never drops a node — so every case additionally
    /// asserts the file stays a recognised in-graph code type.
    #[test]
    fn builtin_code_type_py_rules_are_path_and_stem_keyed() {
        let cases: &[(&str, &str)] = &[
            ("/proj/pkg/mod.py", "src"),
            ("/proj/pkg/__init__.py", "src"),
            ("/proj/src/app.py", "src"),
            // Hand-written stubs are authored source, never generated.
            ("/proj/pkg/mod.pyi", "src"),
            ("/proj/stubs/pkg/mod.pyi", "src"),
            // A stub under a generated tree IS generated.
            ("/proj/gen/pkg/mod.pyi", "generated"),
            ("/proj/generated/pkg/mod.py", "generated"),
            // Test naming conventions and test trees.
            ("/proj/pkg/mod_test.py", "test"),
            ("/proj/test_helpers.py", "test"),
            ("/proj/tests/mod.py", "test"),
            // Dependency trees are external.
            ("/proj/third_party/lib/mod.py", "external"),
            ("/proj/vendor/lib/mod.py", "external"),
        ];
        for (path, expected) in cases {
            let got = classify::classify_code_type(path, "py");
            assert_eq!(got, *expected, "py id: {path} must classify {expected}");
            assert!(
                ["src", "test", "generated", "external"].contains(&got.as_str()),
                "py id: {path} must stay an in-graph code type (never dropped), got {got}"
            );
        }
    }

    /// ps file-edge kinds: exactly `dot-source` / `import-module`, case- and
    /// whitespace-exact; COBOL `copy` is not one of them.
    #[test]
    fn ps_file_edge_kinds_are_dot_source_and_import_module() {
        assert!(ps::is_file_edge_kind("dot-source"));
        assert!(ps::is_file_edge_kind("import-module"));
        for kind in [
            "copy",
            "",
            "Dot-Source",
            "IMPORT-MODULE",
            "dot_source",
            "import",
            "dot-source ",
        ] {
            assert!(
                !ps::is_file_edge_kind(kind),
                "{kind:?} is not a file-edge kind"
            );
        }
    }

    /// The `apg/config.json` `frontends` map is opaque: an absent key is an
    /// empty map, each frontend id's property map keeps unknown keys verbatim,
    /// and two frontends' maps stay independent.
    #[test]
    fn apg_config_frontends_is_an_opaque_map() {
        // Absent `frontends` defaults to an empty map — both for a bare
        // document and for one carrying other keys.
        let bare: ApgConfig = serde_json::from_str("{}").unwrap();
        assert!(bare.frontends.is_empty(), "absent frontends is empty");
        let other: ApgConfig = serde_json::from_str(r#"{"ignore":["x"]}"#).unwrap();
        assert!(
            other.frontends.is_empty(),
            "a config without frontends leaves the map empty"
        );

        // Unknown keys are preserved verbatim — no key dropped or retyped.
        let cfg: ApgConfig = serde_json::from_str(
            r#"{"frontends":{"cobol":{"dialect":"cobol2014","extra":[1,2],"nested":{"k":"v"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            cfg.frontends["cobol"],
            serde_json::json!({"dialect": "cobol2014", "extra": [1, 2], "nested": {"k": "v"}})
        );

        // Two frontends keep their own keys: each map is independent.
        let split: ApgConfig =
            serde_json::from_str(r#"{"frontends":{"a":{"x":1},"b":{"y":2}}}"#).unwrap();
        assert_eq!(split.frontends["a"], serde_json::json!({"x": 1}));
        assert_eq!(split.frontends["b"], serde_json::json!({"y": 2}));
        assert_eq!(split.frontends.len(), 2);
    }
}

// -----------------------------------------------------------------------
