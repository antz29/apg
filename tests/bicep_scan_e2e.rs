//! Phase-03 task-13 / phase-06 task-1 (e2e): `apg scan` over Bicep scratch
//! repos, driven through the CANDIDATE binary — never the apg repo. Every
//! fixture uses Azure (`Microsoft.Storage`) naming. The declarations cover the
//! frontend's whole surface: imports, types, funcs, resources (`existing`,
//! children, decorators, spreads, built-in context values), params (`typed`,
//! resource-typed), vars (`typed`, lambda), outputs, modules (local, ARM,
//! registry, missing), `using` (`none` and a path) and `extends`. Every test is
//! `#[ignore]`d and runs through `cargo test-e2e`; the staged `bicepfrontend` is
//! required (a missing frontend fails the scan, as the terraform e2e does).

mod common;

use common::{ApgCommand, Repo, wt_commit};
use std::path::{Path, PathBuf};
use std::process::Output;

/// Writes the backlog item whose id is the project name into the already-inited
/// local layout (gitignored + untracked) so `apg project start <id>` claims it
/// with no extra commit.
fn seed_start_item(dir: &Path, id: &str) {
    let backlog = dir.join("apg").join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{id}.md")),
        format!("---\nstate: now\nrank: 10\n---\n{id} body\n"),
    )
    .unwrap();
}

/// The language id the whole-base scan roots Bicep under.
const LANG: &str = "bicep";

/// The layout config the fixture commits: the test/generated/external globs
/// the Bicep paths need. A present `apg/config.json` replaces the built-in
/// code-type defaults, so the globs carry the types.
const CONFIG_JSON: &str = concat!(
    "{\"default\":\"src\",\"types\":[",
    "{\"name\":\"test\",\"globs\":[\"**/tests/**\"]},",
    "{\"name\":\"generated\",\"globs\":[\"**/gen/**\"]},",
    "{\"name\":\"external\",\"globs\":[\"**/vendor/**\"]}",
    "],\"version\":\"",
    env!("CARGO_PKG_VERSION"),
    "\"}\n",
);

/// The claimed Bicep files of [`bicep_fixture`], repo-relative.
const BICEP_FILES: &[&str] = &[
    "main.bicep",
    "net.bicep",
    "shared/store.bicep",
    "params/dev.bicepparam",
    "legacy.bicep",
    "broken.bicep",
    "tests/smoke.bicep",
    "gen/gen.bicep",
    "vendor/v.bicep",
    "conformance.bicep",
    "dup.bicep",
    "params/base.bicepparam",
    "params/none.bicepparam",
];

const MAIN_BICEP: &str = r#"import {skuName} from './shared/store.bicep'
param location string = 'westeurope'
param sku skuName = 'Standard_LRS'
func prefixed(name string) string => '${name}stg'
func storage(name string) string => prefixed(name)
resource stg 'Microsoft.Storage/storageAccounts@2023-01-01' = {
  name: storage('demo')
  location: location
  sku: {
    name: sku
  }
  kind: 'StorageV2'
}
module net './net.bicep' = {
  name: 'net'
  params: {
    location: location
  }
}
output id string = stg.id
"#;

const NET_BICEP: &str = r#"param location string
resource vnet 'Microsoft.Network/virtualNetworks@2023-04-01' = {
  name: 'vnet'
  location: location
}
"#;

const STORE_BICEP: &str = r#"type skuName = 'Standard_LRS' | 'Standard_GRS'
resource store 'Microsoft.Storage/storageAccounts@2023-01-01' = {
  name: 'store'
  location: 'westeurope'
  kind: 'StorageV2'
}
"#;

const PARAMS_DEV: &str = r#"using '../main.bicep'
param location = 'westeurope'
param sku = 'Standard_LRS'
"#;

const LEGACY_BICEP: &str = r#"module arm './arm/template.json' = {
  name: 'arm'
}
"#;

const ARM_JSON: &str = "{\"resources\": []}\n";

const SMOKE_BICEP: &str = r#"resource smoke 'Microsoft.Storage/storageAccounts@2023-01-01' = {
  name: 'smoke'
}
"#;

const GEN_BICEP: &str = r#"resource g 'Microsoft.Network/virtualNetworks@2023-04-01' = {
  name: 'g'
}
"#;

const VENDOR_BICEP: &str = r#"resource v 'Microsoft.Network/virtualNetworks@2023-04-01' = {
  name: 'v'
}
"#;

/// A syntax error: the resource body is never closed.
const BROKEN_BICEP: &str =
    "resource broken 'Microsoft.Storage/storageAccounts@2023-01-01' = {\n  name: 'x'\n";

/// The conformance surface in one file: a decorated resource-typed param, a
/// spread of a var, a lambda var, a typed var, an `existing` resource, a child
/// resource reached through `::`, built-in `az`/`resourceGroup()`/`deployment()`
/// context values, a registry module and a missing local module.
const CONFORMANCE_BICEP: &str = r#"@description('the storage account to reuse')
param storage resource 'Microsoft.Storage/storageAccounts@2023-01-01'

var commonTags = {
  env: resourceGroup().name
}

var typedTags string = 'owner'

var doubled = (n) => n * 2

resource parent 'Microsoft.Web/serverfarms@2023-01-01' = {
  name: 'plan'
  location: resourceGroup().location
  tags: {
    ...commonTags
    owner: deployment().name
  }
  resource child 'Microsoft.Web/sites/slots@2023-01-01' = {
    name: 'slot'
  }
}

resource existingRes 'Microsoft.Storage/storageAccounts@2023-01-01' existing = {
  name: 'shared'
}

