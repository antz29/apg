//! The `apg init` install surface: the embedded opencode suite (tools, lib,
//! upgrade guide, distributed agents), the idempotent install/prune logic, and
//! the `apg/` layout + `.gitignore` scaffolding.
//!
//! A cohesive single-responsibility module: the embedded bytes (`include_str!`
//! paths stay `../opencode-suite/...`, resolved from `src/`), the
//! install/update/prune semantics, and the printed output.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;

use crate::{git, registry, specs, version_gate};

/// The opencode tool suite that `apg init` installs into `~/.config/opencode/`.
/// Each entry is a file under `plugins/` (opencode 2.x plugin discovery under
/// `~/.config/opencode/plugins/`), single-sourced from this repo's
/// `opencode-suite/`. The files shell out to `apg query` / `apg scan` (on PATH)
/// from the project root; see `opencode-suite/lib/apg.ts` for the shared
/// plumbing.
pub const SUITE_TOOLS: &[(&str, &str)] = &[
    (
        "apg_query.ts",
        include_str!("../opencode-suite/tools/apg_query.ts"),
    ),
    (
        "apg_scan.ts",
        include_str!("../opencode-suite/tools/apg_scan.ts"),
    ),
    (
        "apg_find_symbol.ts",
        include_str!("../opencode-suite/tools/apg_find_symbol.ts"),
    ),
    (
        "apg_modules.ts",
        include_str!("../opencode-suite/tools/apg_modules.ts"),
    ),
    (
        "apg_module_files.ts",
        include_str!("../opencode-suite/tools/apg_module_files.ts"),
    ),
    (
        "apg_module_structs.ts",
        include_str!("../opencode-suite/tools/apg_module_structs.ts"),
    ),
    (
        "apg_file_units.ts",
        include_str!("../opencode-suite/tools/apg_file_units.ts"),
    ),
    (
        "apg_file_path.ts",
        include_str!("../opencode-suite/tools/apg_file_path.ts"),
    ),
    (
        "apg_methods.ts",
        include_str!("../opencode-suite/tools/apg_methods.ts"),
    ),
    (
        "apg_struct.ts",
        include_str!("../opencode-suite/tools/apg_struct.ts"),
    ),
    (
        "apg_callers.ts",
        include_str!("../opencode-suite/tools/apg_callers.ts"),
    ),
    (
        "apg_callees.ts",
        include_str!("../opencode-suite/tools/apg_callees.ts"),
    ),
    (
        "apg_uses.ts",
        include_str!("../opencode-suite/tools/apg_uses.ts"),
    ),
    (
        "apg_unresolved.ts",
        include_str!("../opencode-suite/tools/apg_unresolved.ts"),
    ),
    (
        "apg_hunk.ts",
        include_str!("../opencode-suite/tools/apg_hunk.ts"),
    ),
    // Durable node-file mutation surface (apg-projects SPEC §2.2/§4).
    (
        "apg_node.ts",
        include_str!("../opencode-suite/tools/apg_node.ts"),
    ),
    (
        "apg_edge.ts",
        include_str!("../opencode-suite/tools/apg_edge.ts"),
    ),
    // Project lifecycle (start / verify / merge).
    (
        "apg_project.ts",
        include_str!("../opencode-suite/tools/apg_project.ts"),
    ),
    // Plan/review suite.
    (
        "apg_review.ts",
        include_str!("../opencode-suite/tools/apg_review.ts"),
    ),
    (
        "apg_review_add.ts",
        include_str!("../opencode-suite/tools/apg_review_add.ts"),
    ),
    (
        "apg_review_action.ts",
        include_str!("../opencode-suite/tools/apg_review_action.ts"),
    ),
    (
        "apg_review_resolve.ts",
        include_str!("../opencode-suite/tools/apg_review_resolve.ts"),
    ),
    (
        "apg_review_reject.ts",
        include_str!("../opencode-suite/tools/apg_review_reject.ts"),
    ),
    (
        "apg_plan.ts",
        include_str!("../opencode-suite/tools/apg_plan.ts"),
    ),
    (
        "apg_plan_phases.ts",
        include_str!("../opencode-suite/tools/apg_plan_phases.ts"),
    ),
    (
        "apg_plan_tasks.ts",
        include_str!("../opencode-suite/tools/apg_plan_tasks.ts"),
    ),
    (
        "apg_plan_complete.ts",
        include_str!("../opencode-suite/tools/apg_plan_complete.ts"),
    ),
    (
        "apg_plan_render.ts",
        include_str!("../opencode-suite/tools/apg_plan_render.ts"),
    ),
    (
        "apg_plan_add.ts",
        include_str!("../opencode-suite/tools/apg_plan_add.ts"),
    ),
    (
        "apg_plan_done.ts",
        include_str!("../opencode-suite/tools/apg_plan_done.ts"),
    ),
    (
        "apg_plan_undone.ts",
        include_str!("../opencode-suite/tools/apg_plan_undone.ts"),
    ),
    (
        "apg_plan_note.ts",
        include_str!("../opencode-suite/tools/apg_plan_note.ts"),
    ),
    (
        "apg_plan_verify.ts",
        include_str!("../opencode-suite/tools/apg_plan_verify.ts"),
    ),
    // Deterministic durable-spec lint (apg spec lint), the read-only pre-pass
    // the plan-review and spec-review passes run before their semantic review.
    (
        "apg_spec_lint.ts",
        include_str!("../opencode-suite/tools/apg_spec_lint.ts"),
    ),
    // The context-budget guard: the apg_context tool and its hooks.
    (
        "apg_context.ts",
        include_str!("../opencode-suite/tools/apg_context.ts"),
    ),
    // Backlog queue (the main checkout's apg/backlog store, `apg backlog …`).
    (
        "apg_backlog.ts",
        include_str!("../opencode-suite/tools/apg_backlog.ts"),
    ),
    (
        "apg_backlog_add.ts",
        include_str!("../opencode-suite/tools/apg_backlog_add.ts"),
    ),
    (
        "apg_backlog_move.ts",
        include_str!("../opencode-suite/tools/apg_backlog_move.ts"),
    ),
    (
        "apg_backlog_update.ts",
        include_str!("../opencode-suite/tools/apg_backlog_update.ts"),
    ),
    (
        "apg_backlog_rm.ts",
        include_str!("../opencode-suite/tools/apg_backlog_rm.ts"),
    ),
    (
        "apg_backlog_promote.ts",
        include_str!("../opencode-suite/tools/apg_backlog_promote.ts"),
    ),
    // Filesystem scope tools.
    (
        "apg_rm.ts",
        include_str!("../opencode-suite/tools/apg_rm.ts"),
    ),
    (
        "apg_mv.ts",
        include_str!("../opencode-suite/tools/apg_mv.ts"),
    ),
    (
        "apg_cp.ts",
        include_str!("../opencode-suite/tools/apg_cp.ts"),
    ),
];

