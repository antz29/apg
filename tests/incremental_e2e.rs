mod common;

use apg::cache::FactStore;
use std::collections::BTreeSet;

/// e2e tier -- real I/O: these tests stage temp dirs, write state files and
/// run real libgit2 operations. Each is `#[ignore]`d, so a plain `cargo
/// test` never runs one; the only entry point is the named guard
/// `cargo test-e2e` (= `cargo test e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// A failed scanner writes nothing to the per-stream record and fact-set
    /// store: no partial or foreign set ever publishes, and the failed
    /// language's last successful record and fact set stay whole while
    /// `db.lbug` is rebuilt from the store. The scan exits non-zero naming the
    /// failed scanner and emits the stale-language warning naming the recorded
    /// triple beside the current values and the differing-file count. The next
    /// scan targets and retries the failed language (its stored file map still
    /// differs from the snapshot), and a clean retry replaces the stream's
    /// record and fact set wholesale. A rescan of the SAME unchanged tree (no
    /// edit or commit between the scans) still targets and spawns the failed
    /// language again and re-emits the stale-language warning — the diverging
    /// stored record defeats the unchanged-tree fast path.
    ///
    /// A scratch `/tmp` repo (`README.md` + `data.json` + `infra/main.tf`, plus
    /// the fixture's own `.gitignore`) is scanned through an isolated frontends
    /// dir carrying the real bundled `structfrontend` beside a
    /// `terraformfrontend` stub. The stub declares its claim in `--list-globs`
    /// (`terraform`, `*.tf`, version `1.2.3`) and is the only scanner that can
    /// fail:
    ///
    /// 1. a clean scan records the `terraform` stream beside `md`/`json`/`misc`
    ///    — the last successful record and fact set the failure arms preserve;
    /// 2. a changed tree with the stub exiting 7 after emitting partial and
    ///    foreign lines (a `lang_switch` for `dockerfile` and a module) writes
    ///    nothing: the store's `terraform` record and fact set equal the last
    ///    success, the stale warning names the recorded triple and `1 file(s)
    ///    differ (0 added, 1 modified, 0 removed)`, the scan exits non-zero
    ///    naming `terraform`, and `db.lbug` keeps the stored `terraform` facts
    ///    with no `dockerfile` Language or module; rescanning that same
    ///    unchanged tree spawns `terraform` again and re-emits the warning;
    /// 3. a further changed tree with the stub exiting 0 after a valid foreign
    ///    line and an unparseable line makes the same write-nothing and stale
    ///    assertions; rescanning that same unchanged tree spawns `terraform`
    ///    again and re-emits the warning;
    /// 4. a further changed tree with the stub clean again: the next scan
    ///    spawns `terraform` again (retry), replaces its record and fact set
    ///    wholesale with the new facts, and no longer warns for it.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/struct frontend/stub frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn foreign_partial_record_never_publishes_a_wrong_language_set() {
        #[cfg(unix)]
        {
            use apg::cache::{FactStore, LanguageRecord, Manifest};
            use apg::schema::Record;
            use apg::testutil::{ApgCommand, Repo};
            use std::collections::{BTreeMap, BTreeSet};
            use std::os::unix::fs::PermissionsExt;
            use std::path::Path;

            // The stub stands in for the terraform scanner: `--list-globs`
            // declares its full claim; a scan run emits its stream facts, or
            // fails after partial/foreign output (exit 7) or after an
            // unparseable line (exit 0).
            let stub_script = r#"#!/bin/sh
if [ "$1" = "--list-globs" ]; then
  printf '%s\n' '{"streams":[{"language":"terraform","globs":["*.tf"],"residual":false,"triggers":[],"version":"1.2.3","direct-child":false}]}'
  exit 0
fi
mode="${APG_STUB_MODE:-ok1}"
case "$mode" in
  fail)
    printf '%s\n' '{"type":"module","fqn":"infra"}'
    printf '%s\n' '{"type":"lang_switch","language":"dockerfile"}'
    printf '%s\n' '{"type":"module","fqn":"scratch"}'
    exit 7
    ;;
  badjson)
    printf '%s\n' '{"type":"lang_switch","language":"dockerfile"}'
    printf '%s\n' '{"type":"module","fqn":"scratch"}'
    printf '%s\n' 'not a json record'
    exit 0
    ;;
  ok1)
    printf '%s\n' '{"type":"module","fqn":"infra"}'
    printf '%s\n' '{"type":"file","path":"infra/main.tf","parent":"infra","start_line":1,"end_line":3}'
    printf '%s\n' '{"type":"struct","id":"t1","parent":"infra","name":"variable","path":"infra/main.tf","start":0,"end":24,"start_line":1,"end_line":3}'
    exit 0
    ;;
  *)
    printf '%s\n' '{"type":"module","fqn":"infra"}'
    printf '%s\n' '{"type":"file","path":"infra/main.tf","parent":"infra","start_line":1,"end_line":3}'
    printf '%s\n' '{"type":"struct","id":"t1","parent":"infra","name":"output","path":"infra/main.tf","start":0,"end":24,"start_line":1,"end_line":3}'
    exit 0
    ;;
