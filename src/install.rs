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

use crate::git::StatusSource;
use crate::{backlog, git, registry, specs, version_gate};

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
    // Layout upgrade (the main-checkout version-advancing counterpart to init).
    (
        "apg_upgrade.ts",
        include_str!("../opencode-suite/tools/apg_upgrade.ts"),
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
        "apg_plan_start.ts",
        include_str!("../opencode-suite/tools/apg_plan_start.ts"),
    ),
    (
        "apg_plan_cancel.ts",
        include_str!("../opencode-suite/tools/apg_plan_cancel.ts"),
    ),
    (
        "apg_plan_note.ts",
        include_str!("../opencode-suite/tools/apg_plan_note.ts"),
    ),
    (
        "apg_plan_verify.ts",
        include_str!("../opencode-suite/tools/apg_plan_verify.ts"),
    ),
    // Deterministic durable-spec lint (apg spec lint), the read-only pre-pass the
    // requirements, domain, solution and constraints reviewers run ahead of their
    // review stamps before their semantic review, beside the plan-review pass.
    (
        "apg_spec_lint.ts",
        include_str!("../opencode-suite/tools/apg_spec_lint.ts"),
    ),
    // The reviewer stamp surface: the signed relevant-set stamp (`apg plan stamp <project> <name>`).
    (
        "apg_stamp.ts",
        include_str!("../opencode-suite/tools/apg_stamp.ts"),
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
    (
        "apg_backlog_complete.ts",
        include_str!("../opencode-suite/tools/apg_backlog_complete.ts"),
    ),
    (
        "apg_backlog_block.ts",
        include_str!("../opencode-suite/tools/apg_backlog_block.ts"),
    ),
    (
        "apg_backlog_unblock.ts",
        include_str!("../opencode-suite/tools/apg_backlog_unblock.ts"),
    ),
    (
        "apg_backlog_archive.ts",
        include_str!("../opencode-suite/tools/apg_backlog_archive.ts"),
    ),
    (
        "apg_backlog_prune.ts",
        include_str!("../opencode-suite/tools/apg_backlog_prune.ts"),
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

/// Plugin **directory** suite files installed by `apg init` under
/// `~/.config/opencode/plugins/`. Unlike `SUITE_TOOLS` (loose files), each entry
/// is a path relative to `plugins/` — `apg_status/tui.tsx` lands at
/// `plugins/apg_status/tui.tsx` — plus its embedded content. opencode compiles
/// this JSX with its own Solid/OpenTUI instances, which is what keeps the
/// status sidebar repainting; the file reaches the shared lib at
/// `../../lib/apg.ts` (installed beside the plugins).
pub const SUITE_PLUGIN_DIRS: &[(&str, &str)] = &[(
    "apg_status/tui.tsx",
    include_str!("../opencode-suite/plugins/apg_status/tui.tsx"),
)];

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

This guide is installed by `apg init` on a fresh layout and refreshed by
`apg upgrade` on an existing one, at
`~/.config/opencode/lib/apg-upgrade.md`; the version gate's block text points
here.

## What the `version` field is

`apg/config.json` (the committed layout config at the repo root) carries a
**binary-managed `version` field** — for example `"version": "0.10.4"`. It
records which apg binary last initialized or upgraded the layout. It is not a
user setting: `apg init` writes it on a fresh layout and `apg upgrade` rewrites
it on an existing one. The rest of the file (the `cache` and `ignore`
sections) is yours; code-type classification is built-in-only and needs no
config — never hand-edit the `version` field.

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

`apg init` is the fresh-layout entry point; `apg upgrade` is the upgrade act.
A repo never created by `apg init` has no versioned layout at all, and a layout
whose version trails the binary is advanced by `apg upgrade`.

## Two commands: `apg init` vs `apg upgrade`

- **`apg init`** creates a **fresh** layout only. It refuses an existing
  `apg/config.json` (naming `apg upgrade` as the layout-advancing command) and
  heals a partial `apg/` directory that has no config yet.
- **`apg upgrade`** advances an **existing** layout to this binary's version. It
  rewrites `apg/config.json`'s `version` **last**, slices the `### Migration`
  sections of `CHANGELOG.md` into `apg/migration-guide.md`, heals the backlog
  layout and the `.gitignore`/`.gitattributes` bindings, re-installs the
  opencode suite and distributed agents write-if-changed, refreshes the built-in
  `main` registry row, and makes exactly **one** commit of the healed layout on
  the main checkout. A version crossing also prints stable machine-readable
  follow-up advice: `advice: agent-builder` always, plus
  `advice: migration-agent` only when at least one `### Migration` section was
  sliced. Both commands are main-checkout operations and refuse a linked
  worktree; `apg upgrade` additionally refuses a dirty checkout or a layout
  newer than the binary.

## Upgrade steps

1. Re-run **`apg upgrade`** from the repo root. It is idempotent (a
   same-version layout is a no-op) and preserves every other `apg/config.json`
   field (`cache`, `ignore`); it writes the current binary version, heals the
   layout, re-installs/updates the opencode apg suite (tools, agents, this
   guide), and commits the healed layout itself.
2. Re-run the blocked command: `apg scan`, or `apg project start <name>`.
3. **Layout newer than the binary** (the block text says so): upgrade apg
   first — `brew upgrade apg` (or the matching frontend formulae), the
   `install.sh` installer, or a newer release — then `apg upgrade`, then re-run
   the blocked command.
4. **Release follow-up, in order**: install the release → run `apg upgrade` on
   the main checkout (it advances the layout and prints its advice lines) →
   dispatch `agent-builder` (and `migration-agent` too when it was advised).
   opencode 2.x hot-reloads its config and agent definitions, so no restart is
   needed; a restart still applies when `~/.config/opencode` is a symlink (which
   may defeat the file watcher), when environment variables, service settings or
   the opencode binary itself change, and after an `apg init` or `apg upgrade` that changed the
   `@opencode/plugin` pin (and ran `bun install`) until that is verified.
5. **The reviewer became a distributed agent.** When upgrading to the release
   that first distributes `implementation-phase-reviewer.md` (0.18.0), a repo
   that already carries its own repo-local
   `.opencode/agents/implementation-phase-reviewer.md` will see `apg upgrade`'s
   duplicate-install warning. That warning is correct — `apg upgrade` never
   deletes anything — so **manually remove** the local
   `.opencode/agents/implementation-phase-reviewer.md` (the installed copy in
   `~/.config/opencode/agents/` now shadows it), then re-run `apg upgrade`.

## Common issues

- **"declares no layout version"** — the layout predates layout versioning, or
  was created without `apg init` (an old `apg scan` created only
  `apg/.trans/`), so `apg upgrade` has no version to advance from. Fix: remove
  or rename `apg/config.json` (preserving its `cache` and `ignore` sections),
  then run `apg init` to recreate the config at the current version.
- **"not a valid version"** — the field was hand-edited into something
  unparseable. Fix: remove or rename `apg/config.json` (preserving its `cache`
  and `ignore` sections), then run `apg init` to rewrite the field.
- **"config.json does not exist"** — no versioned layout here yet. Fix:
  `apg init` (the fresh-layout entry point), then re-run; on a partial `apg/`
  directory it heals the layout.
- **Worktree scaffolding missing** — `apg init` scaffolds `apg/.worktrees/`
  and its `.gitignore` entry on a fresh layout and `apg upgrade` heals both on
  an existing one; `apg project start` also self-heals both when absent, so
  this resolves itself on the next start.
- **`apg upgrade` warns that `.opencode/agents/implementation-phase-reviewer.md`
  duplicates the installed suite** — expected when upgrading to the release
  that first distributes the reviewer (0.18.0): the local file is a leftover
  repo-local copy that now shadows the installed one. `apg upgrade` never
  deletes anything, so **manually remove** the local
  `.opencode/agents/implementation-phase-reviewer.md` and re-run `apg upgrade`.
- **`apg/config.json` looks reformatted** — the JSON file is rewritten when the
  version changes; every other field's *content* is preserved (only
  whitespace/field order may normalize). Code-type classification is
  built-in-only, so there are no code_type rules to carry. Never re-add the
  version by hand afterwards — re-run `apg upgrade`.
"#;

/// The `codebase-navigator.md` agent file that `apg init` installs into
/// `~/.config/opencode/`. Auto-discovered by opencode from
/// `~/.config/opencode/agents/*.md`; configured to use the apg suite tools and
/// to guide the user through running `apg scan` on the CLI (there is no in-chat
/// scan tool). Single-sourced from the repo's own agent file.
const CODEBASE_NAVIGATOR_AGENT: &str =
    include_str!("../opencode-suite/agents/codebase-navigator.md");

/// The sixteen distributed agents that `apg init` installs into
/// `~/.config/opencode/agents/` (SPEC R13/R15): the navigator plus the fifteen —
/// the four tier writers and their four tier reviewers (requirements, domain,
/// solution and constraints) beside the spec/plan/review/builder/research/
/// migration/conflict-resolution agents — including the
/// `implementation-phase-reviewer`, the hidden read-only `researcher` that
/// settles escalated questions, and the `conflict-resolver` that works a
/// dispatched merge conflict — single-sourced from the repo's
/// `opencode-suite/agents/`.
pub const AGENTS: &[(&str, &str)] = &[
    ("codebase-navigator.md", CODEBASE_NAVIGATOR_AGENT),
    (
        "requirements-writer.md",
        include_str!("../opencode-suite/agents/requirements-writer.md"),
    ),
    (
        "domain-writer.md",
        include_str!("../opencode-suite/agents/domain-writer.md"),
    ),
    (
        "solution-writer.md",
        include_str!("../opencode-suite/agents/solution-writer.md"),
    ),
    (
        "constraints-writer.md",
        include_str!("../opencode-suite/agents/constraints-writer.md"),
    ),
    (
        "plan-writer.md",
        include_str!("../opencode-suite/agents/plan-writer.md"),
    ),
    (
        "requirements-reviewer.md",
        include_str!("../opencode-suite/agents/requirements-reviewer.md"),
    ),
    (
        "domain-reviewer.md",
        include_str!("../opencode-suite/agents/domain-reviewer.md"),
    ),
    (
        "solution-reviewer.md",
        include_str!("../opencode-suite/agents/solution-reviewer.md"),
    ),
    (
        "constraints-reviewer.md",
        include_str!("../opencode-suite/agents/constraints-reviewer.md"),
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

/// The ever-shipped distributed agent filenames — every apg-owned name in
/// `~/.config/opencode/agents/` any release has installed: the sixteen shipped
/// templates plus the retired `spec-writer.md` and `spec-review.md`. `apg init`
/// prunes any of these that the current release no longer ships (a user's own
/// same-named agent is the accepted edge).
const KNOWN_AGENT_FILES: &[&str] = &[
    "codebase-navigator.md",
    "requirements-writer.md",
    "domain-writer.md",
    "solution-writer.md",
    "constraints-writer.md",
    "plan-writer.md",
    "requirements-reviewer.md",
    "domain-reviewer.md",
    "solution-reviewer.md",
    "constraints-reviewer.md",
    "plan-review.md",
    "implementation-phase-reviewer.md",
    "agent-builder.md",
    "migration-agent.md",
    "researcher.md",
    "conflict-resolver.md",
    "spec-writer.md",
    "spec-review.md",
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
    "@opencode/plugin": "2.5.1"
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

/// Installs (or updates) the embedded plugin-directory files (`SUITE_PLUGIN_DIRS`)
/// under `<opencode_dir>/plugins/`, creating each file's parent directory and
/// writing only when missing or changed (so a re-install updates an edited file
/// and leaves an unchanged one untouched). Returns the number of files written.
pub(crate) fn install_plugin_dirs(opencode_dir: &Path) -> std::io::Result<usize> {
    let plugins_dir = opencode_dir.join("plugins");
    let mut written = 0usize;
    for (rel, content) in SUITE_PLUGIN_DIRS {
        let path = plugins_dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if write_if_changed(&path, content)? {
            written += 1;
        }
    }
    Ok(written)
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

/// Prune stale apg-managed entries from the user-level install
/// (`~/.config/opencode/`): `plugins/apg_*.ts` loose files and `plugins/apg_*/`
/// directories (the `apg_` prefix is the apg namespace), plus the known
/// distributed agent names that a newer release removed from the suite. A
/// plugin directory is stale when `SUITE_PLUGIN_DIRS` no longer names it; it is
/// removed whole. The prune is scoped to the `~/.config/opencode/` root alone —
/// it never reads or writes anything under `~/.opencode/`. Anything not owned
/// by apg (a user's own plugins, plugin directories, or agents) is preserved
/// untouched. `apg init` already overwrites edited suite files via
/// `write_if_changed`, so removing the same owned set is consistent. Returns
/// the number of entries pruned (one per loose file or plugin directory).
pub fn prune_stale_suite(opencode_dir: &Path) -> std::io::Result<usize> {
    let current_tools: std::collections::HashSet<&str> =
        SUITE_TOOLS.iter().map(|(n, _)| *n).collect();
    let current_agents: std::collections::HashSet<&str> = AGENTS.iter().map(|(n, _)| *n).collect();
    // The top-level `plugins/` directory each shipped plugin-directory file
    // lives under (`apg_status/tui.tsx` → `apg_status`).
    let current_plugin_dirs: std::collections::HashSet<&str> = SUITE_PLUGIN_DIRS
        .iter()
        .filter_map(|(rel, _)| rel.split('/').next())
        .collect();
    let mut pruned = 0;

    let plugins_dir = opencode_dir.join("plugins");
    if let Ok(entries) = std::fs::read_dir(&plugins_dir) {
        for e in entries.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if p.is_dir() {
                if name.starts_with("apg_") && !current_plugin_dirs.contains(name) {
                    std::fs::remove_dir_all(&p)?;
                    pruned += 1;
                }
            } else if name.starts_with("apg_")
                && name.ends_with(".ts")
                && !current_tools.contains(name)
            {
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
/// sixteen distributed agents into `agents/`, and `package.json` at the root —
/// each written only when missing or changed — then prunes stale apg-owned
/// files. Returns `(suite files written/updated, agents written/updated, files
/// pruned)` — the two populations counted separately. `cmd_init` (a fresh
/// layout) and `cmd_upgrade` (an existing one) call it against
/// `~/.config/opencode/`; tests call it against a temp dir. The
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
            "warning: could not install the upgrade guide into {} ({e}); the version-gate block text points at ~/.config/opencode/lib/apg-upgrade.md — once the location is writable, re-run `apg upgrade` on an existing layout (or `apg init` on a fresh config-less target) to install it",
            upgrade_doc_path.display()
        ),
    }
    let mut agents = 0usize;
    for (name, content) in AGENTS {
        if write_if_changed(&agents_dir.join(name), content)? {
            agents += 1;
        }
    }
    // The plugin-directory files (`plugins/apg_status/…`), counted with the
    // loose tool/lib files in `suite_files`.
    suite_files += install_plugin_dirs(opencode_dir)?;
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
    render_migration_guide_with_count(changelog, old_version, new_version).0
}

/// [`render_migration_guide`] plus the number of `### Migration` sections it
/// sliced, so `write_migration_guide` can report whether there is migration
/// work (and `apg upgrade` can advise the migration-agent only then).
fn render_migration_guide_with_count(
    changelog: &str,
    old_version: Option<&str>,
    new_version: &str,
) -> (String, usize) {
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
        return (out, 0);
    };
    if selected.is_empty() {
        out.push_str(&format!(
            "No migration required: the changelog records no `### Migration` section \
             in the range ({from}, {new_version}] — no durable-spec change lands \
             between the layout version and apg {new_version}.\n"
        ));
        return (out, 0);
    }
    out.push_str(&format!(
        "The layout was at apg {from}; this binary is apg {new_version}. Run the \
         **migration-agent** to work the tasks below, then re-run `apg scan`.\n\n\
         ## Migration: {from} → {new_version}\n"
    ));
    let count = selected.len();
    for entry in selected {
        out.push_str(&format!(
            "\n### v{}\n\n{}\n",
            entry.version_text, entry.migration
        ));
    }
    (out, count)
}

/// Writes the guide [`render_migration_guide`] describes into
/// `apg/migration-guide.md`, best-effort — an unwritable `apg/` warns rather
/// than failing the run (mirrors the upgrade-guide install). `old_version` is the
/// layout version captured **before** the version was advanced; `None` on a
/// fresh init. Idempotent: an unchanged body leaves the file alone. Returns the
/// number of `### Migration` sections sliced (0 when there is nothing to
/// migrate), which `apg upgrade` uses to decide whether to advise the
/// migration-agent.
fn write_migration_guide(apg_dir: &Path, old_version: Option<&str>) -> usize {
    let (body, sliced) =
        render_migration_guide_with_count(CHANGELOG, old_version, env!("CARGO_PKG_VERSION"));
    let path = apg_dir.join(MIGRATION_GUIDE);
    // The retry command matches the target's state: a fresh init created the
    // layout, an upgrade advanced one that already exists.
    let retry = if old_version.is_some() {
        "apg upgrade"
    } else {
        "apg init"
    };
    if let Err(e) = write_if_changed(&path, &body) {
        eprintln!(
            "warning: could not write {} ({e}); re-run `{retry}` once the location is writable",
            path.display()
        );
    }
    sliced
}

/// Writes a fresh `apg/config.json` carrying the binary-managed `version` — the
/// last mutation of a fresh `apg init`. Written through a temp file and a rename
/// so no intermediate version-less config is ever visible: a failure before
/// this write leaves no config at all, and a re-run resumes from the partial
/// layout.
fn write_fresh_config(apg_dir: &Path, version: &str) -> anyhow::Result<()> {
    let mut value = serde_json::Map::new();
    value.insert(
        version_gate::VERSION_FIELD.to_string(),
        serde_json::Value::String(version.to_string()),
    );
    let mut out = serde_json::to_string_pretty(&serde_json::Value::Object(value))?;
    out.push('\n');
    let path = apg_dir.join("config.json");
    let tmp = apg_dir.join("config.json.tmp");
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Refuses a target inside a linked worktree: the committed `apg/` layout, the
/// repo `.gitignore` and the layout version belong to the main checkout whose
/// tree every linked worktree shares, so the layout-advancing commands surface
/// (`apg init` / `apg upgrade`) are main-checkout operations. `command` names
/// the refused verb in the message. Git is discovered tolerantly FROM THE
/// TARGET DIR (not cwd): a target outside any git repository is the pre-git
/// bootstrap init must keep serving, so a discovery error proceeds.
fn refuse_linked_worktree(dir: &Path, command: &str) -> anyhow::Result<()> {
    if let Ok(repo) = git2::Repository::discover(dir) {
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
                .unwrap_or_else(|| dir.to_path_buf());
            anyhow::bail!(
                "refused: `{command}` is a main-checkout operation — the target {} is inside the linked worktree {} (main checkout: {}). Fix: run `{command}` from the main checkout {}.",
                dir.display(),
                worktree.display(),
                main_root.display(),
                main_root.display()
            );
        }
    }
    Ok(())
}

/// The repo-relative dirty paths of the checkout containing `dir` — tracked
/// changes plus untracked non-ignored content, exactly the probe
/// [`git::checkout_clean`] folds to a boolean — for the refusal message. Empty
/// when the checkout is clean or cannot be read.
fn dirty_checkout_paths(dir: &Path) -> Vec<String> {
    let Ok(repo) = git2::Repository::discover(dir) else {
        return Vec::new();
    };
    git::RepoStatusSource::untracked_only(&repo)
        .capture()
        .map(|collection| collection.entries.into_iter().map(|e| e.path).collect())
        .unwrap_or_default()
}

/// Registers (or refreshes) the built-in `main` row in the main checkout's
/// project registry (`<main>/apg/.trans/projects.db`). Git is discovered
/// tolerantly from `apg_dir`: outside a repository (the pre-git bootstrap) the
/// target itself is the main root and the row carries no branch. A re-run
/// refreshes the worktree and branch, clears the owner, and keeps the original
/// creation time — `main` stays one row however often it runs. A `main` row
/// this binary cannot decode (written by another binary version) is treated as
/// absent and a fresh row upserted, so the index is healed instead of aborting.
fn refresh_main_registry(dir: &Path, apg_dir: &Path) -> anyhow::Result<()> {
    let identity = git::repo_identity(apg_dir).ok();
    let main_root = identity
        .as_ref()
        .map(|id| id.main_root.clone())
        .unwrap_or_else(|| dir.to_path_buf());
    let branch = identity.and_then(|id| id.branch);
    let path = registry::registry_path(&main_root);
    let reg = registry::Registry::open(&path)
        .with_context(|| format!("opening the project registry at {}", path.display()))?;
    let mut entry = match reg.get_or_absent("main")? {
        Some(existing) => existing,
        None => registry::RegistryEntry::new("main", &main_root),
    };
    entry.worktree = main_root;
    entry.branch = branch;
    entry.owner = None;
    reg.put(&entry)?;
    Ok(())
}

/// Runs `bun install` in `opencode_dir` only when the installed
/// `@opencode/plugin` directory is absent, or its version is known and differs
/// from the pin this binary embeds (the same `OPENCODE_PACKAGE_JSON`
/// `merge_plugin_pin` merges). A present directory whose version is unknown — a
/// bare `node_modules` stub or an unreadable manifest — needs no network work:
/// an install whose tree already matches the pin skips the step, and an unknown
/// version cannot justify one.
fn ensure_plugin_installed(opencode_dir: &Path) {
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
            .current_dir(opencode_dir)
            .status();
        match status {
            Ok(s) if s.success() => {}
            _ => eprintln!(
                "warning: could not bun install in {}; run `bun install` there for the plugin import to resolve.",
                opencode_dir.display()
            ),
        }
    }
}

/// `apg init [dir]`: set up a **fresh** target's committed `apg/` layout
/// (config.json carrying the binary-managed layout `version` + `.trans/` + the
/// project-worktrees dir + the gitignored `.scratch/` research dir + the
/// changelog-sliced `migration-guide.md`), install the
/// opencode apg tool suite + the sixteen
/// distributed agents + the upgrade guide into `~/.config/opencode/`, scaffold the
/// repo `.gitignore` for the apg layout entries (`apg/.trans/`,
/// `apg/.worktrees/`, `apg/.scratch/`) and the `.gitattributes` merge-driver
/// binding for `apg/layers/**` (with the repo-local driver command), seed the
/// default `apg/types/` item-kind definitions, and warn
/// loudly about any project-local
/// `.opencode/` files that duplicate the installed suite (never deletes
/// anything).
/// Project-specific implementer/reviewer agents are installed into the
/// project `.opencode/` by the agent-builder, not by init; that template
/// delivers the coordinator-mediated writer/reviewer grant shape — writers
/// hold the read-only `apg_review` channel and return a claim, and the
/// coordinator performs the shallow claim-vs-change check and then actions the
/// item — so a scaffolded reviewer never inherits writer-action wording.
///
/// Init acts only on a fresh target: an existing `apg/config.json` (parseable or
/// not) is refused **before any write**, naming `apg upgrade` as the
/// layout-advancing command; an `apg/` directory without a config is a partial
/// layout it heals. On the fresh path the config — with its binary-managed
/// version — is the LAST mutation, written only after the built-in `main`
/// registry row and the suite install have landed, so a failed init leaves no
/// config and re-running it resumes. `apg scan` and `apg project start` refuse
/// a layout whose version is missing or does not share the binary's major.minor.
pub(crate) fn cmd_init(args: &[String]) -> anyhow::Result<()> {
    let dir = if args.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(&args[0])
    };
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());

    // `apg init` is a main-checkout operation: it scaffolds the committed
    // `apg/` layout and the repo `.gitignore`, which belong to the main
    // checkout whose tree every linked worktree shares.
    refuse_linked_worktree(&dir, "apg init")?;

    let apg_dir = dir.join(specs::LAYOUT);
    let cfg_path = apg_dir.join("config.json");
    // Fresh-only: an existing `apg/config.json` (parseable or not) means the
    // layout is already set up — the version-advancing act is `apg upgrade`.
    // Refuse before any write, so a config-bearing target is never reshaped.
    if cfg_path.exists() {
        anyhow::bail!(
            "refused: {} already exists — `apg init` only sets up a fresh target; the layout is already set up. Fix: run `apg upgrade` to advance it.",
            cfg_path.display()
        );
    }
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
    // The changelog-sliced migration guide (best-effort): the migration-agent
    // reads it from the repo's apg/ dir and works the tasks for the delta. A
    // fresh init records no prior version (the refusal above guarantees there is
    // no `apg/config.json`), so the guide says there is nothing to migrate. It
    // is written BEFORE the version write below, so a failed guide write leaves
    // no config and re-running `apg init` resumes.
    write_migration_guide(&apg_dir, None);

    // Register the built-in `main` row in the main checkout's project registry
    // (`<main>/apg/.trans/projects.db`) on every init.
    refresh_main_registry(&dir, &apg_dir)?;

    let opencode_dir = user_opencode_dir()?;
    let (suite_files, agents, pruned) = install_suite(&opencode_dir)?;

    // The binary-managed version field (R9) is the LAST mutation of the fresh
    // init: it names only a layout whose built-in `main` registry row and suite
    // install both landed. Written in one atomic replace, so a registry or
    // suite-install failure above leaves no `apg/config.json` at all and
    // re-running `apg init` resumes instead of refusing a half-versioned layout.
    write_fresh_config(&apg_dir, env!("CARGO_PKG_VERSION"))?;

    // Re-run `bun install` only when the installed plugin pin is absent or
    // differs from this binary's.
    ensure_plugin_installed(&opencode_dir);

    if suite_files == 0 && agents == 0 {
        println!(
            "Initialized apg/ (config.json v{} + .trans/ + .worktrees/ + .scratch/); {} suite files + {} agents already up to date in {}",
            env!("CARGO_PKG_VERSION"),
            SUITE_TOOLS.len() + SUITE_LIBS.len() + 1 + SUITE_PLUGIN_DIRS.len(),
            AGENTS.len(),
            opencode_dir.display()
        );
    } else {
        println!(
            "Initialized apg/ (config.json v{} + .trans/ + .worktrees/ + .scratch/) and installed/updated {} of {} suite files + {} of {} agents in {}",
            env!("CARGO_PKG_VERSION"),
            suite_files,
            SUITE_TOOLS.len() + SUITE_LIBS.len() + 1 + SUITE_PLUGIN_DIRS.len(),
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
    // Match the committed backlog mode: the mode-matched `apg/backlog/`
    // gitignore entry, the additive `durable` flag (no scan ignore pattern —
    // the tool-owned top-level `apg/` layout keeps item markdown out of the
    // graph), and the whole-directory tracking switch (staged, not committed —
    // the user commits after init).
    scaffold_backlog_layout(&dir)?;
    // The default item-kind definitions beside the backlog layout (`feature`/
    // `defect`/`chore` merge, `spike` does not), preserving any existing
    // definition byte-for-byte and left for the user's post-init commit like
    // the rest of init's scaffolding. Seeded here, never inside
    // `scaffold_backlog_layout`: `apg project start`'s self-heal calls that and
    // seeds no type definitions.
    backlog::types::seed_default_types(&dir)?;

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

/// The `apg upgrade` version decision over two parseable versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpgradeAction {
    /// The layout records an older version: heal it and write this binary's.
    Advance,
    /// The layout already records this binary's version: nothing to do.
    NoOp,
    /// The layout was written by a newer binary: refuse the downgrade.
    RefuseNewer,
}

/// Compares the layout's declared version with the running binary's: an older
/// layout advances, an equal one is a no-op, and a newer one is refused.
/// `None` when either version is not `X.Y[.Z]` (the caller refuses the layout).
fn upgrade_version_action(layout_version: &str, binary_version: &str) -> Option<UpgradeAction> {
    let layout = parse_semver(layout_version)?;
    let binary = parse_semver(binary_version)?;
    Some(match layout.cmp(&binary) {
        std::cmp::Ordering::Less => UpgradeAction::Advance,
        std::cmp::Ordering::Equal => UpgradeAction::NoOp,
        std::cmp::Ordering::Greater => UpgradeAction::RefuseNewer,
    })
}

/// The stable machine-readable follow-up advice a version crossing prints:
/// `advice: agent-builder` always (a crossing needs the agents regenerated),
/// plus `advice: migration-agent` only when at least one `### Migration`
/// section was sliced into `apg/migration-guide.md`. A same-version no-op
/// yields no advice.
fn upgrade_advice(crossed: bool, migration_sections: usize) -> Vec<&'static str> {
    if !crossed {
        return Vec::new();
    }
    let mut lines = vec!["advice: agent-builder"];
    if migration_sections > 0 {
        lines.push("advice: migration-agent");
    }
    lines
}

/// `apg upgrade [dir]`: advance an **existing** layout to this binary's version.
/// It reads the layout's binary-managed `version` from `apg/config.json` and
/// refuses a missing, unreadable, or version-less/malformed config (naming the
/// file); a same-version layout is a no-op (nothing is healed and no follow-up
/// is advised); a layout written by a newer binary is refused naming both
/// versions. An older layout is healed in order — the `### Migration` sections
/// sliced into `apg/migration-guide.md`, the opencode suite + distributed
/// agents re-installed write-if-changed, the `@opencode/plugin` pin merged and
/// `bun install` run only when the installed pin is absent or differs, the
/// backlog layout, `.gitignore`/`.gitattributes` bindings and the default
/// `apg/types/` definitions healed, and the
/// built-in `main` registry row refreshed — with the new `version` written
/// **last**, so a failed upgrade re-runs from the old version.
///
/// A dirty main checkout is refused before the first mutation (a same-version
/// no-op needs no clean tree), and after healing the binary stages the healed
/// layout and makes exactly **one** commit on the default branch itself (`the
/// binary's own act`, no agent git grant). A failed commit is surfaced naming
/// the healed-but-uncommitted state.
///
/// A successful version crossing prints stable machine-readable follow-up
/// advice on stdout beside the human-readable summary: `advice: agent-builder`
/// (a crossing always needs the agents regenerated) and `advice:
/// migration-agent` only when at least one `### Migration` section was sliced
/// into `apg/migration-guide.md` for the traversed range. The same-version
/// no-op returns before healing and prints no advice; nothing is dispatched —
/// the navigator reads the advice and dispatches the named agents.
pub(crate) fn cmd_upgrade(args: &[String]) -> anyhow::Result<()> {
    let dir = if args.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(&args[0])
    };
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());

    // `apg upgrade` is a main-checkout operation, like `apg init`: the layout
    // it advances is the main checkout's committed `apg/` tree.
    refuse_linked_worktree(&dir, "apg upgrade")?;

    let apg_dir = dir.join(specs::LAYOUT);
    let cfg_path = apg_dir.join("config.json");
    let text = std::fs::read_to_string(&cfg_path).map_err(|e| {
        anyhow::anyhow!(
            "refused: cannot read {} ({e}) — `apg upgrade` advances an existing layout; there is nothing to advance. Fix: run `apg init` to create a fresh apg/ layout.",
            cfg_path.display()
        )
    })?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        anyhow::anyhow!(
            "refused: {} is not valid JSON ({e}) — `apg upgrade` needs the layout's binary-managed `version` field to know which version to advance from.",
            cfg_path.display()
        )
    })?;
    let layout_version = value
        .get(version_gate::VERSION_FIELD)
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "refused: {} declares no layout version — its binary-managed `version` field is missing, so `apg upgrade` cannot tell which version to advance from. Fix: restore the field (or remove {} and run `apg init` for a fresh layout).",
                cfg_path.display(),
                cfg_path.display()
            )
        })?
        .to_string();
    let binary_version = env!("CARGO_PKG_VERSION");
    let action = upgrade_version_action(&layout_version, binary_version).ok_or_else(|| {
        anyhow::anyhow!(
            "refused: {} declares layout version `{layout_version}`, which is not a valid version — `apg upgrade` cannot tell which version to advance from. Fix: correct the `version` field (or remove {} and run `apg init` for a fresh layout).",
            cfg_path.display(),
            cfg_path.display()
        )
    })?;
    match action {
        UpgradeAction::NoOp => {
            println!("apg/ is already at v{binary_version} — nothing to upgrade.");
            return Ok(());
        }
        UpgradeAction::RefuseNewer => anyhow::bail!(
            "refused: {} declares layout version {layout_version}, but this apg is {binary_version} — the layout was written by a NEWER apg and `apg upgrade` never downgrades it. Fix: upgrade apg to a version matching or exceeding {layout_version}, then re-run `apg upgrade`.",
            cfg_path.display()
        ),
        UpgradeAction::Advance => {}
    }

    // Dirty-main guard: an advance heals and then commits the main checkout's
    // layout, so it must start from a clean tree — a dirty target would fold
    // the user's uncommitted work into the binary's commit. Checked after the
    // version-action decision (a same-version no-op needs no clean tree) and
    // before the first heal mutation, so a refusal writes nothing.
    if !git::checkout_clean(&dir) {
        let dirty = dirty_checkout_paths(&dir);
        let list = if dirty.is_empty() {
            "the checkout could not be read".to_string()
        } else {
            dirty.join(", ")
        };
        anyhow::bail!(
            "refused: the main checkout at {} is dirty — `apg upgrade` heals and commits the layout on the default branch, so it must start from a clean tree. Dirty paths: {list}. Fix: commit or stash the changes (`git status`), then re-run `apg upgrade`.",
            dir.display()
        );
    }

    // Heal in order, version last. The migration guide is written from the OLD
    // version before it is advanced (best-effort, like init); the number of
    // `### Migration` sections it sliced decides whether the migration-agent
    // advice line is emitted below.
    let migration_sections = write_migration_guide(&apg_dir, Some(&layout_version));
    let opencode_dir = user_opencode_dir()?;
    let (suite_files, agents, pruned) = install_suite(&opencode_dir)?;
    ensure_plugin_installed(&opencode_dir);
    scaffold_gitignore(&dir)?;
    scaffold_merge_driver(&dir)?;
    scaffold_backlog_layout(&dir)?;
    // Seed the default item-kind definitions into the same healed layout,
    // preserving any existing definition byte-for-byte. Seeded here, never
    // inside `scaffold_backlog_layout`, so `apg project start`'s self-heal
    // seeds no type definitions.
    backlog::types::seed_default_types(&dir)?;
    refresh_main_registry(&dir, &apg_dir)?;
    // The binary-managed version is the LAST mutation: it names only a layout
    // whose migration guide, suite install, scaffolds, registry row, and plugin
    // install have all landed, so a failed upgrade re-runs from the old version.
    version_gate::ensure_config_version(&apg_dir, binary_version)?;

    // The binary's own one-commit landing of the healed layout: stage the
    // config (version), the migration guide, the `.gitignore`/
    // `.gitattributes` bindings, and the seeded type definitions; the
    // backlog-tracking switch is already staged by `scaffold_backlog_layout`,
    // so the one commit carries it too. Committed
    // on the main checkout's HEAD (the default branch — `apg upgrade` refuses a
    // linked worktree). A commit failure is surfaced: the layout is healed but
    // uncommitted.
    let mut healed: Vec<PathBuf> = vec![
        apg_dir.join("config.json"),
        apg_dir.join(MIGRATION_GUIDE),
        dir.join(".gitignore"),
        dir.join(".gitattributes"),
    ];
    // The seeded default definitions join the one healed commit. The seeder
    // returns no path list, so the four stems are named here beside
    // `type_dir`; a preserved existing definition stages unchanged.
    let types_dir = backlog::types::type_dir(&dir);
    for stem in ["feature", "defect", "chore", "spike"] {
        healed.push(types_dir.join(format!("{stem}.md")));
    }
    let writes: Vec<&Path> = healed.iter().map(PathBuf::as_path).collect();
    let msg = format!("apg upgrade: advance the layout to v{binary_version}");
    git::commit_files(&dir, &writes, &[], &msg).with_context(|| {
        format!(
            "the layout at {} was healed to v{binary_version} but could not be committed — commit the healed layout manually (`git add -A && git commit`) or reset it and re-run `apg upgrade`.",
            dir.display()
        )
    })?;

    println!(
        "Upgraded apg/ from v{layout_version} to v{binary_version} and healed the layout (migration guide, suite + agents, backlog, gitignore/gitattributes, registry)."
    );
    if suite_files > 0 || agents > 0 {
        println!(
            "installed/updated {suite_files} of {} suite files + {agents} of {} agents in {}",
            SUITE_TOOLS.len() + SUITE_LIBS.len() + 1 + SUITE_PLUGIN_DIRS.len(),
            AGENTS.len(),
            opencode_dir.display()
        );
    }
    if pruned > 0 {
        println!(
            "pruned {pruned} stale apg suite file(s) from {} (removed from the suite in a newer release)",
            opencode_dir.display()
        );
    }
    // Stable machine-readable follow-up advice: every version crossing needs
    // agent-builder; the migration-agent only when the range carried migration
    // work. Nothing is dispatched — the navigator acts on these lines.
    for line in upgrade_advice(true, migration_sections) {
        println!("{line}");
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

/// Heals the backlog queue layout to the repository's committed mode
/// (`apg/config.json`'s `durable` flag; absent = local). It is the backlog
/// sibling of [`scaffold_gitignore`]/[`scaffold_merge_driver`], called by
/// `apg init` (and `apg project start`'s self-heal, which commits the result):
///
/// - **config**: makes the additive `durable` flag explicit (writing `false`
///   when absent) and touches nothing else — it adds no scan-exclusion rule;
///   the tool-owned top-level `apg/` layout already keeps item markdown out of
///   the graph in either mode.
/// - **gitignore**: local mode keeps the whole-directory `apg/backlog/` entry
///   (added if missing); durable mode removes it (only our line, other lines
///   untouched; idempotent both ways).
/// - **tracking**: inside a git repository it switches **every** item in one
///   step — durable stages the whole `apg/backlog/` directory, local drops
///   every tracked `apg/backlog/` path from the index (files left on disk) —
///   so no item is left half-tracked. A local switch reports each archive path
///   (`apg/backlog/archive/**`) it leaves untracked on disk, once. Outside a
///   repository (the pre-git init bootstrap) the config/gitignore halves still
///   apply and this is skipped.
///
/// It never commits: `apg init` leaves the staged change for the user's own
/// commit, and `apg project start` commits the healed layout itself. Returns
/// whether anything (config, `.gitignore`, or the tracked set) changed.
pub fn scaffold_backlog_layout(dir: &Path) -> anyhow::Result<bool> {
    let apg_dir = dir.join(specs::LAYOUT);

    // Config: read the committed mode first (absent = local), then make the
    // mode explicit — additive, every other field preserved. It adds no
    // scan-exclusion entry: the tool-owned top-level `apg/` layout already
    // keeps item markdown out of the graph. Mirrors
    // `version_gate::ensure_config_version`'s read-modify-write.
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
            let mut stranded_archive: Vec<String> = Vec::new();
            if durable {
                if backlog_abs.is_dir() {
                    index.add_all([rel.as_str()], git2::IndexAddOption::FORCE, None)?;
                }
            } else {
                index.remove_all([rel.as_str()], None)?;
                let archive_prefix = format!("{prefix}archive/");
                stranded_archive = before
                    .iter()
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .filter(|p| p.starts_with(&archive_prefix) && base.join(p).is_file())
                    .collect();
                stranded_archive.sort();
                stranded_archive.dedup();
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
            for path in &stranded_archive {
                eprintln!(
                    "warning: local backlog mode leaves archive path {path} untracked on disk (dropped from the index; the file is kept)"
                );
            }
        }
    }

    Ok(config_changed || ignore_changed || tracked_changed)
}

#[cfg(test)]
mod tests;