/// Shared helper module used by the suite plugins (`lib/apg.ts`), installed by
/// `apg init` under `~/.config/opencode/lib/` beside the plugins (outside
/// opencode's plugin discovery).
pub const APG_LIB: &str = include_str!("../opencode-suite/lib/apg.ts");

/// Every library the shipped plugins import through a relative `../lib/<name>`
/// specifier, installed by `apg init` under `~/.config/opencode/lib/` beside
/// the plugins. Every shipped plugin's relative `../lib/…` import must have an
/// entry here, or opencode will discard the plugin (init warns).
pub const SUITE_LIBS: &[(&str, &str)] = &[
    ("apg.ts", APG_LIB),
    (
        "context_budget.ts",
        include_str!("../opencode-suite/lib/context_budget.ts"),
    ),
];

pub const APG_UPGRADE_DOC: &str = r#"# apg layout upgrades — the `apg/config.json` version field

This guide is installed by `apg init` at `~/.config/opencode/lib/apg-upgrade.md`;
the version gate's block text points here.

## What the `version` field is

`apg/config.json` (the committed layout config at the repo root) carries a
**binary-managed `version` field** — for example `"version": "0.10.4"`. It
records which apg binary last initialized or upgraded the layout. It is not a
user setting: `apg init` owns it. The rest of the file (the `cache` and
`ignore` sections) is yours; code-type classification is built-in-only and
needs no config — never hand-edit the `version` field.

## What checks it

The layout-touching operations — `apg scan` and `apg project start` —
**block, they never warn**, unless the layout's declared version shares the
running binary's **major.minor** (patch versions never matter):

| apg/config.json `version` | apg 0.10.4 verdict |
|---|---|
| same major.minor (`0.10.0` … `0.10.99`) | proceed (patch diff is fine) |
| missing `version` field (pre-versioning layout) | **block** |
| older major.minor (`0.9.x`, `0.8.x`, …) | **block** — upgrade the layout |
| newer major.minor (`0.11.x`, `1.x`, …) | **block** — upgrade the binary |

`apg init` is the upgrade act: it re-runs idempotently, writes the current
version, and scaffolds the layout. `apg init` is also the layout entry point —
a repo never created by `apg init` has no versioned layout at all.

## Upgrade steps

1. Re-run **`apg init`** from the repo root. It is idempotent: writes the
   current binary version into `apg/config.json` (every other field — `cache`
   and `ignore` — is preserved), scaffolds `apg/.worktrees/` + the
   `.gitignore` entries (`apg/.trans/`, `apg/.worktrees/`), and
   installs/updates the opencode apg suite (tools, agents, this guide).
2. Re-run the blocked command: `apg scan`, or `apg project start <name>`.
3. **Layout newer than the binary** (the block text says so): upgrade apg
   first — `brew upgrade apg` (or the matching frontend formulae), the
   `install.sh` installer, or a newer release — then `apg init`, then re-run
   the blocked command.
4. **The reviewer became a distributed agent.** When upgrading to the release
   that first distributes `implementation-phase-reviewer.md` (0.18.0), a repo
   that already carries its own repo-local
   `.opencode/agents/implementation-phase-reviewer.md` will see `apg init`'s
   duplicate-install warning. That warning is correct — `apg init` never
   deletes anything — so **manually remove** the local
   `.opencode/agents/implementation-phase-reviewer.md` (the installed copy in
   `~/.config/opencode/agents/` now shadows it), then re-run `apg init`.

## Common issues

- **"declares no layout version"** — the layout predates layout versioning,
  or was created without `apg init` (an old `apg scan` created only
  `apg/.trans/`). Fix: `apg init` writes the field.
- **"not a valid version"** — the field was hand-edited into something
  unparseable. Fix: `apg init` rewrites it.
- **"config.json does not exist"** — no versioned layout here yet. Fix:
  `apg init` (the layout entry point), then re-run.
- **Worktree scaffolding missing** — `apg init` scaffolds `apg/.worktrees/`
  and its `.gitignore` entry; `apg project start` also self-heals both when
  absent, so this resolves itself on the next start.
- **`apg init` warns that `.opencode/agents/implementation-phase-reviewer.md`
  duplicates the installed suite** — expected when upgrading to the release
  that first distributes the reviewer (0.18.0): the local file is a leftover
  repo-local copy that now shadows the installed one. `apg init` never deletes
  anything, so **manually remove** the local
  `.opencode/agents/implementation-phase-reviewer.md` and re-run `apg init`.
- **`apg/config.json` looks reformatted** — the JSON file is rewritten when the
  version changes; every other field's *content* is preserved (only
  whitespace/field order may normalize). Code-type classification is
  built-in-only, so there are no code_type rules to carry. Never re-add the
  version by hand afterwards — re-run `apg init`.
"#;

/// The `codebase-navigator.md` agent file that `apg init` installs into
/// `~/.config/opencode/`. Auto-discovered by opencode from
/// `~/.config/opencode/agents/*.md`; configured to use the apg suite tools and
/// to guide the user through running `apg scan` on the CLI (there is no in-chat
/// scan tool). Single-sourced from the repo's own agent file.
const CODEBASE_NAVIGATOR_AGENT: &str =
    include_str!("../opencode-suite/agents/codebase-navigator.md");

/// The ten distributed agents that `apg init` installs into
/// `~/.config/opencode/agents/` (SPEC R13/R15): the navigator plus the nine
/// spec/plan/review/builder/research/migration/conflict-resolution agents —
/// including the `implementation-phase-reviewer`, the hidden read-only
/// `researcher` that settles escalated questions, and the `conflict-resolver`
/// that works a dispatched merge conflict — single-sourced from the repo's
/// `opencode-suite/agents/`.
pub const AGENTS: &[(&str, &str)] = &[
    ("codebase-navigator.md", CODEBASE_NAVIGATOR_AGENT),
    (
        "spec-writer.md",
        include_str!("../opencode-suite/agents/spec-writer.md"),
    ),
    (
        "plan-writer.md",
        include_str!("../opencode-suite/agents/plan-writer.md"),
    ),
    (
        "spec-review.md",
        include_str!("../opencode-suite/agents/spec-review.md"),
    ),
    (
        "plan-review.md",
        include_str!("../opencode-suite/agents/plan-review.md"),
    ),
    (
        "implementation-phase-reviewer.md",
        include_str!("../opencode-suite/agents/implementation-phase-reviewer.md"),
    ),
    (
        "agent-builder.md",
        include_str!("../opencode-suite/agents/agent-builder.md"),
    ),
    (
        "migration-agent.md",
        include_str!("../opencode-suite/agents/migration-agent.md"),
    ),
    (
        "researcher.md",
        include_str!("../opencode-suite/agents/researcher.md"),
    ),
    (
        "conflict-resolver.md",
        include_str!("../opencode-suite/agents/conflict-resolver.md"),
    ),
];