esac
"#;

            type Stream = (LanguageRecord, Vec<Record>);
            let stored_streams = |root: &Path| -> BTreeMap<String, Stream> {
                let store =
                    FactStore::resolve(&root.join("apg")).expect("resolve the shared fact store");
                store
                    .language_records()
                    .expect("read the stored streams")
                    .into_iter()
                    .map(|(language, record, facts)| (language, (record, facts)))
                    .collect()
            };
            let db_set = |root: &Path, query: &str| -> BTreeSet<String> {
                let db_path = root.join("apg/.trans/db.lbug");
                let db = lbug::Database::new(
                    &db_path,
                    apg::testutil::fixture_db_config().read_only(true),
                )
                .unwrap_or_else(|e| panic!("open {}: {e}", db_path.display()));
                let conn = lbug::Connection::new(&db).unwrap();
                let (_, rows) = apg::artifacts::probe::query_rows(&conn, query).unwrap();
                rows.into_iter()
                    .filter_map(|row| row.into_iter().next())
                    .collect()
            };
            let language_query = "MATCH (n:Language) RETURN n.fqn";

            let repo = Repo::new("foreign-partial-record");
            repo.write("README.md", "# scratch\n");
            repo.write("data.json", "{\"a\": 1}\n");
            repo.write(
                "infra/main.tf",
                "variable \"name\" {\n  default = \"one\"\n}\n",
            );
            repo.commit_all("fixture");
            let home = std::env::temp_dir().join(format!(
                "apg-foreign-partial-record-home-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&home).unwrap();
            let home_s = home.to_string_lossy().into_owned();

            let staged_struct = common::apg_bin()
                .parent()
                .expect("apg binary has a parent")
                .join("frontends")
                .join("structfrontend");
            assert!(
                staged_struct.is_file(),
                "structfrontend is not staged at {} — run `cargo build` first",
                staged_struct.display()
            );
            let fe = std::env::temp_dir().join(format!(
                "apg-foreign-partial-record-frontends-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&fe);
            std::fs::create_dir_all(&fe).unwrap();
            std::os::unix::fs::symlink(&staged_struct, fe.join("structfrontend"))
                .expect("symlink the staged structfrontend into the isolated frontends dir");
            let stub = fe.join("terraformfrontend");
            std::fs::write(&stub, stub_script).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

            let scan = |mode: &str| {
                ApgCommand::new(&["scan", "."])
                    .cwd(&repo.root)
                    .env("HOME", &home_s)
                    .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                    .env("APG_STUB_MODE", mode)
                    .output()
            };

            // 1. The clean reference scan records the terraform stream beside
            // the structural ones — the last successful record and fact set.
            let cold = scan("ok1");
            let cold_err = String::from_utf8_lossy(&cold.stderr).into_owned();
            assert!(cold.status.success(), "cold scan: {cold_err}");
            assert!(
                cold_err.contains("[scan] running terraform frontend..."),
                "the cold scan targets the terraform stream: {cold_err}"
            );
            let cold_languages = db_set(&repo.root, language_query);
            for lang in ["terraform", "md", "json"] {
                assert!(
                    cold_languages.contains(lang),
                    "the cold scan publishes the {lang} Language: {cold_languages:?}"
                );
            }
            let last = stored_streams(&repo.root);
            assert_eq!(
                last.keys().cloned().collect::<BTreeSet<_>>(),
                BTreeSet::from([
                    "json".to_string(),
                    "md".to_string(),
                    "misc".to_string(),
                    "terraform".to_string(),
                ]),
                "the cold scan records exactly one whole set per present stream"
            );
            let (last_record, last_facts) = last["terraform"].clone();
            let manifest = Manifest::build(&repo.root);
            let main_oid = |manifest: &Manifest| {
                manifest
                    .entries
                    .get("infra/main.tf")
                    .expect("infra/main.tf is a tracked file")
                    .clone()
            };
            assert_eq!(
                last_record.file_map,
                BTreeMap::from([("infra/main.tf".to_string(), main_oid(&manifest))]),
                "the terraform record's file map is the stream's claimed file"
            );
            assert!(
                last_facts
                    .iter()
                    .any(|r| matches!(r, Record::Struct { name, .. } if name == "variable")),
                "the cold scan records the terraform fact set: {last_facts:?}"
            );

            // The stale-language warning names the recorded triple beside the
            // current values and the differing-file count.
            let expected_warning = |current_sha: &str| {
                format!(
                    "[scan] WARNING: language `terraform` is stale — last successful scan: apg {}, scanner {}, sha {} ({}), 1 file(s) differ (0 added, 1 modified, 0 removed); current: apg {}, scanner 1.2.3, sha {current_sha}",
                    last_record.apg_version,
                    last_record.scanner_version,
                    last_record.git_sha,
                    last_record.scanned_at,
                    env!("CARGO_PKG_VERSION"),
                )
            };
            let assert_failed_unpublished = |out: &std::process::Output, step: &str| {
                let err = String::from_utf8_lossy(&out.stderr).into_owned();
                let head = repo.head_sha();
                assert!(
                    !out.status.success(),
                    "{step}: a failed scanner must exit non-zero: {err}"
                );
                assert!(
                    err.contains("frontend(s) failed to scan (stale facts kept): terraform"),
                    "{step}: the scan names the failed scanner: {err}"
                );
                assert!(
                    err.contains("terraform frontend failed; skipping this language"),
                    "{step}: the failing frontend is reported and skipped: {err}"
                );
                assert!(
                    err.contains(&expected_warning(&head)),
                    "{step}: the stale-language warning names the recorded triple, the current values and the differing-file count: {err}"
                );
                assert_eq!(
                    stored_streams(&repo.root),
                    last,
                    "{step}: a failed scanner writes nothing — the last successful record and fact set stay whole"
                );
                let languages = db_set(&repo.root, language_query);
                assert!(
                    languages.contains("terraform") && !languages.contains("dockerfile"),
                    "{step}: db.lbug rebuilds from the store with no foreign Language: {languages:?}"
                );
                let modules = db_set(&repo.root, "MATCH (n:Module) RETURN n.fqn");
                assert!(
                    modules.contains("terraform.infra") && !modules.contains("dockerfile.scratch"),
                    "{step}: the foreign module never enters the assembled graph: {modules:?}"
                );
            };

            // 2. A changed tree with the scanner failing after partial and
            // foreign lines: nothing publishes and the store stays whole.
            repo.write(
                "infra/main.tf",
                "variable \"name\" {\n  default = \"two\"\n}\n",
            );
            repo.commit_all("terraform edit one");
            let fail_out = scan("fail");
            assert_failed_unpublished(&fail_out, "exit-7 arm");

            // 2b. Rescan the SAME unchanged tree (no edit, no commit): the
            // diverging stored record defeats the unchanged-tree fast path, so
            // the failed language is spawned again and the stale warning
            // re-emitted.
            let fail_retry_out = scan("fail");
            assert_failed_unpublished(&fail_retry_out, "unchanged-tree exit-7 retry arm");
            let fail_retry_err = String::from_utf8_lossy(&fail_retry_out.stderr).into_owned();
            assert!(
                fail_retry_err.contains("[scan] running terraform frontend..."),
                "an unchanged-tree rescan spawns the failed language again: {fail_retry_err}"
            );

            // 3. A further changed tree with the scanner exiting 0 after a
            // valid foreign line and an unparseable line: still nothing writes.
            repo.write(
                "infra/main.tf",
                "variable \"name\" {\n  default = \"three\"\n}\n",
            );
            repo.commit_all("terraform edit two");
            let badjson_out = scan("badjson");
            assert_failed_unpublished(&badjson_out, "bad-json arm");

            // 3b. Rescan the SAME unchanged tree again: the failed language is
            // spawned again and the stale warning re-emitted.
            let badjson_retry_out = scan("badjson");
            assert_failed_unpublished(&badjson_retry_out, "unchanged-tree bad-json retry arm");
            let badjson_retry_err = String::from_utf8_lossy(&badjson_retry_out.stderr).into_owned();
            assert!(
                badjson_retry_err.contains("[scan] running terraform frontend..."),
                "an unchanged-tree rescan spawns the failed language again: {badjson_retry_err}"
            );

            // 4. A further changed tree with the stub clean again: the next
            // scan retries the failed language and replaces its record and
            // fact set wholesale.
            repo.write(
                "infra/main.tf",
                "variable \"name\" {\n  default = \"four\"\n}\n",
            );
            repo.commit_all("terraform edit three");
            let retry = scan("ok2");
            let retry_err = String::from_utf8_lossy(&retry.stderr).into_owned();
            assert!(retry.status.success(), "retry scan: {retry_err}");
            assert!(
                retry_err.contains("[scan] running terraform frontend..."),
                "the next scan targets and retries the failed language: {retry_err}"
            );
            assert!(
                !retry_err.contains("is stale"),
                "the retried stream is no longer stale: {retry_err}"
            );
            let manifest = Manifest::build(&repo.root);
            let retried = stored_streams(&repo.root);
            let (retry_record, retry_facts) = &retried["terraform"];
            assert_eq!(
                retry_record.file_map,
                BTreeMap::from([("infra/main.tf".to_string(), main_oid(&manifest))]),
                "the retry replaces the terraform record's file map"
            );
            assert_eq!(
                retry_record.git_sha,
                repo.head_sha(),
                "the retry records the current scan sha"
            );
            assert!(
                retry_facts
                    .iter()
                    .any(|r| matches!(r, Record::Struct { name, .. } if name == "output"))
                    && !retry_facts
                        .iter()
                        .any(|r| matches!(r, Record::Struct { name, .. } if name == "variable")),
                "the retry replaces the whole fact set: {retry_facts:?}"
            );
            assert!(
                db_set(&repo.root, "MATCH (n:Struct) RETURN n.fqn")
                    .contains("terraform.infra.output"),
                "the retried facts assemble into db.lbug"
            );

            let _ = std::fs::remove_dir_all(&repo.root);
            let _ = std::fs::remove_dir_all(&home);
            let _ = std::fs::remove_dir_all(&fe);
        }
    }

    /// A scanner whose trigger is a dependency file claimed by another stream
    /// keeps its own trigger baseline: when the claiming stream records a
    /// changed trigger path on a run where the triggering scanner fails, the
    /// next scan still targets and retries the failed scanner, and each failed
    /// scan warns that the language is stale — the unchanged tree never takes
    /// the fast path while the trigger divergence remains.
    ///
    /// Scratch repo: `main.go` is claimed by a scripted `gofrontend` stub
    /// (globs `*.go`, triggers `go.mod`) and `go.mod` is claimed by the
    /// structural residual `misc`, beside the real bundled `structfrontend`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/struct frontend/stub frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn failed_scanner_retries_when_trigger_owned_by_another_stream() {
        #[cfg(unix)]
        {
            use apg::cache::FactStore;
            use apg::testutil::{ApgCommand, Repo};
            use std::collections::BTreeMap;
            use std::os::unix::fs::PermissionsExt;

            let stub_script = r#"#!/bin/sh
if [ "$1" = "--list-globs" ]; then
  printf '%s\n' '{"streams":[{"language":"go","globs":["*.go"],"residual":false,"triggers":["go.mod"],"version":"9.9.9","direct-child":false}]}'
  exit 0
fi
if [ "${APG_STUB_MODE:-ok}" = "fail" ]; then
  exit 7
fi
printf '%s\n' '{"type":"module","fqn":"example"}'
printf '%s\n' '{"type":"file","path":"main.go","parent":"example","start_line":1,"end_line":3}'
exit 0
"#;

            let repo = Repo::new("trigger-owned-failed-rescan");
            repo.write("main.go", "package main\n\nfunc main() {}\n");
            repo.write("go.mod", "module example\n\ngo 1.25\n");
            repo.commit_all("fixture");
            let home = std::env::temp_dir().join(format!(
                "apg-trigger-owned-failed-rescan-home-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&home).unwrap();
            let home_s = home.to_string_lossy().into_owned();

            let staged_struct = common::apg_bin()
                .parent()
                .expect("apg binary has a parent")
                .join("frontends")
                .join("structfrontend");
            assert!(
                staged_struct.is_file(),
                "structfrontend is not staged at {} — run `cargo build` first",
                staged_struct.display()
            );
            let fe = std::env::temp_dir().join(format!(
                "apg-trigger-owned-failed-rescan-frontends-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&fe);
            std::fs::create_dir_all(&fe).unwrap();
            std::os::unix::fs::symlink(&staged_struct, fe.join("structfrontend"))
                .expect("symlink the staged structfrontend into the isolated frontends dir");
            let stub = fe.join("gofrontend");
            std::fs::write(&stub, stub_script).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

            let scan = |mode: &str| {
                ApgCommand::new(&["scan", "."])
                    .cwd(&repo.root)
                    .env("HOME", &home_s)
                    .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                    .env("APG_STUB_MODE", mode)
                    .output()
            };
            let stored_trigger_map = |root: &std::path::Path| -> BTreeMap<String, String> {
                let store =
                    FactStore::resolve(&root.join("apg")).expect("resolve the shared fact store");
                store
                    .language_records()
                    .expect("read the stored streams")
                    .into_iter()
                    .find(|(language, _, _)| language == "go")
                    .map(|(_, record, _)| record.trigger_map)
                    .expect("the go stream has a stored record")
            };

            // 1. Clean scan: the go stream records its own trigger baseline.
            let cold = scan("ok");
            let cold_err = String::from_utf8_lossy(&cold.stderr).into_owned();
            assert!(cold.status.success(), "cold scan: {cold_err}");
            let manifest = apg::cache::Manifest::build(&repo.root);
            let mod_oid_1 = manifest
                .entries
                .get("go.mod")
                .expect("go.mod is a tracked file")
                .clone();
            assert_eq!(
                stored_trigger_map(&repo.root),
                BTreeMap::from([("go.mod".to_string(), mod_oid_1.clone())]),
                "the go record carries its own trigger baseline"
            );

            // 2. Edit only the other-stream-owned trigger and fail the go
            // scanner: misc succeeds and records the new go.mod OID, go fails.
            repo.write("go.mod", "module example\n\ngo 1.25\n// edited\n");
            repo.commit_all("go.mod edit");
            let fail = scan("fail");
            let fail_err = String::from_utf8_lossy(&fail.stderr).into_owned();
            assert!(
                !fail.status.success(),
                "failed scan exits non-zero: {fail_err}"
            );
            assert!(
                fail_err.contains("frontend(s) failed to scan (stale facts kept): go"),
                "the scan names the failed scanner: {fail_err}"
            );
            assert!(
                fail_err.contains("[scan] WARNING: language `go` is stale"),
                "the failed go stream warns stale on a trigger-only divergence: {fail_err}"
            );

            // 3. Rescan the SAME unchanged tree with go still failing: go is
            // still targeted and retried (no unchanged-tree fast-path success).
            let retry = scan("fail");
            let retry_err = String::from_utf8_lossy(&retry.stderr).into_owned();
            assert!(
                !retry.status.success(),
                "failed retry exits non-zero: {retry_err}"
            );
            assert!(
                retry_err.contains("[scan] running go frontend..."),
                "the unchanged-tree rescan still spawns the failed go stream: {retry_err}"
            );
            assert!(
                retry_err.contains("[scan] WARNING: language `go` is stale"),
                "the failed retry warns stale again: {retry_err}"
            );
            assert!(
                !retry_err.contains("fast-path"),
                "no fast-path success while the trigger divergence remains: {retry_err}"
            );

            // 4. Rescan with go succeeding: its own trigger baseline catches up.
            let clean = scan("ok");
            let clean_err = String::from_utf8_lossy(&clean.stderr).into_owned();
            assert!(clean.status.success(), "clean retry: {clean_err}");
            assert!(
                !clean_err.contains("is stale"),
                "a successful retry is no longer stale: {clean_err}"
            );
            let mod_oid_2 = apg::cache::Manifest::build(&repo.root)
                .entries
                .get("go.mod")
                .expect("go.mod is a tracked file")
                .clone();
            assert_ne!(mod_oid_1, mod_oid_2, "the go.mod edit moves its OID");
            assert_eq!(
                stored_trigger_map(&repo.root),
                BTreeMap::from([("go.mod".to_string(), mod_oid_2)]),
                "the successful retry records the new trigger baseline"
            );

            let _ = std::fs::remove_dir_all(&repo.root);
            let _ = std::fs::remove_dir_all(&home);
            let _ = std::fs::remove_dir_all(&fe);
        }
    }

    /// A scanner whose only divergence is its `config_digest` — a
    /// `frontends.<lang>` option change in `apg/config.json`, with the stored
    /// file map and trigger baseline matching the snapshot — is targeted and
    /// retried, and when its scanner fails the scan emits the stale-language
    /// warning (the failed-stream verdict covers the config-digest-only case).
    ///
    /// Scratch repo: `main.go` is claimed by a scripted `gofrontend` stub
    /// (globs `*.go`, no triggers) and no other scanner is installed.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/stub frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn failed_scanner_with_only_config_digest_divergence_warns_stale() {
        #[cfg(unix)]
        {
            use apg::testutil::{ApgCommand, Repo};
            use std::os::unix::fs::PermissionsExt;

            let stub_script = r#"#!/bin/sh
if [ "$1" = "--list-globs" ]; then
  printf '%s\n' '{"streams":[{"language":"go","globs":["*.go"],"residual":false,"triggers":[],"version":"9.9.9","direct-child":false}]}'
  exit 0
fi
if [ "${APG_STUB_MODE:-ok}" = "fail" ]; then
  exit 7
fi
printf '%s\n' '{"type":"module","fqn":"example"}'
printf '%s\n' '{"type":"file","path":"main.go","parent":"example","start_line":1,"end_line":3}'
exit 0
"#;

            let repo = Repo::new("config-digest-failed-rescan");
            repo.write("main.go", "package main\n\nfunc main() {}\n");
            repo.commit_all("fixture");
            let home = std::env::temp_dir().join(format!(
                "apg-config-digest-failed-rescan-home-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&home).unwrap();
            let home_s = home.to_string_lossy().into_owned();
            let fe = std::env::temp_dir().join(format!(
                "apg-config-digest-failed-rescan-frontends-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&fe);
            std::fs::create_dir_all(&fe).unwrap();
            let stub = fe.join("gofrontend");
            std::fs::write(&stub, stub_script).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

            let scan = |mode: &str| {
                ApgCommand::new(&["scan", "."])
                    .cwd(&repo.root)
                    .env("HOME", &home_s)
                    .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                    .env("APG_STUB_MODE", mode)
                    .output()
            };
            let stored_go = || {
                FactStore::resolve(&repo.apg_root())
                    .expect("resolve the shared fact store")
                    .language_records()
                    .expect("read the stored streams")
                    .into_iter()
                    .find(|(language, _, _)| language == "go")
                    .map(|(_, record, _)| record)
                    .expect("the go stream has a stored record")
            };

            // 1. Clean scan: the go stream records the empty options digest.
            let cold = scan("ok");
            let cold_err = String::from_utf8_lossy(&cold.stderr).into_owned();
            assert!(cold.status.success(), "cold scan: {cold_err}");
            let before = stored_go();

            // 2. Change only `frontends.go` options: no path the go stream
            // claims and no trigger path changes, so its config digest is the
            // only divergence.
            let cfg_path = repo.root.join("apg/config.json");
            let mut cfg: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
            cfg["frontends"] = serde_json::json!({ "go": { "k": "v" } });
            std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            repo.commit_all("frontends.go options");

            // 3. Failing scan: targeted on the config digest, non-zero, names
            // the failed scanner and warns the language stale with zero
            // differing files.
            let fail = scan("fail");
            let fail_err = String::from_utf8_lossy(&fail.stderr).into_owned();
            assert!(
                !fail.status.success(),
                "failed scan exits non-zero: {fail_err}"
            );
            assert!(
                fail_err.contains("frontend(s) failed to scan (stale facts kept): go"),
                "the scan names the failed scanner: {fail_err}"
            );
            assert!(
                fail_err.contains("[scan] WARNING: language `go` is stale"),
                "the failed config-digest-only stream warns stale: {fail_err}"
            );
            assert!(
                fail_err.contains("0 file(s) differ (0 added, 0 modified, 0 removed)"),
                "the file map and trigger baseline match — only the config digest diverged: {fail_err}"
            );
            assert_eq!(
                stored_go(),
                before,
                "a failed scanner writes nothing — the last successful record stays whole"
            );

            // 4. Rescan the SAME unchanged tree with go still failing: the
            // config digest still differs, so go is retried and warns stale
            // again rather than taking the fast path.
            let retry = scan("fail");
            let retry_err = String::from_utf8_lossy(&retry.stderr).into_owned();
            assert!(
                !retry.status.success(),
                "failed retry exits non-zero: {retry_err}"
            );
            assert!(
                retry_err.contains("[scan] running go frontend..."),
                "the unchanged-tree rescan still spawns the failed go stream: {retry_err}"
            );
            assert!(
                retry_err.contains("[scan] WARNING: language `go` is stale"),
                "the failed retry warns stale again: {retry_err}"
            );
            assert!(
                !retry_err.contains("fast-path"),
                "no fast-path success while the config digest divergence remains: {retry_err}"
            );

            // 5. Rescan with go succeeding: the record takes the new digest and
            // the warning clears.
            let clean = scan("ok");
            let clean_err = String::from_utf8_lossy(&clean.stderr).into_owned();
            assert!(clean.status.success(), "clean retry: {clean_err}");
            assert!(
                !clean_err.contains("is stale"),
                "a successful retry is no longer stale: {clean_err}"
            );
            assert_ne!(
                stored_go().config_digest,
                before.config_digest,
                "the successful retry records the new config digest"
            );

            let _ = std::fs::remove_dir_all(&repo.root);
            let _ = std::fs::remove_dir_all(&home);
            let _ = std::fs::remove_dir_all(&fe);
        }
    }

    /// On the one write-through scan path the scan-level history row is
    /// recorded through `FactStore::record_scan_history` after the frontend
    /// phase, under the same `facts.lock` writer gate. Here another writer
    /// holds `facts.lock` across the go frontend phase, so the history row's
    /// write waits the bounded 30 s store-lock budget and the scan exits
    /// non-zero naming the fact-store contention error — not the failed-frontends
    /// `frontend(s) failed to scan (stale facts kept): go` line — while the
    /// stored go fact set stays intact. After the lock is released a query
    /// still shows the stored go `File main.go` row (the stored facts are
    /// whole, not a code-less graph).
    ///
    /// Scratch repo: `main.go` is claimed by a scripted `gofrontend` stub
    /// (globs `*.go`, triggers `go.mod`), `go.mod` by the structural residual
    /// `misc`, beside the real bundled `structfrontend`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/struct frontend/stub frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn contended_store_lock_during_frontend_phase_keeps_the_stored_facts() {
        #[cfg(unix)]
        {
            use apg::cache::FactStore;
            use apg::testutil::{ApgCommand, Repo};
            use std::os::unix::fs::PermissionsExt;
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};

            let stub_script = r#"#!/bin/sh
if [ "$1" = "--list-globs" ]; then
  printf '%s\n' '{"streams":[{"language":"go","globs":["*.go"],"residual":false,"triggers":["go.mod"],"version":"9.9.9","direct-child":false}]}'
  exit 0
fi
if [ "${APG_STUB_MODE:-ok}" = "fail" ]; then
  : > "$APG_STUB_REQUEST"
  while [ ! -f "$APG_STUB_HELD" ]; do sleep 0.05; done
  exit 7
fi
printf '%s\n' '{"type":"module","fqn":"example"}'
printf '%s\n' '{"type":"file","path":"main.go","parent":"example","start_line":1,"end_line":3}'
exit 0
"#;

            let repo = Repo::new("pipeline-store-threading");
            repo.write("main.go", "package main\n\nfunc main() {}\n");
            repo.write("go.mod", "module example\n\ngo 1.25\n");
            repo.commit_all("fixture");
            let home = std::env::temp_dir().join(format!(
                "apg-pipeline-store-threading-home-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&home).unwrap();
            let home_s = home.to_string_lossy().into_owned();

            let staged_struct = common::apg_bin()
                .parent()
                .expect("apg binary has a parent")
                .join("frontends")
                .join("structfrontend");
            assert!(
                staged_struct.is_file(),
                "structfrontend is not staged at {} — run `cargo build` first",
                staged_struct.display()
            );
            let fe = std::env::temp_dir().join(format!(
                "apg-pipeline-store-threading-frontends-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&fe);
            std::fs::create_dir_all(&fe).unwrap();
            std::os::unix::fs::symlink(&staged_struct, fe.join("structfrontend"))
                .expect("symlink the staged structfrontend into the isolated frontends dir");
            let stub = fe.join("gofrontend");
            std::fs::write(&stub, stub_script).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

            let markers = std::env::temp_dir().join(format!(
                "apg-pipeline-store-threading-markers-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&markers);
            std::fs::create_dir_all(&markers).unwrap();
            let request = markers.join("lock-request");
            let held = markers.join("lock-held");

            let scan = |mode: &str| {
                ApgCommand::new(&["scan", "."])
                    .cwd(&repo.root)
                    .env("HOME", &home_s)
                    .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                    .env("APG_STUB_MODE", mode)
                    .env("APG_STUB_REQUEST", request.to_str().unwrap())
                    .env("APG_STUB_HELD", held.to_str().unwrap())
                    .output()
            };

            // 1. Cold scan: the go stream's fact set lands in the shared store.
            let cold = scan("ok");
            assert!(
                cold.status.success(),
                "cold scan: {}",
                String::from_utf8_lossy(&cold.stderr)
            );
            let lock_path = FactStore::resolve(&repo.apg_root())
                .expect("resolve the shared fact store")
                .root
                .join(apg::cache::store::LOCK_FILE);

            // 2. Hold facts.lock while the pipeline runs: the pipeline must
            // assemble from the store handle the scan already resolved.
            let release = Arc::new(AtomicBool::new(false));
            let release_thread = release.clone();
            let request_thread = request.clone();
            let held_thread = held.clone();
            let lock_thread = std::thread::spawn(move || {
                let started = std::time::Instant::now();
                while !request_thread.exists() {
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(30),
                        "the go stub never asked for the store lock"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&lock_path)
                    .expect("open facts.lock");
                file.try_lock().expect("hold facts.lock");
                std::fs::write(&held_thread, "held").expect("signal the held lock");
                while !release_thread.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                drop(file);
            });

            repo.write("main.go", "package main\n\nfunc main() { println() }\n");
            repo.commit_all("edit main.go");
            let contended = scan("fail");
            release.store(true, Ordering::SeqCst);
            lock_thread.join().expect("lock thread");
            let err = String::from_utf8_lossy(&contended.stderr).into_owned();
            assert!(
                !contended.status.success(),
                "the contended scan exits non-zero: {err}"
            );
            assert!(
                err.contains("is held by another writer")
                    && err.contains("for the write lock (budget 30s)"),
                "the scan names the fact-store contention: {err}"
            );
            assert!(
                !err.contains("frontend(s) failed to scan (stale facts kept)"),
                "the store contention fails the scan before the failed-frontends line: {err}"
            );

            // The stored go fact set is whole: the contended scan failed before
            // writing anything, so its last successful facts survive.
            let go_facts = FactStore::resolve(&repo.apg_root())
                .expect("resolve the shared fact store")
                .language_facts("go")
                .expect("read the stored go facts");
            assert!(
                go_facts.iter().any(|record| matches!(
                    record,
                    apg::schema::Record::File { path, .. } if path == "main.go"
                )),
                "the stored go fact set survives intact: {go_facts:?}"
            );

            // The graph still shows the stored go facts.
            let out = ApgCommand::new(&[
                "query",
                "--json",
                "MATCH (f:File) RETURN f.fqn ORDER BY f.fqn",
            ])
            .cwd(&repo.root)
            .env("HOME", &home_s)
            .output();
            assert!(
                out.status.success(),
                "query: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let rows: Vec<serde_json::Value> =
                serde_json::from_slice(&out.stdout).expect("json rows");
            let files: Vec<String> = rows
                .iter()
                .filter_map(|r| r["f.fqn"].as_str().map(str::to_string))
                .collect();
            assert!(
                files.iter().any(|f| f == "main.go"),
                "the graph keeps the stored go File fact (a code-less graph drops it): {files:?}"
            );

            let _ = std::fs::remove_dir_all(&repo.root);
            let _ = std::fs::remove_dir_all(&home);
            let _ = std::fs::remove_dir_all(&fe);
            let _ = std::fs::remove_dir_all(&markers);
        }
    }

    /// Delta scaling on a real scratch repo (candidate binary only) over the
    /// write-through per-stream record and fact-set store: at a FIXED
    /// tracked-file scale, both a one-file and a wider (several-file) committed
    /// post-commit rescan finish under a fixed wall bound (a serial-pass noise
    /// tolerance documented on `WALL_BOUND_MS`), and the `ingest-assembly`
    /// phase does not grow with delta width — the store-driven full assembly
    /// reads every stream's stored record and standard fact set, and the
    /// spawned go frontend's emitted stream (all ten Go files in both rescans)
    /// is written through wholesale, so the assembly has no delta term. The
    /// changed-tree scan targets ONLY the go stream: the misc `go.mod` and
    /// `.gitignore` stream's stored file map matches the snapshot, so it is
    /// skipped and its stored fact set is assembled as-is from the store. Both
    /// rescans publish through the one full bulk load (`graph (full load):` /
    /// `[load] writing parquet load files`, rebuilt on the session's held
    /// connection) and equal a `--force` rebuild of the SAME tree on every
    /// table, row for row with multiplicity (only `Scan.scanned_at` is
    /// normalised); a `--force` scan runs a from-scratch in-process full load
    /// (`[load] Database::new`) and re-emits every stream in play into the same
    /// store. The measured figures are printed on one stable, greppable line
    /// for the gate report to quote. Self-contained
    /// (`global.constraint.self-contained-tests`): scratch `/tmp` repo only.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/go frontend/fact store/db.lbug); run via cargo test-e2e"]
    fn delta_scaling_bounds_and_assembly_flatness_on_a_scratch_repo() {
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
        let db_path = repo.root.join("apg/.trans/db.lbug");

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

        // Every stored stream's per-stream record and standard fact set.
        type Stream = (apg::cache::LanguageRecord, Vec<apg::schema::Record>);
        let stored_streams = |root: &std::path::Path| -> BTreeMap<String, Stream> {
            let store =
                FactStore::resolve(&root.join("apg")).expect("resolve the shared fact store");
            store
                .language_records()
                .expect("read the stored streams")
                .into_iter()
                .map(|(language, record, facts)| (language, (record, facts)))
                .collect()
        };

        // The targeted scan's database must equal a `--force` rebuild of the
        // SAME tree on every table, row for row with multiplicity; the forced
        // rebuild re-emits every stream in play through the per-stream store.
        let assert_force_equal = |label: &str| -> u64 {
            let targeted = every_table_snapshot(&db_path);
            let (_, _, force_db_ns, force_err) = scan(&["scan", ".", "--force"]);
            assert!(
                force_err.contains("graph (full load):")
                    && force_err.contains("[load] Database::new"),
                "{label}: --force must run the from-scratch in-process full load: {force_err}"
            );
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
                "{label}: the store-assembled scan's database must equal a --force rebuild on every \
                 table; {} discrepanc(ies):\n{}",
                discrepancies.len(),
                discrepancies.join("\n")
            );
            force_db_ns
        };

        // The cold full scan: no previous database, so it runs the in-process
        // full load and records the baseline per-stream record and fact-set
        // store the rescans diff against.
        let (_, _, _, cold_err) = scan(&["scan", "."]);
        assert!(
            cold_err.contains("graph (full load):") && cold_err.contains("[load] Database::new"),
            "the cold scan must be a from-scratch full load: {cold_err}"
        );
        let cold_stored = stored_streams(&repo.root);
        assert_eq!(
            cold_stored.keys().cloned().collect::<BTreeSet<_>>(),
            BTreeSet::from(["go".to_string(), "misc".to_string()]),
            "the cold scan records exactly one record and standard fact set per present stream"
        );
        assert_eq!(
            cold_stored["go"]
                .0
                .file_map
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            (0..TRACKED_FILES)
                .map(|i| format!("src/f{i}.go"))
                .collect::<BTreeSet<_>>(),
            "the go record's file map is the stream's claimed files"
        );

        // A ONE-FILE committed delta (a body-only edit: no signature change).
        repo.write("src/f0.go", "package src\n\nfunc F0() int { return 100 }\n");
        repo.commit_all("one-file delta");
        let (one_wall_ms, one_asm_ns, one_db_ns, one_err) = scan(&["scan", "."]);
        assert_eq!(
            spawns(&one_err),
            vec!["go".to_string()],
            "a one-file Go edit targets only the go stream: {one_err}"
        );
        assert!(
            one_err.contains("graph (full load):")
                && one_err.contains("[load] writing parquet load files")
                && one_err.contains("[load] db.lbug rebuilt on the session's held connection"),
            "a committed one-file Go delta must run the one full-store assembly and bulk load: {one_err}"
        );
        let one_stored = stored_streams(&repo.root);
        assert_eq!(
            one_stored["misc"], cold_stored["misc"],
            "the skipped misc stream's stored record and fact set stay untouched"
        );
        assert_ne!(
            one_stored["go"].0.file_map, cold_stored["go"].0.file_map,
            "the go stream's record picks up the edited file's content OID"
        );
        assert_eq!(
            one_stored.keys().cloned().collect::<BTreeSet<_>>(),
            cold_stored.keys().cloned().collect::<BTreeSet<_>>(),
            "the per-stream store holds one whole record and fact set per stream"
        );

        // (1) The one-file edit finishes under the fixed wall bound.
        assert!(
            one_wall_ms < WALL_BOUND_MS,
            "one-file delta wall {one_wall_ms}ms must be under {WALL_BOUND_MS}ms"
        );

        // Every-table equivalence against a `--force` rebuild of the one-file
        // tree over the per-stream record/fact-set store.
        let one_force_db_ns = assert_force_equal("one-file delta");

        // A WIDE committed delta: several files changed in one commit, at the
        // SAME tracked-file scale (so the only variable is delta width).
        for i in 1..=WIDE_DELTA_FILES {
            repo.write(
                &format!("src/f{i}.go"),
                &format!("package src\n\nfunc F{i}() int {{ return {} }}\n", 1000 + i),
            );
        }
        repo.commit_all("wide delta");
        let before_wide = stored_streams(&repo.root);
        let (wide_wall_ms, wide_asm_ns, wide_db_ns, wide_err) = scan(&["scan", "."]);
        assert_eq!(
            spawns(&wide_err),
            vec!["go".to_string()],
            "a wide Go edit targets only the go stream: {wide_err}"
        );
        assert!(
            wide_err.contains("graph (full load):")
                && wide_err.contains("[load] writing parquet load files")
                && wide_err.contains("[load] db.lbug rebuilt on the session's held connection"),
            "a committed wide Go delta must run the one full-store assembly and bulk load: {wide_err}"
        );
        let after_wide = stored_streams(&repo.root);
        assert_eq!(
            after_wide["misc"], before_wide["misc"],
            "the skipped misc stream's stored record and fact set stay untouched"
        );
        assert_ne!(
            after_wide["go"].0.file_map, before_wide["go"].0.file_map,
            "the go stream's record picks up the wide edit's content OIDs"
        );

        // (1) The wide delta finishes under the fixed wall bound.
        assert!(
            wide_wall_ms < WALL_BOUND_MS,
            "wide delta wall {wide_wall_ms}ms must be under {WALL_BOUND_MS}ms"
        );

        // (2) The store-driven full assembly has NO delta term: at a fixed
        // tracked-file scale the spawned go frontend's emitted stream (all ten
        // Go files in both rescans) drives `ingest-assembly`, so a six-file
        // rescan must not grow it proportionally to delta width (6x). Allow a
        // 2x + 2 ms bracket for scheduling noise; the point is no width growth.
        let assembly_cap_ns = one_asm_ns.saturating_mul(2).saturating_add(2_000_000);
        assert!(
            wide_asm_ns <= assembly_cap_ns,
            "ingest-assembly must not grow with delta width: one={one_asm_ns}ns wide={wide_asm_ns}ns (cap {assembly_cap_ns}ns)"
        );

        // Every-table equivalence against a `--force` rebuild of the wide tree
        // over the per-stream record/fact-set store.
        let wide_force_db_ns = assert_force_equal("wide delta");

        // (3) Both rescans ran the store-driven full assembly and bulk load,
        // each `--force` scan ran the from-scratch full load. Print all figures.
        println!(
            "delta scaling: one_file_wall_ms={one_wall_ms} wide_wall_ms={wide_wall_ms} \
             one_assembly_ns={one_asm_ns} wide_assembly_ns={wide_asm_ns} \
             rescan_db_load_ns={one_db_ns} force_db_load_ns={one_force_db_ns} \
             wide_rescan_db_load_ns={wide_db_ns} wide_force_db_load_ns={wide_force_db_ns}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The one scan path reads every stored fact set: an unchanged-tree scan
    /// fails on a stored fact row that no longer decodes (no fast-path
    /// success), while the facade's metadata read carries every record field
    /// (the stored `trigger_map` included) without touching the fact rows and
    /// `language_facts` decodes one stream on demand. The paired record+fact
    /// read and `language_facts` still fail on the corrupt row, so the
    /// metadata-only pass is non-vacuous.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch /tmp repo/spawned apg/redb store); run via cargo test-e2e"]
    fn unchanged_tree_fast_path_reads_no_stored_facts() {
        use apg::cache::{FACTS_DB, FactStore};
        use apg::testutil::{ApgCommand, Repo, apg_bin};

        let repo = Repo::new("fast-path-metadata-only");
        repo.write("README.md", "# scratch\n");
        repo.write("data.json", "{\"a\": 1}\n");
        repo.commit_all("fixture");
        assert!(repo.is_clean(), "the fixture tree must be clean");
        let home = std::env::temp_dir().join(format!(
            "apg-fast-path-metadata-only-home-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let staged_struct = apg_bin()
            .parent()
            .expect("apg binary has a parent")
            .join("frontends")
            .join("structfrontend");
        assert!(
            staged_struct.is_file(),
            "structfrontend is not staged at {} — run `cargo build` first",
            staged_struct.display()
        );
        let fe = std::env::temp_dir().join(format!(
            "apg-fast-path-metadata-only-frontends-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&fe);
        std::fs::create_dir_all(&fe).unwrap();
        std::os::unix::fs::symlink(&staged_struct, fe.join("structfrontend"))
            .expect("symlink the staged structfrontend into the isolated frontends dir");
        let scan = |args: &[&str]| -> std::process::Output {
            ApgCommand::new(args)
                .cwd(&repo.root)
                .env("HOME", &home_s)
                .env("APG_FRONTEND_DIR", fe.to_str().unwrap())
                .output()
        };

        // 1. The cold scan writes each structural stream's record and fact set.
        let cold = scan(&["scan", "."]);
        assert!(
            cold.status.success(),
            "cold scan: {}",
            String::from_utf8_lossy(&cold.stderr)
        );

        // The facade's metadata read pairs every record with the full paired
        // read's record (field for field), and the per-stream fact read
        // reproduces the paired read's facts.
        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
        let mut metas: Vec<(String, apg::cache::LanguageRecord)> = store
            .language_record_metas()
            .expect("read the stored record metadata");
        let mut paired = store.language_records().expect("read the stored streams");
        metas.sort_by(|a, b| a.0.cmp(&b.0));
        paired.sort_by(|a, b| a.0.cmp(&b.0));
        assert!(!metas.is_empty(), "the cold scan stored stream records");
        assert_eq!(
            metas,
            paired
                .iter()
                .map(|(language, record, _)| (language.clone(), record.clone()))
                .collect::<Vec<_>>(),
            "the metadata-only read carries every record field"
        );
        for (language, _, facts) in &paired {
            assert_eq!(
                &store
                    .language_facts(language)
                    .expect("read one stream's facts"),
                facts,
                "language_facts({language}) equals the paired read's facts"
            );
        }
        drop(store);

        // 2. Corrupt one stored stream's fact row (its key prefix is the
        // stream id, then a NUL byte): any fact-reading path fails on it from
        // here on.
        let facts_db = repo.root.join(".git/apg").join(FACTS_DB);
        let corrupt_language = {
            use redb::ReadableTable;
            let db = redb::Database::builder()
                .set_concurrency_mode(redb::ConcurrencyMode::MultiWriter)
                .open(&facts_db)
                .expect("open the fact store database");
            let txn = db.begin_write().expect("begin a raw write");
            let corrupt_language = {
                let mut table = txn
                    .open_table(redb::TableDefinition::<&[u8], &str>::new("language_facts"))
                    .expect("open the language facts table");
                let bad_key: Vec<u8> = {
                    let mut iter = table.iter().expect("iterate the language facts table");
                    let (key, _value) = iter
                        .next()
                        .expect("the cold scan stored at least one fact row")
                        .expect("read a language fact row");
                    key.value().to_vec()
                };
                let language = String::from_utf8(
                    bad_key
                        .iter()
                        .copied()
                        .take_while(|byte| *byte != 0)
                        .collect::<Vec<u8>>(),
                )
                .expect("the fact key's stream id is UTF-8");
                table
                    .insert(bad_key.as_slice(), "not a fact record")
                    .expect("corrupt one fact row");
                language
            };
            txn.commit().expect("commit the corrupt fact row");
            corrupt_language
        };

        // 3. Non-vacuity: the corrupt row fails the paired record+fact read
        // and the per-stream fact read of its stream, while the metadata-only
        // read still succeeds without touching it.
        let store = FactStore::resolve(&repo.apg_root()).expect("resolve the shared fact store");
        assert!(
            store.language_record_metas().is_ok(),
            "the metadata-only read does not touch the corrupt fact row"
        );
        assert!(
            store.language_facts(&corrupt_language).is_err(),
            "language_facts({corrupt_language}) fails on the corrupt fact row"
        );
        assert!(
            store.language_records().is_err(),
            "the paired record+fact read fails on the corrupt fact row"
        );
        drop(store);

        // 4. An unchanged-tree scan takes the one scan path and reads every
        // stored fact set, so the undecodable row fails it — no fast-path
        // success.
        let noop = scan(&["scan", "."]);
        let noop_err = String::from_utf8_lossy(&noop.stderr).into_owned();
        assert!(
            !noop.status.success(),
            "an unchanged-tree scan must read the stored fact sets and fail on the undecodable fact row: {noop_err}"
        );
        assert!(
            !noop_err.contains("[scan] fast-path"),
            "the unchanged-tree scan must not report a fast path: {noop_err}"
        );

        let _ = std::fs::remove_dir_all(&repo.root);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&fe);
    }
}