resource consumer 'Microsoft.Web/sites@2023-01-01' = {
  name: 'web'
  location: az.resourceGroup().location
  properties: {
    serverFarmId: parent::child
  }
}

module reg 'br:mcr.microsoft.com/bicep/avm/res/storage:1.0.0' = {
  name: 'reg'
}

module gone './gone.bicep' = {
  name: 'gone'
}

output storageOutput resource 'Microsoft.Storage/storageAccounts@2023-01-01' = existingRes
"#;

/// A duplicate declaration: the first wins, the second is one stderr diagnostic.
const DUP_BICEP: &str = r#"param dup string = 'first'
param dup string = 'second'
"#;

const BASE_BICEPPARAM: &str = r#"param sku = 'Standard_LRS'
"#;

/// `using none` (no file edge) beside an `extends` of a local parameter file.
const NONE_BICEPPARAM: &str = r#"using none
extends './base.bicepparam'
param location = 'westeurope'
"#;

/// The root-and-subdirectory Azure Bicep fixture: an import, a user-defined
/// type, funcs with a call, a local and an ARM `.json` module target, a
/// `.bicepparam` `using`, a syntax error, `tests`/`gen`/`vendor` directories,
/// and the phase-06 conformance file plus its duplicate and parameter files.
fn bicep_fixture() -> Vec<(&'static str, &'static str)> {
    vec![
        ("main.bicep", MAIN_BICEP),
        ("net.bicep", NET_BICEP),
        ("shared/store.bicep", STORE_BICEP),
        ("params/dev.bicepparam", PARAMS_DEV),
        ("legacy.bicep", LEGACY_BICEP),
        ("arm/template.json", ARM_JSON),
        ("broken.bicep", BROKEN_BICEP),
        ("tests/smoke.bicep", SMOKE_BICEP),
        ("gen/gen.bicep", GEN_BICEP),
        ("vendor/v.bicep", VENDOR_BICEP),
        ("conformance.bicep", CONFORMANCE_BICEP),
        ("dup.bicep", DUP_BICEP),
        ("params/base.bicepparam", BASE_BICEPPARAM),
        ("params/none.bicepparam", NONE_BICEPPARAM),
        ("apg/config.json", CONFIG_JSON),
        ("README.md", "# scratch\n"),
    ]
}

/// Every expected Bicep Struct as `(fqn, repo-relative path)`.
const EXPECTED_STRUCTS: &[(&str, &str)] = &[
    ("bicep.main.bicep.import.skuName", "main.bicep"),
    ("bicep.main.bicep.param.location", "main.bicep"),
    ("bicep.main.bicep.param.sku", "main.bicep"),
    ("bicep.main.bicep.resource.stg", "main.bicep"),
    ("bicep.main.bicep.module.net", "main.bicep"),
    ("bicep.main.bicep.output.id", "main.bicep"),
    ("bicep.net.bicep.param.location", "net.bicep"),
    ("bicep.net.bicep.resource.vnet", "net.bicep"),
    (
        "bicep.shared/store.bicep.type.skuName",
        "shared/store.bicep",
    ),
    (
        "bicep.shared/store.bicep.resource.store",
        "shared/store.bicep",
    ),
    ("bicep.params/dev.bicepparam.using", "params/dev.bicepparam"),
    (
        "bicep.params/dev.bicepparam.param.location",
        "params/dev.bicepparam",
    ),
    (
        "bicep.params/dev.bicepparam.param.sku",
        "params/dev.bicepparam",
    ),
    ("bicep.legacy.bicep.module.arm", "legacy.bicep"),
    (
        "bicep.tests/smoke.bicep.resource.smoke",
        "tests/smoke.bicep",
    ),
    ("bicep.gen/gen.bicep.resource.g", "gen/gen.bicep"),
    ("bicep.vendor/v.bicep.resource.v", "vendor/v.bicep"),
    ("bicep.conformance.bicep.param.storage", "conformance.bicep"),
    (
        "bicep.conformance.bicep.var.commonTags",
        "conformance.bicep",
    ),
    ("bicep.conformance.bicep.var.typedTags", "conformance.bicep"),
    ("bicep.conformance.bicep.var.doubled", "conformance.bicep"),
    (
        "bicep.conformance.bicep.resource.parent",
        "conformance.bicep",
    ),
    (
        "bicep.conformance.bicep.resource.parent.child",
        "conformance.bicep",
    ),
    (
        "bicep.conformance.bicep.resource.existingRes",
        "conformance.bicep",
    ),
    (
        "bicep.conformance.bicep.resource.consumer",
        "conformance.bicep",
    ),
    ("bicep.conformance.bicep.module.reg", "conformance.bicep"),
    ("bicep.conformance.bicep.module.gone", "conformance.bicep"),
    (
        "bicep.conformance.bicep.output.storageOutput",
        "conformance.bicep",
    ),
    ("bicep.dup.bicep.param.dup", "dup.bicep"),
    (
        "bicep.params/base.bicepparam.param.sku",
        "params/base.bicepparam",
    ),
    (
        "bicep.params/none.bicepparam.using",
        "params/none.bicepparam",
    ),
    (
        "bicep.params/none.bicepparam.extends",
        "params/none.bicepparam",
    ),
    (
        "bicep.params/none.bicepparam.param.location",
        "params/none.bicepparam",
    ),
];

/// Every expected Bicep Function as `(fqn, repo-relative path)`.
const EXPECTED_FUNCTIONS: &[(&str, &str)] = &[
    ("bicep.main.bicep.func.prefixed", "main.bicep"),
    ("bicep.main.bicep.func.storage", "main.bicep"),
];