/// The ten distributed agent filenames — the apg-owned names in
/// `~/.config/opencode/agents/`. `apg init` prunes any of these that a newer release
/// dropped from the suite (a user's own same-named agent is the accepted edge).
const KNOWN_AGENT_FILES: &[&str] = &[
    "codebase-navigator.md",
    "spec-writer.md",
    "plan-writer.md",
    "spec-review.md",
    "plan-review.md",
    "implementation-phase-reviewer.md",
    "agent-builder.md",
    "migration-agent.md",
    "researcher.md",
    "conflict-resolver.md",
];

/// The committed changelog at the repo root, embedded so the binary carries the
/// migration convention: a `## vX.Y.Z` header per release, an optional
/// `### Migration` subsection holding the tasks a layout upgrade across that
/// version must perform. `apg init` slices the `(old layout version, binary
/// version]` range into `apg/migration-guide.md` for the migration-agent to work.
pub const CHANGELOG: &str = include_str!("../CHANGELOG.md");

/// The migration-guide filename `apg init` writes into the committed `apg/`
/// layout dir (`apg/migration-guide.md`) and the migration-agent reads.
pub const MIGRATION_GUIDE: &str = "migration-guide.md";

/// The `package.json` written by `apg init` into `~/.config/opencode/` when
/// none exists, so the plugin files' `@opencode/plugin` import resolves.
const OPENCODE_PACKAGE_JSON: &str = r#"{
  "dependencies": {
    "@opencode/plugin": "2.4.3"
  }
}
"#;

const DEFAULT_CONFIG_JSON: &str = "{}\n";

/// The user-level opencode config dir: `~/.config/opencode` — the opencode 2.x
/// global config dir. `apg init` installs the tool suite here (not into the
/// project dir) so it's available to every project's opencode session; tool
/// discovery is project-root based, so the global install works across all
/// projects. `apg init` neither reads nor writes the V1 `~/.opencode/` root.
fn user_opencode_dir() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".config").join("opencode"))
        .ok_or_else(|| anyhow::anyhow!("could not determine home directory (set $HOME)"))
}

/// Writes `content` to `path` only when the file is missing or its contents
/// differ, so an existing install is updated where required. Returns whether a
/// write happened.
fn write_if_changed(path: &Path, content: &str) -> std::io::Result<bool> {
    match std::fs::read(path) {
        Ok(existing) if existing == content.as_bytes() => Ok(false),
        _ => {
            std::fs::write(path, content)?;
            Ok(true)
        }
    }
}

/// Files in a project's local `.opencode/` that duplicate the user-level
/// install (`~/.config/opencode/`): the same relative path exists in both. A
/// project `.opencode/` should hold only project-specific agents (agent-builder
/// generated); a copy of a V2 install location there — `plugins/`, `agents/`,
/// `lib/`, or `package.json` — shadows the installed version, so `apg init`
/// warns loudly about it (the warning is printed by `cmd_init`) — it never
/// deletes anything. Dep-manifest names (`package.json`, `package-lock.json`,
/// `bun.lock`, `.gitignore`) are excluded by `is_dep_manifest`.
pub fn duplicate_install_files(project_opencode: &Path, user_opencode: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, project: &Path, user: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                // Dependency trees are not part of the installed suite.
                if p.file_name().is_some_and(|n| n == "node_modules") {
                    continue;
                }
                walk(&p, project, user, out);
            } else if let Ok(rel) = p.strip_prefix(project)
                && user.join(rel).is_file()
                && !is_dep_manifest(p.file_name())
            {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    if project_opencode.is_dir() {
        walk(project_opencode, project_opencode, user_opencode, &mut out);
    }
    out
}

/// The per-project npm manifests + git hygiene files that `apg init` also
/// writes into `~/.opencode/` (`package.json`, lockfiles, `.gitignore`) are not
/// suite files; a project's own copies are not shadows.
fn is_dep_manifest(name: Option<&std::ffi::OsStr>) -> bool {
    matches!(
        name.and_then(|n| n.to_str()),
        Some("package.json" | "package-lock.json" | "bun.lock" | ".gitignore")
    )
}

/// Prune stale apg-managed files from the user-level install
/// (`~/.config/opencode/`): `plugins/apg_*.ts` (the `apg_` prefix is the apg
/// namespace) and the known distributed agent names that a newer release
/// removed from the suite. The prune is scoped to the `~/.config/opencode/`
/// root alone — it never reads or writes anything under `~/.opencode/`.
/// Anything not owned by apg (a user's own plugins/agents) is preserved.
/// `apg init` already overwrites edited suite files via `write_if_changed`, so
/// removing the same owned set is consistent. Returns the number of files
/// pruned.
pub fn prune_stale_suite(opencode_dir: &Path) -> std::io::Result<usize> {
    let current_tools: std::collections::HashSet<&str> =
        SUITE_TOOLS.iter().map(|(n, _)| *n).collect();
    let current_agents: std::collections::HashSet<&str> = AGENTS.iter().map(|(n, _)| *n).collect();
    let mut pruned = 0;

    let plugins_dir = opencode_dir.join("plugins");
    if let Ok(entries) = std::fs::read_dir(&plugins_dir) {
        for e in entries.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("apg_") && name.ends_with(".ts") && !current_tools.contains(name) {
                std::fs::remove_file(&p)?;
                pruned += 1;
            }
        }
    }

    let agents_dir = opencode_dir.join("agents");
    if let Ok(entries) = std::fs::read_dir(&agents_dir) {
        for e in entries.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if KNOWN_AGENT_FILES.contains(&name) && !current_agents.contains(name) {
                std::fs::remove_file(&p)?;
                pruned += 1;
            }
        }
    }

    Ok(pruned)
}

