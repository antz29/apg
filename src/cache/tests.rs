use super::*;
use crate::schema::Record;
use std::collections::BTreeMap;
use std::path::Path;

/// One stream's write-through fact set for the decision-table tests: a record
/// metadata row (one file-map entry per fact) beside standard `schema::Record`
/// facts, one module per name.
fn set(lang: &str, scanner_version: &str, modules: &[&str]) -> LanguageSet {
    LanguageSet {
        lang: lang.into(),
        record: LanguageRecordRow {
            apg_version: "0.24.0".into(),
            scanner_version: scanner_version.into(),
            git_sha: "deadbeef".into(),
            config_digest: "cfg".into(),
            scanned_at: "2026-12-28T00:00:00Z".into(),
            file_map: modules
                .iter()
                .map(|module| (format!("{module}.rs"), "oid".to_string()))
                .collect(),
            trigger_map: BTreeMap::new(),
        },
        facts: modules
            .iter()
            .map(|module| Record::Module {
                fqn: (*module).to_string(),
            })
            .collect(),
    }
}

mod unit {
    use super::*;

    /// The wholesale-replacement decision replaces the stream's stored record
    /// and fact set as one set: the emitted record and facts are the whole
    /// replacement, nothing of the stored set survives, and the whole
    /// superseded stored set comes back for dropping.
    #[test]
    fn replace_language_set_replaces_the_whole_stored_set_wholesale() {
        let stored = set("py", "1.0.0", &["py.old", "py.gone"]);
        let emitted = set("py", "2.0.0", &["py.fresh"]);
        let view = BTreeMap::from([("py".to_string(), stored.clone())]);

        let (replacement, superseded) = replace_language_set("py", &emitted, &view);

        assert_eq!(replacement, emitted);
        assert_eq!(replacement.record.scanner_version, "2.0.0");
        assert_eq!(
            replacement.facts,
            vec![Record::Module {
                fqn: "py.fresh".into()
            }]
        );
        assert_eq!(superseded, Some(stored));

        // An emitted set carrying no facts supersedes every stored entry.
        let empty = set("py", "3.0.0", &[]);
        let (replacement, superseded) = replace_language_set("py", &empty, &view);
        assert_eq!(replacement, empty);
        assert!(replacement.facts.is_empty());
        assert_eq!(superseded, Some(set("py", "1.0.0", &["py.old", "py.gone"])));
    }

    /// The replacement is keyed on the target stream: `lang` is set to the key
    /// the store addresses, whichever stream id the emitted set carried.
    #[test]
    fn replace_language_set_keys_the_replacement_on_the_target_stream() {
        let mut emitted = set("mismatched", "1.0.0", &["go.main"]);
        emitted.lang = String::new();

        let (replacement, superseded) = replace_language_set("go", &emitted, &BTreeMap::new());

        assert_eq!(replacement.lang, "go");
        assert_eq!(replacement.record, emitted.record);
        assert_eq!(replacement.facts, emitted.facts);
        assert_eq!(superseded, None);
    }

    /// A stream with no stored set returns no superseded set.
    #[test]
    fn replace_language_set_returns_no_superseded_set_when_absent() {
        let view = BTreeMap::from([("rust".to_string(), set("rust", "1.0.0", &["rust.a"]))]);
        let emitted = set("go", "1.0.0", &["go.main"]);

        let (replacement, superseded) = replace_language_set("go", &emitted, &view);

        assert_eq!(replacement, emitted);
        assert_eq!(superseded, None);
    }

    /// The decision reads only the target stream's stored set: replacing one
    /// stream leaves every other stream's set untouched, and the outcome is the
    /// same over a view holding only the target stream.
    #[test]
    fn replace_language_set_leaves_every_other_language_untouched() {
        let rust = set("rust", "1.0.0", &["rust.apg"]);
        let py = set("py", "1.0.0", &["py.old"]);
        let view = BTreeMap::from([
            ("rust".to_string(), rust.clone()),
            ("py".to_string(), py.clone()),
        ]);
        let emitted = set("py", "2.0.0", &["py.new"]);

        let (replacement, superseded) = replace_language_set("py", &emitted, &view);

        assert_eq!(superseded, Some(py));
        assert_eq!(replacement, emitted);
        assert_eq!(view.get("rust"), Some(&rust));
        assert_eq!(view.len(), 2);
        assert!(!replacement.facts.contains(&Record::Module {
            fqn: "rust.apg".into()
        }));

        let only_py = BTreeMap::from([("py".to_string(), view["py"].clone())]);
        assert_eq!(
            replace_language_set("py", &emitted, &only_py),
            (replacement, superseded)
        );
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
}

mod int {
    use super::*;

    /// The write-through decision table over one injected store view, wiring
    /// `LanguageSet`, `LanguageRecordRow` and standard `schema::Record` facts
    /// through `replace_language_set`: a stream run replaces its stored record
    /// and fact set as one set, returns the whole superseded stored set for
    /// dropping (none when absent; every stored entry superseded), and leaves
    /// every other stream's stored set untouched.
    #[test]
    fn fact_set_decision_tables_over_injected_view() {
        let rust = set("rust", "1.0.0", &["rust.apg", "rust.extra"]);
        let py = set("py", "1.0.0", &["py.old", "py.gone"]);
        let mut view = BTreeMap::from([
            ("rust".to_string(), rust.clone()),
            ("py".to_string(), py.clone()),
        ]);

        // Wholesale replacement of `py`: the emitted record and facts are the
        // whole new set and the whole stored set comes back superseded.
        let py_emitted = set("py", "2.0.0", &["py.new"]);
        let (py_new, py_superseded) = replace_language_set("py", &py_emitted, &view);
        assert_eq!(py_new, py_emitted);
        let dropped = py_superseded.expect("stored py set is superseded");
        assert_eq!(dropped.record, py.record);
        assert_eq!(dropped.facts, py.facts);
        assert!(
            py_new
                .facts
                .iter()
                .all(|fact| !dropped.facts.contains(fact))
        );
        assert_eq!(py_new.record.scanner_version, "2.0.0");

        // Applying the decision drops the superseded set and spares every
        // other stream's stored set.
        view.remove("py");
        assert_eq!(view.get("rust"), Some(&rust));
        view.insert(py_new.lang.clone(), py_new.clone());

        // An absent stream has nothing to supersede and lands as-is.
        let go_emitted = set("go", "1.0.0", &["go.main"]);
        let (go_new, go_superseded) = replace_language_set("go", &go_emitted, &view);
        assert_eq!(go_superseded, None);
        assert_eq!(go_new, go_emitted);
        view.insert(go_new.lang.clone(), go_new);
        assert_eq!(view.get("rust"), Some(&rust));
        assert_eq!(view.get("py"), Some(&py_new));

        // Replacing a stream with an identical set still supersedes the whole
        // stored entry, leaving the other two streams untouched.
        let (rust_again, rust_superseded) = replace_language_set("rust", &rust, &view);
        assert_eq!(rust_superseded, Some(rust.clone()));
        assert_eq!(rust_again, rust);
        assert_eq!(view.get("py"), Some(&py_new));
        assert_eq!(view.get("go"), Some(&go_emitted));
    }
}