/// Every `(module, file)` Contains pair the fixture must produce: a Bicep
/// file's module is named by its repo-relative path.
const MODULE_FILES: &[(&str, &str)] = &[
    ("bicep.main.bicep", "main.bicep"),
    ("bicep.net.bicep", "net.bicep"),
    ("bicep.shared/store.bicep", "shared/store.bicep"),
    ("bicep.params/dev.bicepparam", "params/dev.bicepparam"),
    ("bicep.legacy.bicep", "legacy.bicep"),
    ("bicep.broken.bicep", "broken.bicep"),
    ("bicep.tests/smoke.bicep", "tests/smoke.bicep"),
    ("bicep.gen/gen.bicep", "gen/gen.bicep"),
    ("bicep.vendor/v.bicep", "vendor/v.bicep"),
    ("bicep.conformance.bicep", "conformance.bicep"),
    ("bicep.dup.bicep", "dup.bicep"),
    ("bicep.params/base.bicepparam", "params/base.bicepparam"),
    ("bicep.params/none.bicepparam", "params/none.bicepparam"),
];

/// Every Struct-to-Struct `uses` the fixture must produce: the import binds
/// the exported type, a param's type names the import, resources and the
/// module read params, and the output reads the resource.
const USES: &[(&str, &str)] = &[
    (
        "bicep.main.bicep.import.skuName",
        "bicep.shared/store.bicep.type.skuName",
    ),
    (
        "bicep.main.bicep.param.sku",
        "bicep.main.bicep.import.skuName",
    ),
    (
        "bicep.main.bicep.resource.stg",
        "bicep.main.bicep.param.location",
    ),
    (
        "bicep.main.bicep.resource.stg",
        "bicep.main.bicep.param.sku",
    ),
    (
        "bicep.main.bicep.module.net",
        "bicep.main.bicep.param.location",
    ),
    (
        "bicep.main.bicep.output.id",
        "bicep.main.bicep.resource.stg",
    ),
    (
        "bicep.net.bicep.resource.vnet",
        "bicep.net.bicep.param.location",
    ),
    (
        "bicep.conformance.bicep.resource.parent",
        "bicep.conformance.bicep.var.commonTags",
    ),
    (
        "bicep.conformance.bicep.resource.consumer",
        "bicep.conformance.bicep.resource.parent.child",
    ),
    (
        "bicep.conformance.bicep.output.storageOutput",
        "bicep.conformance.bicep.resource.existingRes",
    ),
];

/// Every Function-to-Function `calls` the fixture must produce.
const CALLS: &[(&str, &str)] = &[(
    "bicep.main.bicep.func.storage",
    "bicep.main.bicep.func.prefixed",
)];

/// The `code_type` of each Struct the fixture pins (a `tests/` Struct is
/// `test`, a `gen/` one `generated`, a `vendor/` one `external`).
const CODE_TYPES: &[(&str, &str)] = &[
    ("bicep.main.bicep.resource.stg", "src"),
    ("bicep.tests/smoke.bicep.resource.smoke", "test"),
    ("bicep.gen/gen.bicep.resource.g", "generated"),
    ("bicep.vendor/v.bicep.resource.v", "external"),
];

/// A scratch repo with `files` committed (no `apg init`, scan or project).
fn bicep_repo(tag: &str, files: &[(&str, &str)]) -> Repo {
    let repo = Repo::new(tag);
    for (rel, text) in files {
        repo.write(rel, text);
    }
    repo.commit_all("bicep fixture");
    repo
}

/// Runs `apg scan .` with `args` in `repo`; returns the output and its stderr
/// text (the `Languages:` line and the `[scan]`/`[load]` decisions).
fn scan(repo: &Repo, args: &[&str]) -> (Output, String) {
    let mut full = vec!["scan", "."];
    full.extend_from_slice(args);
    let out = ApgCommand::new(&full).cwd(&repo.root).output();
    let log = String::from_utf8_lossy(&out.stderr).to_string();
    (out, log)
}

/// The `Languages:` list the scan logged.
fn languages(log: &str) -> Vec<String> {
    log.lines()
        .find_map(|l| l.strip_prefix("Languages: "))
        .map(|l| l.split(", ").map(str::to_string).collect())
        .unwrap_or_default()
}

/// Runs a read-only Cypher through `apg query --json` in `dir`.
fn rows(dir: &Path, cypher: &str) -> Vec<serde_json::Value> {
    let out = ApgCommand::new(&["query", "--json", cypher])
        .cwd(dir)
        .output();
    assert!(
        out.status.success(),
        "query {cypher}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json rows")
}

/// Each row as two string columns `(a, b)`.
fn pairs(dir: &Path, cypher: &str, a: &str, b: &str) -> Vec<(String, String)> {
    let cell = |r: &serde_json::Value, c: &str| r[c].as_str().unwrap_or_default().to_string();
    rows(dir, cypher)
        .iter()
        .map(|r| (cell(r, a), cell(r, b)))
        .collect()
}