/// Classifies an existing `package.json` string for the suite install: `None`
/// when it parses to a JSON object (mergeable), otherwise the cause the caller
/// reports. An unparseable manifest keeps the historical `is not valid JSON`
/// wording (an existing e2e asserts it); valid JSON whose root is not an object
/// gets a distinct cause.
fn manifest_refusal_reason(existing_json: &str) -> Option<&'static str> {
    match serde_json::from_str::<serde_json::Value>(existing_json) {
        Err(_) => Some("is not valid JSON"),
        Ok(v) if !v.is_object() => Some("has a non-object JSON root"),
        Ok(_) => None,
    }
}

/// Merges the embedded plugin pin into an existing `package.json` string: sets
/// `dependencies["@opencode/plugin"]` to the version `embedded` declares and
/// preserves every other key and dependency. Returns `None` when
/// `existing_json` is not a JSON object or `embedded` carries no plugin pin —
/// the caller then leaves the user's manifest untouched.
fn merge_plugin_pin(existing_json: &str, embedded: &str) -> Option<String> {
    let pin = serde_json::from_str::<serde_json::Value>(embedded)
        .ok()?
        .get("dependencies")?
        .get("@opencode/plugin")?
        .clone();
    let mut manifest: serde_json::Value = serde_json::from_str(existing_json).ok()?;
    let dependencies = manifest
        .as_object_mut()?
        .entry("dependencies")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    dependencies
        .as_object_mut()?
        .insert("@opencode/plugin".to_string(), pin);
    let mut merged = serde_json::to_string_pretty(&manifest).ok()?;
    merged.push('\n');
    Some(merged)
}

/// Every `(tool, lib)` pair where a shipped plugin imports `../lib/<lib>` but
/// `<name>` is not among `libs`' names — the import opencode would fail to
/// resolve, discarding the plugin. Scans each tool's content for every
/// `from "../lib/<name>"` specifier (the suite's double-quoted imports; a
/// multi-line import still contains `from "../lib/`). Borrows both names from
/// the inputs. `install_suite` calls it with `SUITE_TOOLS`/`SUITE_LIBS` and
/// warns per pair (non-fatal).
fn missing_suite_lib_imports<'a>(
    tools: &'a [(&'a str, &'a str)],
    libs: &[(&str, &str)],
) -> Vec<(&'a str, &'a str)> {
    const IMPORT_PREFIX: &str = "from \"../lib/";
    let mut missing = Vec::new();
    for &(tool, content) in tools {
        let mut rest = content;
        while let Some(i) = rest.find(IMPORT_PREFIX) {
            let after = &rest[i + IMPORT_PREFIX.len()..];
            let Some(end) = after.find('"') else {
                break;
            };
            let lib = &after[..end];
            if !libs.iter().any(|(name, _)| *name == lib) {
                missing.push((tool, lib));
            }
            rest = &after[end + 1..];
        }
    }
    missing
}

/// Installs (or updates) the apg suite into the V2 `opencode_dir` layout: every
/// `SUITE_TOOLS` plugin file into `plugins/`, the shipped libs + upgrade guide
/// into `lib/` (beside the plugins, outside opencode's plugin discovery), the
/// ten distributed agents into `agents/`, and `package.json` at the root —
/// each written only when missing or changed — then prunes stale apg-owned
/// files. Returns `(suite files written/updated, agents written/updated, files
/// pruned)` — the two populations counted separately. `cmd_init` calls it
/// against `~/.config/opencode/`; tests call it against a temp dir. The
/// package.json scaffold is written only when absent; an existing one is merged
/// so its `@opencode/plugin` pin becomes this binary's embedded version (every
/// other key and dependency preserved), and is left untouched with a warning
/// when it is unparseable, has a non-object JSON root, is unreadable, or cannot
/// be written. The
/// embedded agent/tool prose it delivers carries the coordinator-mediated
/// feedback cycle: the owning writer returns an ACTIONED/WONT-FIX claim and the
/// coordinator performs the shallow claim-vs-change check and then actions the
/// item (`apg_review_action`).
pub fn install_suite(opencode_dir: &Path) -> anyhow::Result<(usize, usize, usize)> {
    // opencode 2.x discovers its tool plugins in `plugins/`.
    let plugins_dir = opencode_dir.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    let agents_dir = opencode_dir.join("agents");
    std::fs::create_dir_all(&agents_dir)?;

    let pkg_path = opencode_dir.join("package.json");
    if pkg_path.exists() {
        match std::fs::read_to_string(&pkg_path) {
            Ok(existing) => match merge_plugin_pin(&existing, OPENCODE_PACKAGE_JSON) {
                Some(merged) => {
                    if let Err(e) = write_if_changed(&pkg_path, &merged) {
                        eprintln!(
                            "warning: could not write {} ({e}); leaving it unchanged — the suite's `@opencode/plugin` import will not resolve until the manifest is writable",
                            pkg_path.display()
                        );
                    }
                }
                None => eprintln!(
                    "warning: {} {}; leaving it unchanged — the suite's `@opencode/plugin` import will not resolve until it declares the dependency",
                    pkg_path.display(),
                    manifest_refusal_reason(&existing)
                        .unwrap_or("does not declare a `@opencode/plugin` dependency")
                ),
            },
            Err(e) => eprintln!(
                "warning: could not read {} ({e}); leaving it unchanged",
                pkg_path.display()
            ),
        }
    } else {
        std::fs::write(&pkg_path, OPENCODE_PACKAGE_JSON)?;
    }
    let mut suite_files = 0usize;
    for (name, content) in SUITE_TOOLS {
        if write_if_changed(&plugins_dir.join(name), content)? {
            suite_files += 1;
        }
    }
    // The shipped libs + upgrade guide live in `lib/`, beside the plugins,
    // outside opencode's plugin discovery.
    let lib_dir = opencode_dir.join("lib");
    std::fs::create_dir_all(&lib_dir)?;
    for (name, content) in SUITE_LIBS {
        if write_if_changed(&lib_dir.join(name), content)? {
            suite_files += 1;
        }
    }
    // A shipped plugin importing a `../lib/<name>` this suite does not ship is
    // discarded by opencode: warn per pair, naming the plugin and the lib. Init
    // still completes (non-fatal).
    for (plugin, lib) in missing_suite_lib_imports(SUITE_TOOLS, SUITE_LIBS) {
        eprintln!(
            "warning: shipped plugin `{plugin}` imports `../lib/{lib}`, which this suite does not ship; opencode will discard the plugin — install a matching apg build"
        );
    }
    // The upgrade guide the R10 gate's block text points at.
    // Best-effort with a warning: an unwritable ~/.config/opencode must not
    // fail init (mirrors the npm-install failure handling below).
    let upgrade_doc_path = lib_dir.join("apg-upgrade.md");
    match write_if_changed(&upgrade_doc_path, APG_UPGRADE_DOC) {
        Ok(true) => suite_files += 1,
        Ok(false) => {}
        Err(e) => eprintln!(
            "warning: could not install the upgrade guide into {} ({e}); the version-gate block text points at ~/.config/opencode/lib/apg-upgrade.md — re-run `apg init` once the location is writable",
            upgrade_doc_path.display()
        ),
    }
    let mut agents = 0usize;
    for (name, content) in AGENTS {
        if write_if_changed(&agents_dir.join(name), content)? {
            agents += 1;
        }
    }
    let pruned = prune_stale_suite(opencode_dir)?;
    Ok((suite_files, agents, pruned))
}

/// One `## vX.Y.Z` changelog entry: its parsed version, the version token as
/// written, and the raw content of its optional `### Migration` subsection
/// (empty when the entry has none).
struct ChangelogEntry {
    version: (u64, u64, u64),
    version_text: String,
    migration: String,
}

/// Parses the leading `X.Y[.Z]` of a version into a comparable tuple (a missing
/// patch is `0`). `None` for anything that is not at least two numeric
/// dot-separated components — a malformed changelog header costs its entry, not
/// the whole guide.
fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

/// Parses the changelog by convention (pure and infallible): a `## vX.Y.Z` line
/// whose version token parses starts an entry, and a `### Migration` line inside
/// an entry opens its migration content, which runs to the next heading. Prose
/// that merely mentions the heading is not one, and an unparseable version
/// header is skipped rather than fatal.
fn parse_changelog(changelog: &str) -> Vec<ChangelogEntry> {
    let mut entries: Vec<ChangelogEntry> = Vec::new();
    let mut in_migration = false;
    for line in changelog.lines() {
        let trimmed = line.trim();
        if let Some(token) = trimmed
            .strip_prefix("## v")
            .and_then(|rest| rest.split_whitespace().next())
            && let Some(version) = parse_semver(token)
        {
            entries.push(ChangelogEntry {
                version,
                version_text: token.to_string(),
                migration: String::new(),
            });
            in_migration = false;
            continue;
        }
        let Some(entry) = entries.last_mut() else {
            continue;
        };
        if trimmed == "### Migration" {
            in_migration = true;
        } else if trimmed.starts_with('#') {
            in_migration = false;
        } else if in_migration {
            entry.migration.push_str(line);
            entry.migration.push('\n');
        }
    }
    for entry in &mut entries {
        entry.migration = entry.migration.trim().to_string();
    }
    entries
}

/// Renders the `apg/migration-guide.md` body for a layout upgrading from
/// `old_version` to `new_version` over `changelog` — the pure, unit-tested core
/// of [`write_migration_guide`]. It selects every entry with
/// `old_version < version <= new_version` that carries a `### Migration`
/// section, ascending, and concatenates them under a header naming the range;
/// when none does — or the layout records no prior version (a fresh
/// `apg init`) — the guide says so instead of listing tasks.
pub fn render_migration_guide(
    changelog: &str,
    old_version: Option<&str>,
    new_version: &str,
) -> String {
    let new = parse_semver(new_version).unwrap_or((u64::MAX, u64::MAX, u64::MAX));
    // A malformed old version is treated as the floor: the guide errs toward
    // listing the migration rather than silently skipping it.
    let old = old_version.map(|v| parse_semver(v).unwrap_or((0, 0, 0)));

    let entries = parse_changelog(changelog);
    let mut selected: Vec<&ChangelogEntry> = entries
        .iter()
        .filter(|e| {
            !e.migration.is_empty() && old.is_some_and(|o| e.version > o) && e.version <= new
        })
        .collect();
    selected.sort_by_key(|e| e.version);

    let mut out = String::from(
        "# apg migration guide\n\n\
         Written by `apg init`; read and worked by the **migration-agent**, which \
         finds it here in the repo's `apg/` dir.\n\n",
    );
    let Some(from) = old_version else {
        out.push_str(&format!(
            "No migration required: this layout records no prior version (a fresh \
             `apg init` at apg {new_version}), so there is nothing to migrate.\n"
        ));
        return out;
    };
    if selected.is_empty() {
        out.push_str(&format!(
            "No migration required: the changelog records no `### Migration` section \
             in the range ({from}, {new_version}] — no durable-spec change lands \
             between the layout version and apg {new_version}.\n"
        ));
        return out;
    }
    out.push_str(&format!(
        "The layout was at apg {from}; this binary is apg {new_version}. Run the \
         **migration-agent** to work the tasks below, then re-run `apg scan`.\n\n\
         ## Migration: {from} → {new_version}\n"
    ));
    for entry in selected {
        out.push_str(&format!(
            "\n### v{}\n\n{}\n",
            entry.version_text, entry.migration
        ));
    }
    out
}

/// Writes the guide [`render_migration_guide`] describes into
/// `apg/migration-guide.md`, best-effort — an unwritable `apg/` warns rather
/// than failing init (mirrors the upgrade-guide install). `old_version` is the
/// layout version captured **before** [`version_gate::ensure_config_version`]
/// rewrote it; `None` on a fresh init. Idempotent: an unchanged body leaves the
/// file alone.
fn write_migration_guide(apg_dir: &Path, old_version: Option<&str>) {
    let body = render_migration_guide(CHANGELOG, old_version, env!("CARGO_PKG_VERSION"));
    let path = apg_dir.join(MIGRATION_GUIDE);
    if let Err(e) = write_if_changed(&path, &body) {
        eprintln!(
            "warning: could not write {} ({e}); re-run `apg init` once the location is writable",
            path.display()
        );
    }
}