/// Each row as its columns joined with spaces, JSON-encoded, for the parity
/// graph comparisons.
fn json_lines(dir: &Path, cypher: &str) -> Vec<String> {
    rows(dir, cypher)
        .iter()
        .map(|r| {
            r.as_object()
                .expect("row object")
                .values()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// Every Struct-to-File Uses edge as sorted `(struct, file, compact-JSON
/// properties)`.
fn file_edges(dir: &Path) -> Vec<(String, String, String)> {
    let mut edges: Vec<_> = rows(
        dir,
        "MATCH (s:Struct)-[r:Uses]->(f:File) RETURN s.fqn, f.fqn, r.properties",
    )
    .iter()
    .map(|r| {
        let props = match &r["r.properties"] {
            serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| s.clone()),
            v => v.to_string(),
        };
        (
            r["s.fqn"].as_str().unwrap_or_default().to_string(),
            r["f.fqn"].as_str().unwrap_or_default().to_string(),
            props,
        )
    })
    .collect();
    edges.sort();
    edges
}

/// The Struct-to-File Uses the fixture must produce: the import's module file,
/// the root `module net` target, the `.bicepparam` `using` of `main.bicep`
/// (`../` normalised against `params/`), the `extends` of `params/base.bicepparam`
/// (`./` normalised against `params/`; `using none` draws none), and the ARM
/// `.json` module target — its File comes from the always-on structural json
/// stream, so it is present in the whole-base scan.
fn expected_file_edges() -> Vec<(String, String, String)> {
    let e =
        |s: &str, f: &str, k: &str| (s.to_string(), f.to_string(), format!(r#"{{"kind":"{k}"}}"#));
    let mut edges = vec![
        e(
            "bicep.main.bicep.import.skuName",
            "shared/store.bicep",
            "import",
        ),
        e("bicep.main.bicep.module.net", "net.bicep", "module"),
        e("bicep.params/dev.bicepparam.using", "main.bicep", "using"),
        e(
            "bicep.params/none.bicepparam.extends",
            "params/base.bicepparam",
            "extends",
        ),
        e(
            "bicep.legacy.bicep.module.arm",
            "arm/template.json",
            "module",
        ),
    ];
    edges.sort();
    edges
}

/// True only when the scan's `[load]` line ends in `full load skipped`.
fn spliced(log: &str) -> bool {
    log.lines()
        .any(|l| l.contains("[load]") && l.trim_end().ends_with("full load skipped"))
}

/// The staged `bicepfrontend` the candidate spawns
/// (`<profile>/frontends/bicepfrontend`), resolved from `testutil::apg_bin()`.
/// Fails loudly naming the build when it is absent.
fn bicep_frontend_bin() -> PathBuf {
    let dir = common::apg_bin()
        .parent()
        .expect("apg binary has a parent")
        .join("frontends");
    let bin = ["bicepfrontend", "bicepfrontend.exe"]
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file());
    bin.unwrap_or_else(|| {
        panic!(
            "bicepfrontend not staged in {} — build it first: cargo build",
            dir.display()
        )
    })
}

/// A `.bicep`/`.bicepparam` File test on `v`, in any case.
fn bicep_file(v: &str) -> String {
    format!("(lower({v}.fqn) ENDS WITH '.bicep' OR lower({v}.fqn) ENDS WITH '.bicepparam')")
}

/// The whole Bicep graph as sorted lines: `bicep.` Module/Struct/Function
/// nodes, Bicep Files, the `bicep` Language, and every Contains/Calls/Uses/
/// UnresolvedUse edge touching that set.
fn bicep_graph(dir: &Path) -> Vec<String> {
    let from = |rel: &str, v: &str| {
        format!("EXISTS {{ MATCH (p)-[:{rel}]->({v}) WHERE p.fqn STARTS WITH 'bicep.' }}")
    };
    let in_set = |v: &str| {
        format!(
            "((label({v}) IN ['Module','Struct','Function'] AND {v}.fqn STARTS WITH 'bicep.')
              OR (label({v}) = 'File' AND {})
              OR (label({v}) = 'Language' AND {v}.fqn = 'bicep')
              OR (label({v}) = 'UnresolvedTarget' AND {}))",
            bicep_file(v),
            from("UnresolvedUse", v)
        )
    };
    let mut queries = vec![
        (
            "Module",
            "MATCH (n:Module) WHERE n.fqn STARTS WITH 'bicep.' RETURN n.fqn AS a".to_string(),
        ),
        (
            "Struct",
            "MATCH (n:Struct) WHERE n.fqn STARTS WITH 'bicep.' RETURN n.fqn AS a, n.start_line AS b, n.end_line AS c".to_string(),
        ),
        (
            "Function",
            "MATCH (n:Function) WHERE n.fqn STARTS WITH 'bicep.' RETURN n.fqn AS a, n.start_line AS b, n.end_line AS c".to_string(),
        ),
        (
            "File",
            format!(
                "MATCH (n:File) WHERE {} RETURN n.fqn AS a, n.start_line AS b, n.end_line AS c",
                bicep_file("n")
            ),
        ),
        (
            "Language",
            "MATCH (n:Language) WHERE n.fqn = 'bicep' RETURN n.fqn AS a".to_string(),
        ),
    ];
    for (rel, prop) in [
        ("Contains", "''"),
        ("Calls", "''"),
        ("Uses", "r.properties"),
        ("UnresolvedUse", "''"),
    ] {
        queries.push((
            rel,
            format!(
                "MATCH (x)-[r:{rel}]->(y) WHERE {} OR {} RETURN x.fqn AS a, y.fqn AS b, {prop} AS c",
                in_set("x"),
                in_set("y")
            ),
        ));
    }
    let mut lines: Vec<String> = queries
        .iter()
        .flat_map(|(tag, q)| {
            json_lines(dir, q)
                .into_iter()
                .map(move |l| format!("{tag} {l}"))
        })
        .collect();
    lines.sort();
    lines
}

/// The full-vs-incremental parity fixture: a scratch repo with `apg init .`
/// committed, a full main `apg scan .`, and project `demo`
/// started; every later scan runs in the `demo` worktree.
struct Parity {
    repo: Repo,
    home: PathBuf,
    wt: PathBuf,
}

impl Drop for Parity {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.repo.root);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

impl Parity {
    fn new(tag: &str, files: &[(&str, &str)]) -> Parity {
        let repo = Repo::new(tag);
        let home = repo
            .root
            .parent()
            .unwrap()
            .join(format!("apg-{tag}-home-{}", std::process::id()));
        // A present plugin dir keeps `apg init` from running `bun install`.
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        for (rel, text) in files {
            repo.write(rel, text);
        }
        repo.commit_all("bicep fixture");
        let wt = repo.root.join("apg").join(".worktrees").join("demo");
        let p = Parity { repo, home, wt };
        p.repo.strip_fixture_config();
        p.apg(&p.repo.root, &["init", "."]);
        p.repo.commit_all("apg init");
        p.apg(&p.repo.root, &["scan", "."]);
        seed_start_item(&p.repo.root, "demo");
        p.apg(&p.repo.root, &["project", "start", "demo"]);
        p
    }

    /// One `apg` run in `dir` with the isolated HOME; fails on a non-zero exit
    /// and returns the stderr log.
    fn apg(&self, dir: &Path, args: &[&str]) -> String {
        let out = ApgCommand::new(args)
            .cwd(dir)
            .env("HOME", self.home.to_str().unwrap())
            .output();
        let log = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "{args:?}: {}{log}",
            String::from_utf8_lossy(&out.stdout)
        );
        log
    }

    /// One parity step in the worktree: write and commit `files`, run the
    /// incremental scan (a bicep-only edit spawns only the bicep frontend — the
    /// json/md/misc streams are skipped and their facts reused; the re-emitted
    /// bicep scope does not cover the whole base, so the scan splices), check
    /// `precondition(before, after)` on the bicep graphs, then a `--force`
    /// rebuild must reproduce the incremental graph.
    fn step(&self, files: &[(&str, &str)], precondition: impl FnOnce(&[String], &[String])) {
        let before = bicep_graph(&self.wt);
        for (rel, text) in files {
            let p = self.wt.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let rels: Vec<&str> = files.iter().map(|(r, _)| *r).collect();
        wt_commit(&self.wt, &rels, "parity edit");
        let log = self.apg(&self.wt, &["scan", "."]);
        let spawns: Vec<String> = log
            .lines()
            .filter_map(|l| {
                l.strip_prefix("[scan] running ")
                    .and_then(|r| r.strip_suffix(" frontend..."))
            })
            .map(str::to_string)
            .collect();
        assert!(
            !spawns.is_empty() && spawns.iter().all(|l| l == LANG),
            "a bicep-only edit must spawn only the bicep frontend: {log}"
        );
        assert!(
            spliced(&log) && log.contains("[load] splice:"),
            "the re-emitted bicep scope no longer covers the whole base, so it must splice: {log}"
        );
        assert!(
            !log.contains("[load] full-load fallback"),
            "the targeted incremental scan must splice, never take the full-load fallback: {log}"
        );
        let incremental = bicep_graph(&self.wt);
        precondition(&before, &incremental);
        let log = self.apg(&self.wt, &["scan", ".", "--force"]);
        assert!(!spliced(&log), "--force must full-rebuild: {log}");
        assert_eq!(
            incremental,
            bicep_graph(&self.wt),
            "incremental (left) bicep graph must equal the --force rebuild (right) ({rels:?})"
        );
    }
}

/// Whether `graph` holds a line starting with `prefix`.
fn has(graph: &[String], prefix: &str) -> bool {
    graph.iter().any(|l| l.starts_with(prefix))
}

mod e2e {
    use super::*;

    /// The whole-base scan runs the bicep frontend, every Bicep file is a module
    /// named by its repo-relative path (contained by the `bicep` Language),
    /// the expected Structs and Functions exist at their files, the import,
    /// param, resource, module and output references draw their uses edges,
    /// the func call draws its calls edge, the module/using file edges hold,
    /// and `code_type` classifies test, generated and external files.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn language_flag_selects_bicep_and_renders_the_fixture_graph() {
        let repo = bicep_repo("bicep-lang", &bicep_fixture());
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");
        assert!(
            languages(&log).contains(&LANG.to_string()),
            "Languages line must list bicep: {log}"
        );
        let root = &repo.root;

        let roots = pairs(
            root,
            "MATCH (l:Language)-[:Contains]->(m:Module) WHERE m.fqn = 'bicep.main.bicep' RETURN l.fqn, m.fqn",
            "l.fqn",
            "m.fqn",
        );
        assert_eq!(
            roots,
            vec![("bicep".to_string(), "bicep.main.bicep".to_string())],
            "the bicep Language contains the main.bicep module"
        );

        let modules = pairs(
            root,
            "MATCH (m:Module)-[:Contains]->(f:File) RETURN m.fqn, f.fqn",
            "m.fqn",
            "f.fqn",
        );
        for (m, f) in MODULE_FILES {
            assert!(
                modules
                    .iter()
                    .any(|(a, b)| (a.as_str(), b.as_str()) == (*m, *f)),
                "missing module file {m} -> {f}: {modules:#?}"
            );
        }

        let structs = pairs(
            root,
            "MATCH (n:Struct) WHERE n.fqn STARTS WITH 'bicep.' RETURN n.fqn, n.path",
            "n.fqn",
            "n.path",
        );
        for (fqn, path) in EXPECTED_STRUCTS {
            assert!(
                structs
                    .iter()
                    .any(|(f, p)| (f.as_str(), p.as_str()) == (*fqn, *path)),
                "missing Struct {fqn} in {path}: {structs:#?}"
            );
        }

        let functions = pairs(
            root,
            "MATCH (n:Function) WHERE n.fqn STARTS WITH 'bicep.' RETURN n.fqn, n.path",
            "n.fqn",
            "n.path",
        );
        for (fqn, path) in EXPECTED_FUNCTIONS {
            assert!(
                functions
                    .iter()
                    .any(|(f, p)| (f.as_str(), p.as_str()) == (*fqn, *path)),
                "missing Function {fqn} in {path}: {functions:#?}"
            );
        }

        let uses = pairs(
            root,
            "MATCH (s:Struct)-[:Uses]->(t:Struct) WHERE s.fqn STARTS WITH 'bicep.' RETURN s.fqn, t.fqn",
            "s.fqn",
            "t.fqn",
        );
        for (s, t) in USES {
            assert!(
                uses.iter()
                    .any(|(a, b)| (a.as_str(), b.as_str()) == (*s, *t)),
                "missing Uses {s} -> {t}: {uses:#?}"
            );
        }

        let calls = pairs(
            root,
            "MATCH (s:Function)-[:Calls]->(t:Function) WHERE s.fqn STARTS WITH 'bicep.' RETURN s.fqn, t.fqn",
            "s.fqn",
            "t.fqn",
        );
        for (s, t) in CALLS {
            assert!(
                calls
                    .iter()
                    .any(|(a, b)| (a.as_str(), b.as_str()) == (*s, *t)),
                "missing Calls {s} -> {t}: {calls:#?}"
            );
        }

        assert_eq!(
            file_edges(root),
            expected_file_edges(),
            "Struct-to-File uses in the full scan"
        );
        assert!(
            modules
                .iter()
                .any(|(m, x)| x == "arm/template.json" && m.starts_with("json.")),
            "the ARM template is a structural json File, not a bicep one: {modules:#?}"
        );

        let typed = pairs(
            root,
            "MATCH (n:Struct) WHERE n.fqn STARTS WITH 'bicep.' RETURN n.fqn, n.code_type",
            "n.fqn",
            "n.code_type",
        );
        for (fqn, t) in CODE_TYPES {
            assert!(
                typed
                    .iter()
                    .any(|(a, b)| (a.as_str(), b.as_str()) == (*fqn, *t)),
                "{fqn} must be code_type {t}: {typed:#?}"
            );
        }
    }

    /// The whole-base scan claims bicep, every Bicep file is
    /// claimed by the bicep stream alone (one `bicep.` module, never misc or
    /// md), and README.md stays in md.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn auto_detect_claims_each_bicep_file_once_and_routes_the_rest() {
        let repo = bicep_repo("bicep-auto", &bicep_fixture());
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");
        assert!(
            languages(&log).contains(&LANG.to_string()),
            "auto-detection must select bicep: {log}"
        );
        let modules = pairs(
            &repo.root,
            "MATCH (m:Module)-[:Contains]->(f:File) RETURN m.fqn, f.fqn",
            "m.fqn",
            "f.fqn",
        );
        for f in BICEP_FILES {
            let mods: Vec<&String> = modules
                .iter()
                .filter(|(_, x)| x == f)
                .map(|(m, _)| m)
                .collect();
            assert_eq!(mods.len(), 1, "{f} has exactly one Module: {mods:?}");
            assert!(
                mods[0].starts_with("bicep."),
                "{f} must sit under a bicep. module, not {}",
                mods[0]
            );
        }
        assert!(
            modules
                .iter()
                .any(|(m, x)| x == "README.md" && m.starts_with("md.")),
            "README.md stays under md.: {modules:#?}"
        );
    }

    /// A whole-base scan merges every stream into one database: both
    /// `Language` roots exist and the bicep Module and its Struct are intact
    /// (no id collision drops either stream).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn merged_scan_keeps_bicep_ids_distinct_from_other_streams() {
        let repo = bicep_repo(
            "bicep-prefix",
            &[
                (
                    "main.bicep",
                    "resource y 'Microsoft.Storage/storageAccounts@2023-01-01' = {\n  name: 'y'\n}\n",
                ),
                ("README.md", "# scratch\n"),
            ],
        );
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");
        let langs = languages(&log);
        assert!(
            langs.contains(&"bicep".to_string()) && langs.contains(&"md".to_string()),
            "both streams listed: {langs:?}"
        );
        let roots = pairs(
            &repo.root,
            "MATCH (l:Language)-[:Contains]->(m:Module) RETURN l.fqn, m.fqn",
            "l.fqn",
            "m.fqn",
        );
        assert!(
            roots.contains(&("bicep".to_string(), "bicep.main.bicep".to_string())),
            "{roots:#?}"
        );
        assert!(
            roots.iter().any(|(l, m)| l == "md" && m.starts_with("md.")),
            "{roots:#?}"
        );
        let structs = pairs(
            &repo.root,
            "MATCH (n:Struct) WHERE n.fqn STARTS WITH 'bicep.' RETURN n.fqn, n.path",
            "n.fqn",
            "n.path",
        );
        assert!(
            structs.contains(&(
                "bicep.main.bicep.resource.y".to_string(),
                "main.bicep".to_string()
            )),
            "the bicep stream survives the merge: {structs:#?}"
        );
    }

    /// A syntax-error file keeps its File and Module, and the rest of the
    /// scan is unaffected: `main.bicep`'s Structs and Uses still resolve.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn syntax_error_file_keeps_its_file_and_the_scan_continues() {
        let repo = bicep_repo("bicep-broken", &bicep_fixture());
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");
        let files = pairs(
            &repo.root,
            "MATCH (f:File) RETURN f.fqn, f.code_type",
            "f.fqn",
            "f.code_type",
        );
        assert!(
            files.iter().any(|(f, _)| f == "broken.bicep"),
            "the broken file keeps its File node: {files:#?}"
        );
        let uses = pairs(
            &repo.root,
            "MATCH (s:Struct)-[:Uses]->(t:Struct) WHERE s.fqn STARTS WITH 'bicep.' RETURN s.fqn, t.fqn",
            "s.fqn",
            "t.fqn",
        );
        assert!(
            uses.contains(&(
                "bicep.main.bicep.resource.stg".to_string(),
                "bicep.main.bicep.param.location".to_string()
            )),
            "main.bicep still resolves past the broken file: {uses:#?}"
        );
    }

    /// An ARM `.json` template named by a `module` statement: under
    /// auto-detection the structural json stream supplies its File, so the
    /// module Struct's file-dependency edge lands on `arm/template.json`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn arm_json_module_target_is_a_file_edge_under_auto_detect() {
        let repo = bicep_repo("bicep-arm", &bicep_fixture());
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");
        let edges = file_edges(&repo.root);
        assert!(
            edges.contains(&(
                "bicep.legacy.bicep.module.arm".to_string(),
                "arm/template.json".to_string(),
                r#"{"kind":"module"}"#.to_string()
            )),
            "the ARM module target keeps its file edge: {edges:#?}"
        );
    }

    /// Dependent widening, the import target: `shared/store.bicep` renames its
    /// exported type, so `main.bicep`'s `import {skuName}` loses its symbol
    /// `uses` (main.bicep is not edited, its facts must re-emit); the import's
    /// file edge stays; the spliced graph equals a `--force` rebuild.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn parity_import_retype_reresolves_dependent_import() {
        let p = Parity::new("bicep-parity-retype", &bicep_fixture());
        let edited = STORE_BICEP.replace("type skuName", "type skuTier");
        let uses =
            "Uses \"bicep.main.bicep.import.skuName\" \"bicep.shared/store.bicep.type.skuName\"";
        let file = "Uses \"bicep.main.bicep.import.skuName\" \"shared/store.bicep\"";
        p.step(&[("shared/store.bicep", &edited)], |before, after| {
            assert!(has(before, uses), "import resolved before: {before:#?}");
            assert!(!has(after, uses), "import edge gone after: {after:#?}");
            assert!(has(after, file), "import file edge kept: {after:#?}");
        });
    }

    /// Dependent widening, the module target: `net.bicep` is the target of
    /// `module net`. Adding a variable to it adds a Struct in that file, while
    /// the module's file edge and the rest of the file-dependency set stay
    /// exactly the same; the spliced graph equals a `--force` rebuild.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn parity_module_target_edit_matches_force_rebuild() {
        let p = Parity::new("bicep-parity-module", &bicep_fixture());
        let edited = format!("{NET_BICEP}var extra = 'x'\n");
        p.step(&[("net.bicep", &edited)], |before, after| {
            let extra = "\"bicep.net.bicep.var.extra\"";
            assert!(!before.iter().any(|l| l.contains(extra)), "absent before");
            assert!(
                after.iter().any(|l| l.contains(extra)),
                "added after: {after:#?}"
            );
            assert_eq!(
                file_edges(&p.wt),
                expected_file_edges(),
                "module file edges unchanged"
            );
        });
    }

    /// The file-dependency edges (module, import, using, extends) survive the
    /// full scan, the branch seed, a spliced edit of the root file, and a
    /// `--force` rebuild that reproduces the spliced graph.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn file_dependency_edges_survive_full_and_spliced_builds() {
        let p = Parity::new("bicep-file-deps", &bicep_fixture());
        let want = expected_file_edges();
        assert_eq!(file_edges(&p.repo.root), want, "main full scan");
        assert_eq!(file_edges(&p.wt), want, "branch seed");
        let touched = format!("{MAIN_BICEP}// touched\n");
        p.step(&[("main.bicep", &touched)], |_, _| {
            assert_eq!(file_edges(&p.wt), want, "after a spliced root edit");
        });
    }

    /// The conformance surface: an `existing` resource, a child resource with
    /// its `Contains` and `::` accessor `Uses`, a decorated resource-typed
    /// `param`, a spread, a lambda, a typed `var`, and a resource-typed
    /// `output` all render; built-in `az`/`resourceGroup()`/`deployment()`
    /// context values draw no unresolved reference.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn conformance_declarations_and_context_values_render() {
        let repo = bicep_repo("bicep-conformance", &bicep_fixture());
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");
        let root = &repo.root;

        let structs = pairs(
            root,
            "MATCH (n:Struct) WHERE n.fqn STARTS WITH 'bicep.' RETURN n.fqn, n.path",
            "n.fqn",
            "n.path",
        );
        for fqn in [
            "bicep.conformance.bicep.param.storage",
            "bicep.conformance.bicep.var.typedTags",
            "bicep.conformance.bicep.var.doubled",
            "bicep.conformance.bicep.resource.existingRes",
            "bicep.conformance.bicep.resource.parent.child",
            "bicep.conformance.bicep.output.storageOutput",
        ] {
            assert!(
                structs.iter().any(|(f, _)| f == fqn),
                "missing Struct {fqn}: {structs:#?}"
            );
        }

        let contains = pairs(
            root,
            "MATCH (s:Struct)-[:Contains]->(c:Struct) RETURN s.fqn, c.fqn",
            "s.fqn",
            "c.fqn",
        );
        assert!(
            contains.contains(&(
                "bicep.conformance.bicep.resource.parent".to_string(),
                "bicep.conformance.bicep.resource.parent.child".to_string()
            )),
            "the child resource hangs under its parent: {contains:#?}"
        );

        let uses = pairs(
            root,
            "MATCH (s:Struct)-[:Uses]->(t:Struct) WHERE s.fqn STARTS WITH 'bicep.' RETURN s.fqn, t.fqn",
            "s.fqn",
            "t.fqn",
        );
        for (s, t) in [
            (
                "bicep.conformance.bicep.resource.parent",
                "bicep.conformance.bicep.var.commonTags",
            ),
            (
                "bicep.conformance.bicep.resource.consumer",
                "bicep.conformance.bicep.resource.parent.child",
            ),
            (
                "bicep.conformance.bicep.output.storageOutput",
                "bicep.conformance.bicep.resource.existingRes",
            ),
        ] {
            assert!(
                uses.iter().any(|(a, b)| (a.as_str(), b.as_str()) == (s, t)),
                "missing Uses {s} -> {t}: {uses:#?}"
            );
        }

        let targets = pairs(
            root,
            "MATCH (u:UnresolvedTarget) RETURN u.fqn, u.category",
            "u.fqn",
            "u.category",
        );
        for builtin in ["az", "resourceGroup", "deployment"] {
            assert!(
                !targets.iter().any(|(f, _)| f == builtin),
                "built-in {builtin} must not be an unresolved target: {targets:#?}"
            );
        }
    }

    /// A registry module path is an `external` unresolved target named as
    /// written; a missing local module path is an `unknown` one named by its
    /// normalised repo-relative path.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn registry_and_missing_local_module_paths_classify_external_and_unknown() {
        let repo = bicep_repo("bicep-registry", &bicep_fixture());
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");

        let edges = pairs(
            &repo.root,
            "MATCH (s:Struct)-[:UnresolvedUse]->(u:UnresolvedTarget) WHERE s.fqn STARTS WITH 'bicep.' RETURN s.fqn, u.fqn",
            "s.fqn",
            "u.fqn",
        );
        assert!(
            edges.contains(&(
                "bicep.conformance.bicep.module.reg".to_string(),
                "br:mcr.microsoft.com/bicep/avm/res/storage:1.0.0".to_string()
            )),
            "the registry module is unresolved as written: {edges:#?}"
        );
        assert!(
            edges.contains(&(
                "bicep.conformance.bicep.module.gone".to_string(),
                "gone.bicep".to_string()
            )),
            "the missing local module is unresolved by its normalised path: {edges:#?}"
        );

        let categories = pairs(
            &repo.root,
            "MATCH (u:UnresolvedTarget) RETURN u.fqn, u.category",
            "u.fqn",
            "u.category",
        );
        assert!(
            categories.contains(&(
                "br:mcr.microsoft.com/bicep/avm/res/storage:1.0.0".to_string(),
                "external".to_string()
            )),
            "{categories:#?}"
        );
        assert!(
            categories.contains(&("gone.bicep".to_string(), "unknown".to_string())),
            "{categories:#?}"
        );
    }

    /// `using none` draws no file edge; the sibling `extends` draws its own to
    /// the normalised local `.bicepparam` path.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn using_none_draws_no_file_edge_while_extends_draws_its_own() {
        let repo = bicep_repo("bicep-using-none", &bicep_fixture());
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");
        let edges = file_edges(&repo.root);
        assert!(
            edges.contains(&(
                "bicep.params/none.bicepparam.extends".to_string(),
                "params/base.bicepparam".to_string(),
                r#"{"kind":"extends"}"#.to_string()
            )),
            "the extends keeps its file edge: {edges:#?}"
        );
        assert!(
            !edges
                .iter()
                .any(|(s, _, _)| s == "bicep.params/none.bicepparam.using"),
            "`using none` draws no file edge: {edges:#?}"
        );
    }

    /// A duplicate declaration is one diagnostic on the frontend log and the
    /// scan continues; only the first declaration is kept.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn duplicate_declaration_keeps_the_first_and_reports_a_diagnostic() {
        let repo = bicep_repo("bicep-duplicate", &bicep_fixture());
        let (out, log) = scan(&repo, &[]);
        assert!(out.status.success(), "scan: {log}");

        let kept = pairs(
            &repo.root,
            "MATCH (n:Struct) WHERE n.fqn = 'bicep.dup.bicep.param.dup' RETURN n.fqn, n.start_line",
            "n.fqn",
            "n.start_line",
        );
        assert_eq!(
            kept,
            vec![("bicep.dup.bicep.param.dup".to_string(), "1".to_string())],
            "only the first declaration is kept"
        );

        let frontend_log = std::fs::read_to_string(repo.root.join("apg/.trans/apg-frontend.log"))
            .expect("the scan writes apg/.trans/apg-frontend.log");
        assert!(
            frontend_log.contains("dup.bicep:2: duplicate declaration param.dup"),
            "the duplicate is diagnosed: {frontend_log}"
        );
    }

    /// A failing `bicepfrontend` run exits non-zero and its reason is the last
    /// stderr line (the staged binary with no root argument).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo, spawned apg/bicepfrontend, db.lbug); run via cargo test-e2e"]
    fn frontend_failure_reports_its_reason_as_the_last_stderr_line() {
        let bin = bicep_frontend_bin();
        let out = std::process::Command::new(&bin)
            .output()
            .unwrap_or_else(|e| panic!("spawn {}: {e}", bin.display()));
        assert!(
            !out.status.success(),
            "a failed run exits non-zero: {out:?}"
        );
        assert!(
            out.stdout.is_empty(),
            "a failed run emits no facts: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let last = stderr.lines().last().unwrap_or_default();
        assert!(
            last.starts_with("bicepfrontend: "),
            "the last stderr line carries the reason: {stderr}"
        );
        assert!(
            last.contains("usage: bicepfrontend"),
            "the reason names the usage: {stderr}"
        );
    }
}