/// `apg init [dir]`: create the committed `apg/` layout (config.json carrying
/// the binary-managed layout `version` + `.trans/` + the project-worktrees
/// dir + the gitignored `.scratch/` research dir + the changelog-sliced
/// `migration-guide.md`), install (or update) the
/// opencode apg tool suite + the ten
/// distributed agents + the upgrade guide into `~/.config/opencode/`, scaffold the
/// repo `.gitignore` for the apg layout entries (`apg/.trans/`,
/// `apg/.worktrees/`, `apg/.scratch/`) and the `.gitattributes` merge-driver
/// binding for `apg/layers/**` (with the repo-local driver command), and warn
/// loudly about any project-local
/// `.opencode/` files that duplicate the installed suite (never deletes
/// anything).
/// Project-specific implementer/reviewer agents are installed into the
/// project `.opencode/` by the agent-builder, not by init; that template
/// delivers the coordinator-mediated writer/reviewer grant shape — writers
/// hold the read-only `apg_review` channel and return a claim, and the
/// coordinator performs the shallow claim-vs-change check and then actions the
/// item — so a scaffolded reviewer never inherits writer-action wording. Init
/// is the layout's versioning/upgrade act (R9/R10): it re-runs idempotently
/// and writes the binary version into `apg/config.json` (every other field —
/// `cache` and `ignore` — is preserved; classification is built-in-only)
/// only after the built-in `main` registry row and the suite install have
/// landed — `apg scan` and `apg project start` refuse to touch a layout
/// whose version is missing or does not share the binary's major.minor.
pub(crate) fn cmd_init(args: &[String]) -> anyhow::Result<()> {
    let dir = if args.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(&args[0])
    };
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());

    // `apg init` is a main-checkout operation: it scaffolds the committed
    // `apg/` layout and the repo `.gitignore`, which belong to the main
    // checkout whose tree every linked worktree shares. Discovered tolerantly
    // FROM THE TARGET DIR (not cwd): a target outside any git repository is the
    // pre-git bootstrap init must keep serving, so a discovery error proceeds.
    if let Ok(repo) = git2::Repository::discover(&dir) {
        // A linked worktree's gitdir is `<main>/.git/worktrees/<name>`; the
        // main checkout's own gitdir is `<main>/.git` (the `git::repo_identity`
        // derivation).
        let gitdir = repo
            .path()
            .canonicalize()
            .unwrap_or_else(|_| repo.path().to_path_buf());
        let gitdir_parent = gitdir.parent().unwrap_or(&gitdir);
        if gitdir_parent.file_name().is_some_and(|n| n == "worktrees") {
            let main_root = gitdir_parent
                .parent()
                .and_then(|g| g.parent())
                .unwrap_or(&gitdir);
            let worktree = repo
                .workdir()
                .map(|w| w.canonicalize().unwrap_or_else(|_| w.to_path_buf()))
                .unwrap_or_else(|| dir.clone());
            anyhow::bail!(
                "refused: `apg init` is a main-checkout operation — the target {} is inside the linked worktree {} (main checkout: {}). Fix: run `apg init` from the main checkout {}.",
                dir.display(),
                worktree.display(),
                main_root.display(),
                main_root.display()
            );
        }
    }

    let apg_dir = dir.join(specs::LAYOUT);
    std::fs::create_dir_all(apg_dir.join(specs::TRANS))?;
    // The project-worktrees dir (gitignored; `project start` nests each
    // project's worktree under it). Scaffolded even before git exists — the
    // dir itself is what libgit2's worktree add needs as a parent.
    std::fs::create_dir_all(apg_dir.join(git::WORKTREES))?;
    // The scratch dir (gitignored; the researcher agent writes its markdown
    // research results here, nothing else). Scaffolded by init so the write
    // grant has a parent the moment a project exists, and so a worktree copy
    // of the layout carries it.
    std::fs::create_dir_all(apg_dir.join(specs::SCRATCH))?;
    let cfg_path = apg_dir.join("config.json");
    if !cfg_path.exists() {
        std::fs::write(&cfg_path, DEFAULT_CONFIG_JSON)?;
    }
    // Capture the PREVIOUS version first: it is the "from" bound of the
    // migration guide below. The binary-managed version field itself (R9) is
    // written LAST, once the `main` registry row and the suite install have
    // landed — writing it early would make a retry see a current version, skip
    // the guide slice, and never finish the upgrade.
    let old_version = version_gate::config_version(&apg_dir);
    // The changelog-sliced migration guide (best-effort): the migration-agent
    // reads it from the repo's apg/ dir and works the tasks for the delta. It
    // is written ONLY when the layout version actually advances — a same-version
    // re-init is a no-op and must not clobber a still-pending guide. It is also
    // written BEFORE the version write below, so a failed guide write leaves the
    // layout on its old version and re-running `apg init` re-slices the same
    // (old, new] range.
    if old_version.as_deref() != Some(env!("CARGO_PKG_VERSION")) {
        write_migration_guide(&apg_dir, old_version.as_deref());
    }

    // Register the built-in `main` row in the main checkout's project registry
    // (`<main>/apg/.trans/projects.db`) on every init. Git is discovered
    // tolerantly from the target: outside a repository (the pre-git bootstrap)
    // the target itself is the main root and the row carries no branch. A
    // re-init refreshes the worktree and branch, clears the owner, and keeps the
    // original creation time — `main` is one row however often init runs.
    let identity = git::repo_identity(&apg_dir).ok();
    let main_root = identity
        .as_ref()
        .map(|id| id.main_root.clone())
        .unwrap_or_else(|| dir.clone());
    let branch = identity.and_then(|id| id.branch);
    let path = registry::registry_path(&main_root);
    let reg = registry::Registry::open(&path)
        .with_context(|| format!("opening the project registry at {}", path.display()))?;
    // The write-side lookup: a `main` row this binary cannot decode (written by
    // another binary version) is treated as absent and a fresh row upserted, so
    // init heals the index instead of aborting on it.
    let mut entry = match reg.get_or_absent("main")? {
        Some(existing) => existing,
        None => registry::RegistryEntry::new("main", &main_root),
    };
    entry.worktree = main_root;
    entry.branch = branch;
    entry.owner = None;
    reg.put(&entry)?;

    let opencode_dir = user_opencode_dir()?;
    let (suite_files, agents, pruned) = install_suite(&opencode_dir)?;

    // The binary-managed version field (R9) is the LAST mutation of the upgrade
    // act: it names only a version whose built-in `main` registry row and suite
    // install both landed. A registry or suite-install failure above returns
    // before this line, so the previous version stays in place and re-running
    // `apg init` resumes the upgrade instead of short-circuiting on a version
    // that claims work it never did.
    version_gate::ensure_config_version(&apg_dir, env!("CARGO_PKG_VERSION"))?;

    // Re-run `bun install` only when the installed `@opencode/plugin` directory
    // is absent, or its version is known and differs from the pin this binary
    // embeds (the same `OPENCODE_PACKAGE_JSON` `merge_plugin_pin` merges). A
    // present directory whose version is unknown — a bare `node_modules` stub
    // or an unreadable manifest — needs no network work: a re-init whose tree
    // already matches the pin skips the install, and an unknown version cannot
    // justify one.
    let plugin_dir = opencode_dir
        .join("node_modules")
        .join("@opencode")
        .join("plugin");
    let pinned = serde_json::from_str::<serde_json::Value>(OPENCODE_PACKAGE_JSON)
        .ok()
        .and_then(|m| {
            m["dependencies"]["@opencode/plugin"]
                .as_str()
                .map(str::to_owned)
        });
    let installed = std::fs::read_to_string(plugin_dir.join("package.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|m| m["version"].as_str().map(str::to_owned));
    let stale = matches!((&pinned, &installed), (Some(p), Some(i)) if p != i);
    if !plugin_dir.is_dir() || stale {
        let status = Command::new("bun")
            .arg("install")
            .current_dir(&opencode_dir)
            .status();
        match status {
            Ok(s) if s.success() => {}
            _ => eprintln!(
                "warning: could not bun install in {}; run `bun install` there for the plugin import to resolve.",
                opencode_dir.display()
            ),
        }
    }

    if suite_files == 0 && agents == 0 {
        println!(
            "Initialized apg/ (config.json v{} + .trans/ + .worktrees/ + .scratch/); {} suite files + {} agents already up to date in {}",
            env!("CARGO_PKG_VERSION"),
            SUITE_TOOLS.len() + SUITE_LIBS.len() + 1,
            AGENTS.len(),
            opencode_dir.display()
        );
    } else {
        println!(
            "Initialized apg/ (config.json v{} + .trans/ + .worktrees/ + .scratch/) and installed/updated {} of {} suite files + {} of {} agents in {}",
            env!("CARGO_PKG_VERSION"),
            suite_files,
            SUITE_TOOLS.len() + SUITE_LIBS.len() + 1,
            agents,
            AGENTS.len(),
            opencode_dir.display()
        );
    }
    if pruned > 0 {
        println!(
            "pruned {} stale apg suite file(s) from {} (removed from the suite in a newer release)",
            pruned,
            opencode_dir.display()
        );
    }

    scaffold_gitignore(&dir)?;
    scaffold_merge_driver(&dir)?;
    // Match the committed backlog mode: the local `apg/backlog/` gitignore
    // entry, the additive `durable` + `apg/backlog/**` ignore config, and the
    // whole-directory tracking switch (staged, not committed — the user commits
    // after init).
    scaffold_backlog_layout(&dir)?;

    let project_opencode = dir.join(".opencode");
    let dupes = duplicate_install_files(&project_opencode, &opencode_dir);
    if !dupes.is_empty() {
        eprintln!(
            "!! WARNING: {} file(s) in {} duplicate the installed apg suite in {}:",
            dupes.len(),
            project_opencode.display(),
            opencode_dir.display()
        );
        for p in &dupes {
            eprintln!("     {}", p.strip_prefix(&dir).unwrap_or(p).display());
        }
        eprintln!(
            "   The project .opencode should hold only project-specific agents (installed by \
             agent-builder); these shadow the installed versions. Remove them if unintended."
        );
    }
    Ok(())
}

/// The apg-owned entries `apg init` scaffolds into the repo `.gitignore`:
/// the gitignored transient `apg/.trans/` (the derived database, the transient
/// plan and feedback mirrors, and logs),
/// the project worktrees dir `apg/.worktrees/` — one entry covers every
/// `<project>` nested under it (R9) — and the scratch dir `apg/.scratch/`,
/// which holds the gitignored markdown research results the researcher agent
/// writes. Durable `apg/` data (config, specs, notes) stays committed above
/// them.
const GITIGNORE_APG_ENTRIES: &[&str] = &["apg/.trans/", "apg/.worktrees/", "apg/.scratch/"];

/// Ensures the repo `.gitignore` carries the apg layout entries (each added
/// if missing; other lines untouched), so the durable `apg/` data is
/// committed and only transient state (the derived database, the plan and
/// feedback mirrors, and logs),
/// project worktrees and the researcher agent's markdown research results in
/// the scratch dir are ignored. `apg init` scaffolds all three; `apg project
/// start` calls the same scaffolder to self-heal a repo whose entries were
/// dropped (it commits the change itself). Returns whether the file was
/// modified.
pub fn scaffold_gitignore(dir: &Path) -> anyhow::Result<bool> {
    let p = dir.join(".gitignore");
    let content = std::fs::read_to_string(&p).unwrap_or_default();
    let lines: Vec<&str> = content.lines().collect();
    let mut missing: Vec<&str> = Vec::new();
    for entry in GITIGNORE_APG_ENTRIES {
        // Both spellings count as present (git treats `dir/` and `dir`
        // equivalently for a directory entry).
        let bare = entry.trim_end_matches('/');
        let present = lines.iter().any(|l| l.trim().trim_end_matches('/') == bare);
        if !present {
            missing.push(entry);
        }
    }
    if missing.is_empty() {
        return Ok(false);
    }
    let mut out = content.clone();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(
        "# apg layout entries (transient/worktree dirs; committed apg/ data lives above them)\n",
    );
    for entry in &missing {
        out.push_str(entry);
        out.push('\n');
    }
    std::fs::write(&p, out)?;
    Ok(true)
}

/// The merge driver `apg init` registers for the durable spec node files: the
/// name the `.gitattributes` binding and the repo-local driver command share.
const MERGE_DRIVER_NAME: &str = "apg-durable-node";

/// The command the repo-local `merge.<driver>.driver` config runs for a
/// conflicted `apg/layers/**` node file or `apg/backlog/**` item file (git
/// passes the base/ours/theirs paths plus `%P`, the real working-tree path).
const MERGE_DRIVER_COMMAND: &str = "apg spec merge-driver %O %A %B %P";

/// Ensures the repo `.gitattributes` binds both `apg/layers/**` node files and
/// `apg/backlog/**` item files to the durable-spec merge driver and the
/// repository's own config carries its command. Additive and idempotent: a
/// missing binding line is appended (every other line left untouched) and
/// `merge.<driver>.driver` is set only when absent (via
/// [`git::config::ensure_repo_config_value`] — a user-changed command is never
/// overwritten). No git CLI is shelled out to. The config half is skipped when
/// `dir` is outside any git repository (the pre-git bootstrap `apg init`
/// serves); the `.gitattributes` half is still written. Returns whether
/// `.gitattributes` was modified.
pub fn scaffold_merge_driver(dir: &Path) -> anyhow::Result<bool> {
    let bindings = [
        format!("apg/layers/** merge={MERGE_DRIVER_NAME}"),
        format!("apg/backlog/** merge={MERGE_DRIVER_NAME}"),
    ];
    let p = dir.join(".gitattributes");
    let mut out = std::fs::read_to_string(&p).unwrap_or_default();
    let mut changed = false;
    for binding in &bindings {
        if out.lines().any(|l| l.trim() == binding.as_str()) {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(binding);
        out.push('\n');
        changed = true;
    }
    if changed {
        std::fs::write(&p, out)?;
    }
    if let Ok(repo) = git2::Repository::discover(dir) {
        let key = format!("merge.{MERGE_DRIVER_NAME}.driver");
        git::config::ensure_repo_config_value(&repo, &key, MERGE_DRIVER_COMMAND)?;
    }
    Ok(changed)
}

/// The whole-directory `.gitignore` entry for the backlog queue in **local**
/// mode (items are gitignored); durable mode removes it so items are tracked.
const BACKLOG_GITIGNORE_ENTRY: &str = "apg/backlog/";

/// The committed `apg/config.json` `ignore` glob that keeps the backlog item
/// markdown out of the scan in **both** modes (durable included, where the
/// items are tracked).
const BACKLOG_IGNORE_GLOB: &str = "apg/backlog/**";

/// Heals the backlog queue layout to the repository's committed mode
/// (`apg/config.json`'s `durable` flag; absent = local). It is the backlog
/// sibling of [`scaffold_gitignore`]/[`scaffold_merge_driver`], called by
/// `apg init` (and `apg project start`'s self-heal, which commits the result):
///
/// - **config**: makes the additive `durable` flag explicit (writing `false`
///   when absent) and ensures the `ignore` list carries `apg/backlog/**`,
///   preserving every other field/user rule — so the scan produces no File
///   nodes for item markdown in either mode.
/// - **gitignore**: local mode keeps the whole-directory `apg/backlog/` entry
///   (added if missing); durable mode removes it (only our line, other lines
///   untouched; idempotent both ways).
/// - **tracking**: inside a git repository it switches **every** item in one
///   step — durable stages the whole `apg/backlog/` directory, local drops
///   every tracked `apg/backlog/` path from the index (files left on disk) —
///   so no item is left half-tracked. Outside a repository (the pre-git init
///   bootstrap) the config/gitignore halves still apply and this is skipped.
///
/// It never commits: `apg init` leaves the staged change for the user's own
/// commit, and `apg project start` commits the healed layout itself. Returns
/// whether anything (config, `.gitignore`, or the tracked set) changed.
pub fn scaffold_backlog_layout(dir: &Path) -> anyhow::Result<bool> {
    let apg_dir = dir.join(specs::LAYOUT);

    // Config: read the committed mode first (absent = local), then make the
    // mode explicit and ensure the scan-exclusion glob — additive, every other
    // field preserved. Mirrors `version_gate::ensure_config_version`'s
    // read-modify-write.
    let cfg_path = apg_dir.join("config.json");
    let text =
        std::fs::read_to_string(&cfg_path).unwrap_or_else(|_| DEFAULT_CONFIG_JSON.to_string());
    let durable = crate::classify::parse_durable(&text)?;
    let mut value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", cfg_path.display()))?;
    let obj = value.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "{} must be a JSON object to carry the backlog mode",
            cfg_path.display()
        )
    })?;
    let mut config_changed = false;
    if !obj.contains_key("durable") {
        obj.insert("durable".to_string(), serde_json::Value::Bool(durable));
        config_changed = true;
    }
    let ignore = obj
        .entry("ignore".to_string())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    let arr = ignore.as_array_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "{}: `ignore` must be a JSON array of glob strings",
            cfg_path.display()
        )
    })?;
    if !arr.iter().any(|v| v.as_str() == Some(BACKLOG_IGNORE_GLOB)) {
        arr.push(serde_json::Value::String(BACKLOG_IGNORE_GLOB.to_string()));
        config_changed = true;
    }
    if config_changed {
        let mut out = serde_json::to_string_pretty(&value)?;
        out.push('\n');
        std::fs::write(&cfg_path, out)?;
    }

    // Gitignore: match the mode, whole-directory. Local keeps `apg/backlog/`
    // present; durable removes only our line (idempotent both ways).
    let gi_path = dir.join(".gitignore");
    let content = std::fs::read_to_string(&gi_path).unwrap_or_default();
    let is_backlog_line = |line: &str| {
        line.trim().trim_end_matches('/') == BACKLOG_GITIGNORE_ENTRY.trim_end_matches('/')
    };
    let has_entry = content.lines().any(is_backlog_line);
    let mut ignore_changed = false;
    if durable {
        if has_entry {
            let kept: Vec<&str> = content
                .lines()
                .filter(|line| !is_backlog_line(line))
                .collect();
            let mut out = kept.join("\n");
            if content.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            std::fs::write(&gi_path, out)?;
            ignore_changed = true;
        }
    } else if !has_entry {
        let mut out = content;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(BACKLOG_GITIGNORE_ENTRY);
        out.push('\n');
        std::fs::write(&gi_path, out)?;
        ignore_changed = true;
    }

    // Tracking: switch the whole directory in one step so no item is left
    // half-tracked. Durable stages every path under `apg/backlog/`; local drops
    // every tracked path under it from the index (the files stay on disk).
    // Skipped outside a git repository, so the pre-git init bootstrap still
    // succeeds; the index write is idempotent.
    let mut tracked_changed = false;
    if let Ok(repo) = git2::Repository::discover(dir)
        && let Some(workdir) = repo.workdir()
    {
        let base = workdir
            .canonicalize()
            .unwrap_or_else(|_| workdir.to_path_buf());
        let backlog_abs = dir
            .canonicalize()
            .unwrap_or_else(|_| dir.to_path_buf())
            .join(specs::LAYOUT)
            .join("backlog");
        let rel = backlog_abs
            .strip_prefix(&base)
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|_| PathBuf::from(specs::LAYOUT).join("backlog"))
            .to_string_lossy()
            .replace('\\', "/");
        let prefix = format!("{rel}/");
        let in_backlog = |path: &[u8]| {
            let path = String::from_utf8_lossy(path);
            path.as_ref() == rel.as_str() || path.starts_with(prefix.as_str())
        };
        if let Ok(mut index) = repo.index() {
            let before: Vec<Vec<u8>> = index
                .iter()
                .filter(|e| in_backlog(&e.path))
                .map(|e| e.path.clone())
                .collect();
            if durable {
                if backlog_abs.is_dir() {
                    index.add_all([rel.as_str()], git2::IndexAddOption::FORCE, None)?;
                }
            } else {
                index.remove_all([rel.as_str()], None)?;
            }
            let after: Vec<Vec<u8>> = index
                .iter()
                .filter(|e| in_backlog(&e.path))
                .map(|e| e.path.clone())
                .collect();
            tracked_changed = before != after;
            if tracked_changed {
                index.write()?;
            }
        }
    }

    Ok(config_changed || ignore_changed || tracked_changed)
}

#[cfg(test)]
mod tests;
