# apg

**Program graph scanner + LadybugDB query CLI for opencode.**

`apg` parses a codebase (Go, Java, C++, Rust, TypeScript, C#, Python, COBOL, T-SQL, PowerShell, Terraform, Bicep), builds
a program graph of its types, functions, and call/use relationships, and
stores it in a LadybugDB graph database that you can query with Cypher from
inside opencode. The bundled structural scanner also graphs the tracked
text/config/packaging files the code frontends don't claim — Markdown, shell,
YAML, JSON, TOML, XML (including MSBuild `.csproj`/`.vbproj`/`.vcxproj`/
`.sqlproj`/`.props`/`.targets` and `.config`/`.resx`), `.sln` solutions,
Dockerfile, Makefile, INI, and residual files.

```
Scanner (per language / structural) → Rust ingestor → apg/.trans/db.lbug
```

## Features

- **Per-language scanner frontends** installed separately via brew — install
  only the languages you scan (Go, Java, C++, Rust, TypeScript, C#, Python,
  COBOL, T-SQL, PowerShell, Terraform, Bicep; the C# frontend is project-aware
  and Razor-compiling, claiming `.cs`/`.csx`/`.cshtml`/`.razor`; the T-SQL
  frontend claims `.sql` in any letter case and reads `.sqlproj` membership
  statically; the PowerShell frontend claims `.ps1`/`.psm1`/`.psd1` in any
  letter case; the Terraform frontend claims `.tf`/`.tfvars`/`.tf.json`/
  `.tfvars.json`/`.tofu`/`.tofu.json`/`.tftest.hcl`/`.tofutest.hcl`/
  `.terraform.lock.hcl` in any letter case; the Bicep frontend claims
  `.bicep`/`.bicepparam` in any letter case),
  plus a **bundled structural scanner** in the base package that graphs the
  tracked text/config/packaging files the code frontends don't claim (Markdown,
  shell, YAML, JSON, TOML, XML — MSBuild `.csproj`/`.vbproj`/`.vcxproj`/
  `.sqlproj`/`.props`/`.targets` and `.config`/`.resx` included — `.sln`,
  Dockerfile, Makefile, INI, and residual files),
  and a **bundled agent frontend** that graphs `.opencode/agents/*.md`
  definitions as `Agent` nodes.
- **Exact edges for Go, Java, Rust, TypeScript, and C#** — call resolution uses
  the compiler's type checker (go/types, javac, rust-analyzer, the official
  TypeScript compiler, or Roslyn); C++ is heuristic (tree-sitter), and
  unresolvable refs become
  `UnresolvedTarget` nodes rather than guessed FQNs.
- **Multi-language codebases in one graph** — every installed scanner declares
  its claim through `--list-globs` (`language`, `globs`, `residual`, `triggers`,
  `version`, `direct-child`) and the core keeps no per-language taxonomy: a scan
  targets a stream when its file map differs from its stored record, a trigger
  path changed, or its `apg_version`/`scanner_version`/`config_digest` differs
  (or it has no record), runs only the target streams' scanners, and writes each
  clean stream's record and fact set through to the shared fact store in one
  transaction; every skipped stream's stored facts are used as-is. The assembled
  graph merges every stream into a single `apg/.trans/db.lbug` (a Go backend + TS
  frontend repo is one database, not two).
- **Everything is included** — tests, generated, and vendored code are scanned;
  filter by `code_type` (`src`, `test`, `generated`, `external`, and the
  structural `config`/`docs`) in queries.
- **`apg init`** (a fresh target only) and **`apg upgrade`** (an existing
  layout) install an opencode tool suite (find symbols, list methods, trace
  callers/callees, map diff hunks, …), so you can query the graph from chat
  without writing Cypher.
- **`apg query`** is self-contained — it uses the `lbug` crate directly, no
  separate LadybugDB shell needed.
- **Brew-installable** via the tap `antz29/apg`, plus a `curl | sh` installer
  for Linux (prebuilt x86_64 + aarch64 tarballs on each release).

## Requirements

- macOS (brew) or Linux (curl installer)
- [Homebrew](https://brew.sh/) (for the brew install)
- [opencode](https://opencode.ai) **2.x** (for the chat plugin — the plugin depends on `@opencode/plugin`)

The `scanner` formula builds the `apg` binary and ships the bundled
**structural scanner** (`structfrontend`) and the bundled **agent-definition
frontend** (`agentfrontend`); the per-language frontends are separate formulae
(`apg-go`, `apg-java`, `apg-cpp`, `apg-rust`, `apg-ts`, `apg-csharp`,
`apg-py`, `apg-cobol`, `apg-sql`, `apg-ps`, `apg-terraform`, `apg-bicep`). Install the base plus the frontends for the
languages you scan. Prebuilt bottles (macOS
arm64) are
published to each GitHub release by CI; if no bottle matches your system,
Homebrew falls back to building from source. The Go, Java, TypeScript and Rust
frontends carry a **scan-time** dependency — the tool must be on your `PATH` when you run
`apg scan`, because the frontend shells out to it: Go projects need `go`; Java
projects need `java` (JDK 21+, see [below](#java-projects)); TypeScript
projects need `node`; and Rust projects need `cargo` **and** `rustc`. Rust
projects also need a valid Cargo manifest (unlike C++, which tolerates bare
directories), and the `apg-rust` formula builds the frontend with the pinned
stable toolchain (see [Building from source](#building-from-source)). A
TypeScript repo's `node_modules` is always skipped, and workspace-package
imports resolve even before `npm install`.

The remaining frontends need no runtime at scan time: the C++ frontend is a
native tree-sitter binary, the C# frontend (`apg-csharp`) is a self-contained
single-file publish (its .NET SDK is build-time only) that never runs MSBuild,
`dotnet` or NuGet — it reads restored references offline, in order
`obj/project.assets.json`, then `HintPath` / the solution `packages/` folder,
then the NuGet global packages folder, and framework packs from the dotnet
root with its embedded net9 reference assemblies as fallback; a reference not
restored locally becomes an unresolved target named as written in source, with
category `unknown`. Two variables override the framework roots:
`APG_CSHARP_DOTNET_ROOT` (the dotnet root for framework packs) and
`APG_CSHARP_REFASM_ROOT` (the .NET Framework Reference Assemblies root). Set
non-empty, the variable replaces only that root lookup — no fallback to
`DOTNET_ROOT`, `~/.dotnet`, the platform dotnet dirs or the Reference
Assemblies dirs — while the later fallbacks remain: a .NET Framework version
missing under the named root falls back to the
`microsoft.netframework.referenceassemblies` package in the NuGet global
packages folder, then the embedded net9 reference assemblies, and a named
dotnet root lacking a matching `Microsoft.NETCore.App` pack falls back to the
embedded set; unset or empty keeps the default lookup. The Python
(`apg-py`) frontend resolves from filesystem markers and never shells out, and
the COBOL frontend (`apg-cobol`) is a self-contained binary that never shells
out, the T-SQL frontend (`apg-sql`) is a self-contained single-file publish
(its .NET SDK is build-time only) that never runs MSBuild, `dotnet`, a database
or the network, and the PowerShell frontend (`apg-ps`) is a self-contained
binary, its parser statically linked, that never shells out. The
bundled structural scanner and agent-definition frontend are likewise
self-contained and never shell out — they need nothing on `PATH`. On Linux the
base `apg` binary links OpenSSL dynamically, so `libssl.so.3` must be present
(the installer warns if it is missing — see
[below](#install-linux-curl--sh)).

### Frontend dependency contract

Per frontend: what it needs **at build time**, what it needs **on `PATH` at
scan time**, and the **pinned engine** whose version sets the language-version
ceiling.

| Frontend | Build-time deps | Scan-time deps | Engine pin (ceiling) |
|---|---|---|---|
| Go (`apg-go`) | Go ≥ 1.25 + network (`golang.org/x/tools v0.48.0`); build toolchain pinned exact `1.27.1` on the release Linux CI path (`GOTOOLCHAIN` + `actions/setup-go`) and floored by `src/golib/go.mod`'s `toolchain go1.27.1` on the bottle/ambient path (formula `depends_on "go"` is unversioned) | `go` on `PATH` (`go list` / `go/packages`) | `golang.org/x/tools v0.48.0` jointly with the compiling toolchain's `go/types` (ceiling = the installed Go toolchain) |
| Java (`apg-java`) | JDK ≥ 21 (`javac --release 21`) | `java` (JDK ≥ 21), spawned `java -Xmx5g -cp <dir> CallGraphBuilder` | the runtime JDK's `javac` via `ToolProvider` (ceiling = the installed JDK ≥ 21) |
| C++ (`apg-cpp`) | `gcc` (`-std=c11`) + `g++` (`-std=c++17`); vendored tree-sitter | none (native) | vendored tree-sitter language ABI v15 + vendored tree-sitter-cpp grammar content |
| Rust (`apg-rust`) | stable Rust + network (git-pinned rust-analyzer crates) | `cargo` + `rustc` | rust-analyzer tag `2026-08-17` (0.0.348) |
| TypeScript (`apg-ts`) | `node` + `npm ci` | `node` on `PATH`, spawned `node <dir>/scanner.mjs` | `typescript 5.9.3` |
| C# (`apg-csharp`) | .NET SDK (`net9.0`) + NuGet | none (self-contained single-file; reads restored references offline — `obj/project.assets.json`, then `HintPath` / the solution `packages/` folder, then the NuGet global packages folder; framework packs from the dotnet root, else the embedded net9 reference assemblies; `APG_CSHARP_DOTNET_ROOT` / `APG_CSHARP_REFASM_ROOT`, when non-empty, replace only the dotnet / Reference Assemblies root lookup (no `DOTNET_ROOT`, `~/.dotnet`, platform dotnet dirs or Reference Assemblies dirs) — a .NET Framework version missing there still falls back to the NuGet `microsoft.netframework.referenceassemblies` package, then the embedded net9 assemblies, and a missing `Microsoft.NETCore.App` pack to the embedded set; a reference not restored locally becomes an unresolved target named as written, category `unknown`) | Roslyn `Microsoft.CodeAnalysis.CSharp 4.12.0` + Razor `6.0.36` (`Microsoft.AspNetCore.Mvc.Razor.Extensions`, `Microsoft.AspNetCore.Razor.Language`, `Microsoft.CodeAnalysis.Razor`); ceiling = Razor 6.0 (MVC5 `.cshtml` views compile under the ASP.NET Core MVC configuration) |
| Python (`apg-py`) | stable Rust + network (git-pinned Ruff/ty crates) | none (filesystem markers, never shells out) | Ruff/ty tag `0.16.6` (`salsa 0.27`) |
| COBOL (`apg-cobol`) | stable Rust `1.100.0` + crates.io (`serde`, `serde_json`) | none (self-contained binary, never shells out) | no engine pin (hand-written parser); ceiling = the dialect table: `cobol85` (default), `cobol2002`, `cobol2014`, `ibm` (`cobol2023` is refused) |
| T-SQL (`apg-sql`) | .NET SDK (`net9.0`) + NuGet | none (self-contained single-file ReadyToRun publish; reads `.sqlproj` files statically, never runs MSBuild, `dotnet` or a database) | `Microsoft.SqlServer.TransactSql.ScriptDom 180.140.0` (`TSql170Parser`); ceiling = the SQL Server 2025 / Azure SQL T-SQL grammar |
| PowerShell (`apg-ps`) | stable Rust `1.100.0` + crates.io + a C compiler (compiles the tree-sitter runtime and the woodruffw-trough grammar's generated C sources) | none (self-contained binary, parser statically linked, never shells out, no network) | `woodruffw-trough-tree-sitter-powershell =0.1.6` on the `tree-sitter =0.26.13` runtime, parser ABI 15; ceiling = the grammar's PowerShell 7.5 syntax, workflow and DSC configuration syntax included |
| Terraform (`apg-terraform`) | stable Rust `1.100.0` + crates.io (`hcl-edit =0.10.0`, `serde`, `serde_json`); no C compiler | none (self-contained binary, never shells out, no network) | `hcl-edit =0.10.0`; ceiling = its HCL native syntax, with JSON read via the HCL JSON mapping and each `${…}` string parsed by hcl-edit's template parser |
| Bicep (`apg-bicep`) | stable Rust `1.100.0` + crates.io (`serde`, `serde_json`); no C compiler | none (self-contained binary, never shells out, no .NET runtime, no network) | no engine pin (hand-written parser); ceiling = the construct set its parser implements (the Bicep declarations plus `.bicepparam` `using`, `using none`, `extends` and param assignment) |
| Structural (`structfrontend`, in base `scanner`) | stable Rust + crates.io | none (self-contained binary, never shells out) | `serde` / `serde_json` / `unicode-normalization` 0.1 (no language-version ceiling) |
| Agent definitions (`agentfrontend`) | stable Rust + crates.io | none (self-contained binary reading `.opencode/agents/`, never shells out) | `serde` / `serde_json` 1 (no language-version ceiling) |
| opencode chat plugin (`apg init` / `apg upgrade`) | `bun install` (`@opencode/plugin`) | opencode 2.x (tool plugins into `~/.config/opencode/plugins/`) | `@opencode/plugin` (opencode 2.x plugin API) |

## Install (Homebrew)

```sh
brew tap antz29/apg https://github.com/antz29/apg.git
brew install antz29/apg/scanner \
             antz29/apg/apg-go \
             antz29/apg/apg-java \
             antz29/apg/apg-cpp \
             antz29/apg/apg-rust \
             antz29/apg/apg-ts \
             antz29/apg/apg-csharp \
             antz29/apg/apg-py \
             antz29/apg/apg-cobol \
             antz29/apg/apg-sql \
             antz29/apg/apg-ps \
             antz29/apg/apg-terraform \
             antz29/apg/apg-bicep
```

Install only the frontends you need:

```sh
brew install antz29/apg/scanner antz29/apg/apg-go   # Go only
```

Verify:

```sh
apg --version   # apg 0.39.x
apg --help
```

The stable install tracks the current `0.39.x` release tag. If you want the
latest unreleased code instead, pass `--HEAD`:

```sh
brew install antz29/apg/scanner --HEAD
```

## Install (Linux, `curl | sh`)

On Linux (x86_64 or aarch64), install the core `apg` scanner system-wide (requires root):

```sh
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sudo sh -s --
```

Or install to `~/.local` without root:

```sh
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sh -s -- --user
```

Like the Homebrew setup, language frontends can be installed individually to keep installations lightweight:

```sh
# Install specific frontends only (e.g. Go and Rust):
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sh -s -- --user go rust

# Or use the --frontends flag:
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sh -s -- --user --frontends go,ts

# Install everything (scanner + all frontends):
curl -fsSL https://raw.githubusercontent.com/antz29/apg/main/install.sh | sh -s -- --user all
```

The installer verifies sha256 checksums for each component against `sha256sums.txt`.

Options:
- `--version 0.39.x`: pin a specific release tag
- `--user`: install under `~/.local` (no root required)
- `--prefix DIR`: choose a custom install location (default `/usr/local`)
- `--frontends L,L...`: comma-separated list of frontends to install (`go`, `rust`, `cpp`, `csharp`, `java`, `ts`, `py`, `cobol`, `sql`, `ps`, `terraform`, `bicep`)
- `--all`: install scanner and all frontends
- `--force`: overwrite existing files without prompting
- `--uninstall [component...]`: remove specific components or the entire install

The binary links OpenSSL dynamically, so `libssl.so.3` must be present (it is on Ubuntu 22.04+/Debian 12+/Fedora 36+; the installer warns if it is missing). Java scan projects still need `java` (JDK 21+) on your PATH at scan time. TypeScript scan projects need `node` on your PATH.

Verify:

```sh
apg --version   # apg 0.39.x
apg --help
```

## Quick start

In your project directory:

```sh
apg init    # creates apg/ (committed config + gitignored .trans/), installs the opencode apg tool suite + sixteen agents
apg scan    # scans the project, writes apg/.trans/db.lbug
apg query "MATCH (m:Module) RETURN m.fqn LIMIT 10"
```

### 1. `apg init [dir]` / `apg upgrade [dir]`

On a fresh target, `apg init`:

- creates `apg/` with a default `config.json` (a binary-managed `version`
  field) and the gitignored `apg/.trans/`,
  `apg/.worktrees/` and `apg/.scratch/`, and scaffolds the repo `.gitignore`
  for all three (`apg/.trans/`, `apg/.worktrees/`, `apg/.scratch/`; added if
  missing, other lines untouched),
- installs the **apg tool suite** into `~/.config/opencode/plugins/` (query tools +
  `apg_scan` + the spec/plan/review suite, shared plumbing in
  `~/.config/opencode/lib/`) and installs `~/.config/opencode/package.json`
  naming the `@opencode/plugin` dependency — an existing manifest is merged to
  this binary's embedded plugin version (other entries preserved) — and re-runs
  `bun install` when the installed plugin version differs,
- installs the **sixteen distributed agents** into `~/.config/opencode/agents/` —
  the `codebase-navigator` plus fifteen, each with a one-line purpose:
  - `codebase-navigator` — navigates the graph and dispatches the other agents.
  - `requirements-writer` — authors the requirements tier (stakeholders, users, requirements, constraints) as durable nodes.
  - `domain-writer` — authors the domain tier (groups, actors, entities, values, services, constraints) as durable nodes.
  - `solution-writer` — authors the solution tier (systems, containers, components, people, roles) and its `implemented-by` claims as durable nodes.
  - `constraints-writer` — authors the global constraints tier when the branch delta touches `apg/layers/global/**`.
  - `requirements-reviewer` — reviews the requirements tier via Feedback; never authors it.
  - `domain-reviewer` — reviews the domain tier via Feedback; never authors it.
  - `solution-reviewer` — reviews the solution tier via Feedback; never authors it.
  - `constraints-reviewer` — reviews the global constraints tier via Feedback; never authors it.
  - `plan-writer` — turns a spec into a phased plan with tasks and planned nodes.
  - `plan-review` — reviews the plan and each phase's work via Feedback.
  - `implementation-phase-reviewer` — reviews a phase's code against plan and spec.
  - `agent-builder` — scaffolds a repo's implementer/reviewer agents.
  - `migration-agent` — rewrites `apg/layers/**` for a migration (its only write surface), validates with `apg_spec_lint` and a green `apg_scan`, then commits the reconciled change as one commit on the checkout it worked with its granted `git add *` and `git commit *` shell commands, leaving no uncommitted diff.
  - `researcher` — investigates one research question read-only and returns a markdown result in `apg/.scratch/`.
  - `conflict-resolver` — resolves a git merge conflict in the durable spec node files under `apg/layers/**`, structurally merging base/ours/theirs into one canonical node file, then validating, staging the resolved file and continuing the rebase/merge non-interactively.

`apg init` is **fresh-only**: it acts only when the target has no
`apg/config.json`. An existing config — parseable or not — is refused before any
write, naming `apg upgrade`; an `apg/` directory without a config is a partial
layout it heals.

`apg upgrade [dir]` is the **version-advancing** counterpart, run from the main
checkout after installing a newer `apg`: it advances an existing layout by
slicing the applicable `### Migration` sections from `CHANGELOG.md` into
`apg/migration-guide.md`, re-installing the tool suite and agents
(write-if-changed), merging the `@opencode/plugin` pin (`bun install` only when
the installed pin differs), healing the backlog layout and
`.gitignore`/`.gitattributes` bindings, and refreshing the built-in `main`
registry row — with the new `version` written last — then makes exactly one
commit on the default branch itself. It refuses a missing, malformed or
version-less config (naming the file), a layout written by a newer binary
(naming both versions), a dirty main checkout and a linked worktree; a
same-version layout is a no-op. A version crossing prints stable follow-up
advice — `advice: agent-builder` always, plus `advice: migration-agent` when a
`### Migration` section was sliced — and dispatches nothing.

`apg init` and `apg upgrade` are **main-checkout operations**: run them from the
repo's main checkout, never inside a project worktree (`apg/.worktrees/<name>`)
— they refuse there and name the main checkout.

The suite installs with `apg init` and is kept in sync by `apg upgrade` (files
are re-written only when their contents change), so running `apg upgrade` after
installing a newer `apg` updates the tools and agents where required; a second
`apg init` on a config-bearing target errors naming `apg upgrade`.

Installing to `~/.config/opencode/` makes the tools and agents available to every
project's opencode session (not just this one). Project-specific implementer and
reviewer agents are installed into the project's `.opencode/agents/` by the
`agent-builder` agent, never by init. If the project's `.opencode/` holds files
that duplicate the installed suite, `apg init` prints a loud warning listing
them — it never deletes anything. The `agent-builder` may also generate an
optional per-repo `release-agent` — a hidden subagent the `codebase-navigator`
dispatches only after explicit user consent, and the only agent granted
push/tag (as `ask`). The plugin and agents are auto-discovered by opencode, and
opencode 2.x hot-reloads its config and agent definitions — no restart is
needed after `apg init`, `apg upgrade`, or `agent-builder` regeneration. The
post-release follow-up is: install the release, run `apg upgrade` on the main
checkout, then dispatch `agent-builder` (plus `migration-agent` when `apg
upgrade` advises it) so the repo's own agents are regenerated. A restart is
still needed when `~/.config/opencode` is a symlink (which may defeat the file
watcher), and after changing environment variables, service settings, or the
opencode binary itself; an `apg init` or `apg upgrade` that changed the
`@opencode/plugin` pin (and ran `bun install`) may also need a restart until
that is verified.

The suite targets opencode **2.x** and installs at the opencode 2.x global
config root `~/.config/opencode/`; `apg init` and `apg upgrade` neither read nor
write the V1 user-level root. Each apg release line supports exactly one opencode major:
**apg 0.21.x** pairs with opencode **v1** only, and **apg 0.22.x and later** pairs with
opencode **v2** only — the `~/.config/opencode/` layout and the
`@opencode/plugin` dependency belong to the opencode-v2 line (0.22.x and later).

### 2. `apg scan [dir] [options]`

Runs the pipeline for the project in `dir` (default: current directory). There
is no runtime source filter. The scan is **claim-driven and write-through**:
each installed scanner declares its claim through `--list-globs` — its
`language` id, `globs`, `residual` flag, `triggers`, `version` and
`direct-child` flag — and the core keeps no per-language taxonomy. A duplicate
language id refuses the scan naming the clashing scanners; an overlapping
explicit claim is reported as a visible conflict line, never a silent double
claim. After the filtered current-tree snapshot (the built-in prunes and the
config `ignore` list applied before any claim glob matches) and the
code > agent > explicit structural > residual ownership resolution, a stream is
a scan target when its file map differs from its stored record, a `triggers`
path changed, or its `apg_version`, `scanner_version` or `config_digest` (the
digest of that stream's own `frontends.<id>` options, never the global `ignore`
list) differs — or it has no record. Only the target streams' scanners run; each
clean stream's record (`apg_version`, `scanner_version`, `git_sha`,
`config_digest`, `scanned_at`, file map, trigger map, identity base) and its
standard fact set are written through to the shared fact store
(`<git-common-dir>/apg/facts.db`) in one transaction, replacing that stream
wholesale and leaving every other stream untouched. A stream whose scanner
fails (non-zero exit or an unparseable line) writes nothing: it keeps its last
successful record and facts, is reported as a stale language
(a `[scan] WARNING: language <id> is stale — …` line), and fails the scan with a
non-zero exit — the next scan retries it because its stored record still
diverges. Ingest reassembles the full graph from every stored stream's fact set
(with a `lang_switch` per stream) plus the authored `apg/layers/**` node files,
then performs one full bulk load, so a skipped stream's nodes and edges survive
from the store. The spawned frontends' graphs merge into one
`apg/.trans/db.lbug` (a Go backend + TS frontend repo is one database, not two).
A scan includes the bundled structural streams when `structfrontend` is
installed, and every `.opencode/agents/` definition when `agentfrontend` is
installed — the definitions landing as `Agent` nodes. Each frontend self-walks
the base tree and claims the files its declared globs match; PowerShell claims
`.ps1`/`.psm1`/`.psd1`, Terraform claims
`.tf`/`.tfvars`/`.tf.json`/`.tfvars.json`/`.tofu`/`.tofu.json`/`.tftest.hcl`/
`.tofutest.hcl`/`.terraform.lock.hcl` and Bicep claims `.bicep`/`.bicepparam`,
all in any letter case.

The only exclusions are the built-in prunes — `.gitignore`, `.git`, `target`,
`node_modules`, `.worktrees` and the top-level `apg/` — plus the `ignore` list in
`apg/config.json`. There is no `--language`, `--exclude-path`, `--module` or
positional blacklist; to exclude paths, list them in `ignore` (see
[Configuration](#configuration)).

```
apg scan
apg scan /path/to/project                 # scan a project other than the cwd
apg scan --no-progress                    # silence the live progress stream
apg scan --force                          # true rebuild: discard db.lbug, bypass the unchanged-tree fast path and store reuse, re-run every present stream's frontend (sources and apg/layers untouched)
apg scan --durable                        # durable read-side barrier before the scan's database work
```

The **unchanged-tree fast path** skips every frontend and rebuilds nothing: when
the pre-scan `db.lbug`'s recorded content identity matches the tree exactly and
no stream in play targets on a diverging stored record, the scan reuses
`db.lbug` and returns. `--force` is a true rebuild: it discards `db.lbug` (with
its `wal`/`shm` sidecars) before scanning and marks every stream in play
targeted, bypassing both the unchanged-tree fast path and store reuse, so the
present streams' frontends re-run rather than assembling from recorded facts;
the shared fact store is never removed (its per-stream records and facts are
replaced as each target scanner succeeds), and `apg/layers/**` and the scanned
sources are left untouched.

`--durable` (boolean, default false; `--durable=false` opts out) is a durable
read-side barrier: it waits behind every earlier pending write's durable step
before the scan's database work and performs no write step of its own (a first
scan with no `db.lbug` sends no barrier request).

`apg scan` takes no frontend-specific option flag. A scanner's options are its
`frontends.<id>` object in `apg/config.json` (see
[Configuration](#configuration)); the core passes that object's canonical JSON
text to the child process in the `APG_CONFIG` environment variable (`{}` when
absent) and names no frontend property itself. The scanner-side contract is
[SCANNER.md](SCANNER.md).

While it runs, `apg scan` streams live progress on **stderr** (never into
`apg-frontend.log`): a `Scan running...` start line, one kind symbol per node as
it enters the graph — 🌍 Language, 📦 Module, 📄 File, 🧱 Struct, ⚙️ Function —
and a closing summary line carrying that legend inline with a per-kind count and
one count per scanned language:

```
🌍 Language: 2, 📦 Module: 12, 📄 File: 341, 🧱 Struct: 88, ⚙️ Function: 1204 | go: 1540, ts: 107
```

Progress is on by default when stderr is a terminal and off when it is piped or
redirected; `--no-progress` turns it off.

A stale index is diagnosed by input, never a bare refusal: a staleness refusal
and the scan preamble name every differing freshness input as `differing: …`
(e.g. `sha`, `content key`, `authored digest`; the scan preamble's line also
prints its `Git state:` verdict).

Outputs (all under the gitignored `apg/.trans/` directory; the committed
`apg/` dir holds `config.json` plus the durable `apg/layers/` node files —
one JSON file per authored spec node, FQN `<layer>.<type>.<name>` — the
system of record at rest):

| File | Contents |
|---|---|
| `db.lbug` | Derived LadybugDB graph index, rebuilt by a scan from the shared fact store's per-stream fact sets and the `apg/layers/**` node files (queryable) |
| `apg-frontend.log` | Full scanner + ingestor log |

### 3. `apg query [--json] [--durable] "<cypher>"`

Runs a read-only Cypher query against `apg/.trans/db.lbug` (located by walking up
from the current directory). Default output is CSV with a header row; pass
`--json` for pretty-printed JSON objects. `--durable` (boolean, default false;
`--durable=false` opts out) is a durable read-side barrier: the read waits
behind every earlier pending write's durable step before replying and performs
no write step of its own. `--json` and `--durable` may appear in any order
before the Cypher:

```sh
apg query "MATCH (s:Struct) RETURN s.fqn, s.code_type"
apg query "MATCH (f:Function)-[:Calls]->(t:Function) RETURN f.fqn, t.fqn"
apg query "MATCH (f)-[:UnresolvedCall]->(u) RETURN u.fqn AS target, count(f) AS n ORDER BY n DESC LIMIT 20"
apg query --json "MATCH (s:Struct) RETURN s.fqn, s.code_type LIMIT 5"
apg query --json --durable "MATCH (s:Struct) RETURN s.fqn, s.code_type LIMIT 5"
```

Query syntax: `MATCH`/`RETURN` only (no raw SQL) — the CLI's read-only contract,
against the pinned engine's dialect (the build section pins `liblbug` 0.22.3; an
installed binary may link an older engine):

- `ORDER BY`, `SKIP`, `LIMIT`, `labels()` and `count(*)` work, and `labels(n)`
  returns a **string**, not a list. `ORDER BY` takes an alias or expression,
  never a position (`ORDER BY 2` silently sorts by the constant), and after
  `WITH` it must be followed by `SKIP`/`LIMIT`. There is no `OFFSET` and no
  `NULLS FIRST/LAST`.
- Aggregation groups **implicitly** — every non-aggregate in the projection is a
  grouping key, so `GROUP BY` is a parse error — and `collect()` over zero rows
  is `[]` on the pinned engine.
- Backtick a reserved word used as an identifier: `end` is the canonical APG
  column (`` n.`end` ``), and `group` needs it when naming a property or label.
  The reserved set is much larger (`order`, `all`, `any`, `case`, `exists`,
  `index`, `table`, `null`, `true`, `false`, `starts`, `ends`, `where`, `when`,
  `then`, `else`, `union`, `with`, `optional`, `profile`, …), while ordinary
  keywords (`limit`, `match`, `return`, `set`, `count`, `skip`) are legal
  identifiers.
- `EXISTS { … }` / `COUNT { … }` pattern subqueries and read-only `CALL` table
  functions (`show_tables()`, `table_info('X')`, `show_functions()`,
  `db_version()`) work; there is no `CALL {}` and no `JOIN` keyword.
- Comparisons use `=`/`<>` (`!=` is a parse error). List indexing is 1-based;
  slices are inclusive at both ends and accept `[a:b]` or `[a..b]`.
  `list_has_any`, `list_min` and `list_max` exist on the pinned engine.
- Unknown properties are binder errors, so scope every `MATCH` by label. The
  database is derived and disposable: one written by a pre-0.21 engine may be
  rejected or warned about stale string hash indexes — rebuild it with
  `apg scan`, never upgrade in place.

## Querying from opencode

`apg init` (on a fresh target) and `apg upgrade` install the **apg tool suite**
as an opencode **2.x** plugin (into
`~/.config/opencode/plugins/`). In an opencode session, ask the
agent to explore the graph directly — it will pick the right tool:

> *"List the methods of the `Transaction` type in `sdk/go`."*
> *"Who calls `ComputeContentHash`?"*
> *"What functions touch lines 190–240 of `store.go`?"*

Every suite tool takes a required `project` argument — a **registered project
name** (as recorded by `apg project start` / `apg init`) — and none takes a
`directory` or any other path selector. For a project-bound call the shared
plumbing resolves the name through the binary's `apg project resolve <project>`
and runs the real command with the resolved worktree as its working directory
(the caller's cwd is never changed), re-basing stored repo-relative identities
to absolute paths at the tool boundary; `apg_project`'s `start`, `sync` and
`merge` are main-checkout operations and run from the resolved main checkout
instead. An
unregistered name is refused naming the registry and the registered projects,
and an ownerless registered project refuses every project-bound use until a
session claims it with `apg project claim <name>` (the `apg_project` tool's
`claim` action).

| Tool | What it returns |
|---|---|
| `apg_find_symbol` | symbols whose FQN contains a string |
| `apg_modules` | list modules/packages |
| `apg_module_files` / `apg_module_structs` | files / types under a module |
| `apg_file_units` / `apg_file_path` | what a file contains; path → module |
| `apg_methods` / `apg_struct` | methods of a type; type + nested types |
| `apg_callers` / `apg_callees` | incoming / outgoing `Calls` |
| `apg_uses` | `Uses` edges in/out of a unit |
| `apg_unresolved` | unresolvable calls/uses for a unit or file |
| `apg_hunk` | units overlapping a line range (diff/review join) |
| `apg_query` | ad-hoc read-only Cypher (power users) |
| `apg_scan` | rebuild `apg/.trans/db.lbug` |
| `apg_project` | project lifecycle — `start` (main → worktree + branch + branch DB), `sync` (rebase a behind branch onto the default, then re-scan + re-verify), `verify`, `merge` (syncs first, then lands one squashed commit), `claim` (take ownership of an ownerless registered project) |
| `apg_node` / `apg_edge` | durable spec mutations — node files under `apg/layers/`, paired edges through the worktree's live session (write-then-durable: the change applies to the session's held database at once and its node-file serialisation + one commit run as the queued durable step; the `durable` input waits for it) |
| `apg_spec_lint` | deterministic, read-only durable-spec lint (`apg spec lint`) — one severity, every finding an error: the shared validator set plus R3/R4, the tier-1-3 body budget and the tier-1-3 wording rule (inline-code spans and plain negation not flagged; constraints exempt); a sound spec prints `no violations` |
| `apg_plan` / `apg_plan_*` | plan phases/tasks/planned nodes, verify gate |
| `apg_review` / `apg_review_*` | coordinator-mediated writer↔reviewer feedback cycle (transient mirrors) |
| `apg_context` | context-budget guard — `status` measures the caller session's fill, `policy` reports the effective thresholds, `handover` writes and queues the handover markdown |
| `apg_backlog` / `apg_backlog_*` | backlog queue — read the board/list and add/move/update/rm/promote/complete items on the **main checkout's** `apg/backlog/` store (the required `project` resolves to its worktree, then the main checkout root); `complete <id> --merged\|--dropped` lands the item in `done` with its recorded reason (`reason: merged` / `reason: dropped`) |
| `apg_rm` | path-scoped remove — resolves each path against the required registered project's worktree and self-enforces the acting agent's granted globs + the project/worktree boundary |
| `apg_mv` | path-scoped move/rename — source and destination each resolved against the required registered project's worktree and scope-checked (agent globs + worktree boundary; both ends) |
| `apg_cp` | path-scoped copy — source and destination each resolved against the required registered project's worktree and scope-checked (agent globs + worktree boundary; both ends) |

The code-graph tools above return location data; the `apg_project`/`apg_node`/
`apg_edge`/`apg_plan_*`/`apg_review_*` tools operate on the project's spec/plan
graph (see [Graph-native specs and plans](#graph-native-specs-and-plans)).
Database access goes through the worktree's live session — a handle-free client
attaches over the socket and the session applies writes write-then-durable. The
suite tools — the node/edge/query tools, the lookup tools, `apg_scan`,
`apg_project`, the `apg_plan*` and `apg_review*` tools, `apg_stamp` included —
take a `durable` boolean input (default false) that forwards `--durable`: a
durable write returns only after its own durable step completes, and a durable
read waits behind every earlier pending write's durable step before replying
with no write step of its own (see
[Sessions](#sessions-per-worktree-live)).

Every row carries `fqn`, `path`, and `start_line`/`end_line` where relevant, so
the agent can jump straight to source. All suite tools accept an optional
`codeType` (`src`/`test`/`generated`/`external`, plus the structural
`config`/`docs`); omitted = all code, matching the raw graph.

### Status sidebar

The apg status sidebar ships as the opencode plugin directory
`plugins/apg_status/` (installed under `~/.config/opencode/plugins/` by
`apg init` / `apg upgrade`). It renders the main checkout's backlog queue and
the current project's plan and context health from reads alone — it never
writes the queue or the plan.

Its sections render top to bottom as `Done`, `Now`, `Next` and `Later`. The
`Done (N)` heading is always visible above only the latest completed item (the
last in the done bucket's order); selecting the heading expands it to every
done item, with a toggle independent of the other sections. `Now`, `Next (N)`
and `Later (N)` are an exclusive accordion — selecting a section expands it and
collapses the others — with `Next` open by default. The `Done (N)`, `Next (N)`
and `Later (N)` headings count their top-level items (a top-level item is one
named in no other item's `depends-on`; the doing item is always top-level, and
a child item is never a row), and rows keep the bucket's queue-rank order. `Now`
lists the doing item first, highlighted in the host theme's closest-to-orange
token (never a fixed hex colour), followed by the `now` items, and never a
`done` item.

A row shows its id, a `(count)` suffix for its direct children (omitted when it
has none), and a `Now` row carries an inline `⛔` marker when blocked. `Now` rows
also show `id (NN%)` — the item's rounded project-plan progress — or `~` when
the item has no plan. The project item's `Now` row carries the sub-lines from
the binary's project-data stage read: `- stage N/6 - <stage name>`, the phase
and task lines (from the Implementation stage on, naming the first phase not
fully done and the first not-done task in it, with that phase's task count as
the denominator; below Implementation the totals alone, `- phase —/T` and
`- task —/N`), and `- feedback - O:<open> / A:<actioned> / R:<resolved>`.

Selecting a row opens the item details dialog: its id, kind, state, blocked
state and full blocked reason, its percent and stage/phase/task/feedback
summary, and the item's full body with backslash, newline and tab escapes
decoded. Closing the dialog returns to the sidebar.

The sidebar footer is a context status bar for the session's measured context
fill: the bar's full width is the project's hard-stop level and it labels the
raw window percent. The fill is green below `lowerAtPercent`, amber from
`lowerAtPercent` to `hardAtPercent` minus `hardMarginPercent`, and red from
there to the hard stop, read from the project's `context` policy in
`apg/config.json`. An unknown reading draws an empty neutral bar with no
percent.

The sidebar's open section, Done expansion and selected item live in the
plugin's session storage memory, keyed by session, so they persist across the
two-second refresh throttle and a session switch.

## Graph data model

Node types:

| Label | Properties |
|---|---|
| `Module` | `fqn` |
| `File` | `fqn` (path relative to the git toplevel / scan root — the file's identity), `start_line`, `end_line`, `code_type` |
| `Struct` | `fqn`, `path`, `start`, `end`, `start_line`, `end_line`, `code_type` |
| `Function` | `fqn`, `path`, `start`, `end`, `start_line`, `end_line`, `code_type` |
| `Agent` | `fqn`, `path`, `start_line`, `end_line`, `code_type` |
| `UnresolvedTarget` | `fqn`, `category` (`builtin`/`stdlib`/`external`/`func-value`/`interface-method`/`unknown`) |

One `Agent` node exists per definition file under `.opencode/agents/`: its FQN is
the extension-stripped file name (`agent.go-frontend-implementer`), located at
that definition file's path and line span beside the file's `File` node.

Edge types: `Contains` (Language→Module, Language→File — C# only, for a
namespace-less C# file — Module→Module, Module→File, File→Struct,
File→Function, Struct→Struct, Struct→Function), `Calls` (Function→Function), `Uses`
(Function|Struct→Struct), `UnresolvedCall` (Function→UnresolvedTarget, prop
`target_type`), `UnresolvedUse` (Function|Struct→UnresolvedTarget).

Containment is a strict tree: a module — or, for a namespace-less C# file, the
`csharp` language root — contains files, and a file contains the
structs and functions declared in it. For review workflows, this gives you the
file scope directly: `MATCH (f:File {fqn:'...'})-[:Contains]->(n) RETURN n.fqn`
lists a file's units, and every node's `start_line`/`end_line` joins against
diff hunks (which are line-based).

FQN convention: every code FQN is **language-rooted** — the ingestor materialises
one `Language` node per `lang_switch` stream (its FQN is the bare language id,
e.g. `rust`) and renders a module as `<language-id>.<module-identity>`, so
symbols inherit the root: `parent.name` for structs and unique functions;
`parent.name(T1,T2)` for overloads; Go `init` → `parent.init#<file.go>`. Rust
impl methods hang under their self type (`rust.crate.Type.method`), trait
declarations and default methods under the trait; `Uses` edges record
`impl Trait for Type` relationships (`Type → Trait`). TypeScript FQNs are the
rooted npm-package + file-path-prefixed form: a class `Button` in
`src/components/Button.tsx` of package `@co/ui` is
`ts.@co/ui.src.components.Button.Button`, and its method `onClick` is
`ts.@co/ui.src.components.Button.Button.onClick` (each ES module file is its own
namespace, so same-named symbols in different files never collide). In C#,
each `.sln` is a module and each project a module (its path kept whole),
contained by every solution listing it; an unlisted project is a module at the
`csharp` root. Declarations keep namespace-based FQNs; only a cross-project
duplicate gets the collision qualifier `csharp.<project path>.<Namespace>`. A
global-namespace type has the `csharp` root as its parent (type `Alpha` is
`csharp.Alpha`, its members `csharp.Alpha.<member>`); one declared in more than
one compilation is qualified directly under its project module as
`csharp.<repo-relative project path>.<Type>`, with no namespace segment
(projectless members keep `csharp.<Type>`). A file several projects compile has
one owning project, the first listed target framework is the one compiled, and
a namespace-less C# file (a projectless `.cs` or Razor file declaring no
namespace) sits directly under the `csharp` root. The language
roots are disjoint, so a cross-language collision (`rust.apg` vs `py.apg`) is
impossible by construction. Files and foreign references are NOT rooted: a
`File.fqn` is its repo-relative path (relative to the git toplevel, or the scan
root outside a repo) and an `UnresolvedTarget` FQN stays verbatim.

The bundled structural scanner contributes `File` nodes — and `Struct` nodes for
the structures each format exposes (Markdown headings, shell functions, YAML
keys, TOML tables, …) — for the tracked text/config/packaging files the code
frontends don't claim. They are rooted under the structural stream ids (`md`,
`sh`, `yaml`, `json`, `toml`, `xml`, `dockerfile`, `makefile`, `ini`, `sln`,
`misc`)
and their `code_type` is `config`, except Markdown (`md`), which keeps the
built-in `docs`.

`start`/`end` are **0-based byte offsets**; `start_line`/`end_line` are
**1-based inclusive line numbers**; `path` is the repo-relative source-file
identity (the absolute path is reconstructed at the suite-tool boundary). (Java
and TypeScript scanners report `start`/`end` as UTF-16 code-unit offsets,
matching their compilers' native positions.)

## Graph-native specs and plans (the project model)

A change-set is a **project**: a git branch + its worktree. `apg project start
<name>` — run from the main checkout — branches off the default branch, creates
the worktree at `apg/.worktrees/<name>`, copies the main checkout's current
scan into it (`apg scan` must be current on main first — start refuses a stale
or missing scan), and **prints the worktree path**; sessions then work in that
worktree — the suite resolves it from the registered project name, and CLI
invocations run with cwd inside it (walk-up discovery finds the worktree's own
`apg/` and its branch DB). `apg project start` also requires and claims the
backlog item whose id is the project name — the item must already exist in the
`apg/backlog/` queue (any state except `doing`), where a missing item refuses,
naming the queue and the `now` bucket to add it to, and an item already in
`doing` refuses as already claimed
(see [Backlog queue](#backlog-queue)). Main is never a mutation place —
`apg node`/`apg edge`/`apg plan`/`apg review` refuse outside
a project context (the default branch is never a mutation place).

`apg project start <name> --cache-copy auto|clone|copy|skip` (both
`--flag=value` and `--flag value` are accepted) seeds the new worktree's
toolchain cache from the main checkout's. `auto` (the default) attempts a
copy-on-write clone and falls back to a full recursive copy where the
filesystem cannot clone; `clone` fails there with a named error naming the
path and the OS error; `copy` always copies; `skip` creates no cache subtree.
`APG_CACHE_COPY` and the `apg/config.json` key `cache.project-start` supply
the same choice, resolved `--cache-copy` > `APG_CACHE_COPY` >
`cache.project-start` > `auto`.

That cache is **per-worktree**: each frontend's native build cache lives under
the checkout's own `apg/.trans/cache/<language>/` — Go at `<…>/go` (its
`GOCACHE`), Java at `<…>/java/{classes,surface.tsv}`, TypeScript at
`<…>/ts/tsconfig.tsbuildinfo`. It is not the shared fact store: it is
checkout-local, never read from the git common dir, and a fact-store format or
config change leaves it intact.

The **shared fact store** is one redb database per repository at
`<git-common-dir>/apg/facts.db`, shared by every worktree and branch. The
`<git-common-dir>/apg/facts.lock` writer gate serialises writers: a scan that
finds another process writing the store waits a bounded ~30 s and then **exits
non-zero** with an error naming the contention. The gate is held for the
record transaction alone, never while a frontend runs. The legacy
`<git-common-dir>/apg/facts/` directory is retired on the first successful
open and deleted best-effort — the bytes reclaimed are reported, and a failure
is warned and the scan continues.

`apg project delete <name>` — also run from the main checkout — is the abandon
path for a project that is not merged: it removes the project's worktree and
deletes its branch, discarding that branch's commits, and lands the project's
linked `doing` backlog item `done` with reason `dropped` (an absent or
already-terminal item is left unchanged; see [Backlog queue](#backlog-queue)).
`apg project delete <name> --requeue <now|next|later>` instead returns the
linked `doing` item to the named pre-start bucket — appended at the bucket's
end, body and kind preserved, its completion reason, doing sub-state and
blocked record cleared, and re-claimable with `apg project start <name>` —
while the worktree, branch and registry row are still removed; an invalid
destination is refused before the worktree is removed or the item changed, and
an absent or already-terminal item is likewise left unchanged. It refuses
unsafe states
(a worktree with tracked uncommitted changes, a branch not hosted at
`apg/.worktrees/<name>`, the main checkout's current branch) and never touches
the default branch.

`apg project sync <name>` — also run from the main checkout — brings a
**behind** project branch current: when the branch's merge-base is not the
default tip, it rebases the branch onto the default **inside the project's
worktree** (git2; the default branch is read only as the rebase target), then
re-scans and re-verifies the rebased branch graph so the branch is never left
stale or unverifiable. A branch already current is a no-op — no ref moves, no
scan, no verify. A conflicted or failed rebase is aborted with a named refusal,
leaving the default branch, the project branch and its worktree unchanged and
the project retryable; sync never moves the default branch and never removes
the worktree.

`apg project start|sync|merge|delete|data` also take `--durable` (boolean,
default false; `--durable=false` opts out) as a durable read-side barrier: it
waits behind every earlier pending write's durable step before replying and
performs no write step of its own — for `start` through the main worktree's
session before the freshness read, for `sync` and `merge` through the branch
worktree's session before the verify reads, for `delete` through the project
worktree's session before the session close, and for `data <project>` (the
derived staged-flow TSV read) through the named worktree's session before the
staged-flow reads.

The main checkout also keeps a **project registry** at
`<main>/apg/.trans/projects.db` — a binary-owned, local, disposable index
(outside version control) mapping a project name to its worktree path, branch,
owning session and creation time; one worktree belongs to at most one name.
`apg init` registers the built-in `main` row once, and `apg upgrade` refreshes
it in place (one row, the original creation time preserved); `apg project
start <name>` records the new project's row with the calling
`APG_CALLER_SESSION` as owner
(none for a raw CLI call); a name that already has a row is refused, naming the
worktree it resolves to. `apg project merge <name>` and `apg project delete
<name>` remove the row on their success paths (an absent row is a no-op). `apg
project resolve <name>` prints exactly the registered worktree path — the
name → worktree lookup — and `apg project reconstruct` rebuilds every row from
`git worktree list` (the main checkout as `main` plus each linked worktree,
owner cleared, fresh creation time), the repair path for a stale row; nothing
durable lives only in the registry. Ownership gates use: a project-bound caller
is authorised only for the project's owning session or a session whose parentID
chain contains the owner, while the built-in `main` row is readable by every
session; an ownerless row refuses every project-bound use until a session claims
it with `apg project claim <name>` — the claim transfers ownership and reports
the previous owner, and refuses `main` and an unregistered name.

The durable spec is a **node-file store** under `apg/layers/` — one JSON file
per node, authored with `apg node add|rm <layer> <type> <name>` and
`apg edge add|rm <kind> <from> <to>` (see
[Sessions](#sessions-per-worktree-live)); the files are never
hand-edited — the binary validates schema, pairings, and references, and each
write's durable step serialises its node files and makes exactly one git commit.
The FQN is **`<layer>.<type>.<name>`** — the file name IS the identity, no
project prefix. Six layers:

| layer | node types |
|---|---|
| `requirements` | `stakeholder`, `user`, `requirement`, `constraint` |
| `domain` | `group` (core/supporting/generic; either nests subgroups or holds leaf contents, never both), `actor`, `entity` (`entity`/`event`), `value`, `service`, `constraint` |
| `solution` | `system`, `container` (app/service/db/queue), `component`, `person`, `role` (requires `applies-to` container/component/both), `constraint` |
| `implementation` | `note`, `constraint` (attach-only — a note attaches only to implementation-layer code and its `details` edge names exactly one code FQN) |
| `global` | `constraint` (the laws) |
| `plans` (transient) | `PlanPhase`, `Task`, planned Implementation nodes — split across `apg/.trans/plan/` (`phase-<n>.jsonl`, `tasks-<n>.jsonl`, `planned.jsonl`, `progress.jsonl`); `.trans/plans/<project>.jsonl` is the feedback-only companion |

Node files carry both halves of every edge (the out half in the source's file,
the matching in half in the target's). Constraints are **prose** — the binary
validates structure and references at write time; whether the prose holds is
assessed by review, never executed. An `implementation`-layer constraint binds
the whole implementation tier unless it carries one `applies-to` edge per
`Language` it binds — every `applies-to` target is a `Language` node naming any
scan language id (a code language, a structural stream, or `agent`). The
**spine** threads the tiers end to end:
`Stakeholder/User —requires→ Requirement ←driven-by— Service
←realises— Component —implemented-by→ code`; every code node is claimed by
exactly one Component (no shared claims), any requirement traces down to the
code that implements it, any code traces up to the why.

`apg spec lint [--tier requirements|domain|solution]` is the deterministic,
read-only integrity check over that node-file store: it reports the mechanical
R3/R4 violations, the tier-1-3 body-budget rule, the tier-1-3 wording rule
(future/obligation or time-relative prose, with inline-code spans and plain
negation not flagged and a layer-scoped constraint exempt), and the shared
mechanical validator set — the edge-kind matrix, the event-only
`publishes`/`subscribes` target rule, and the model cardinalities, the same
functions the write path calls — every finding a blocking error on the
non-zero-exit path, and a sound spec printing exactly `no violations`.
It never writes. `--tier` is cumulative: the named tier is checked together
with every tier above it, including each coverage rule whose supplying tier is
in scope; omitted, it checks all tiers. Change-set delta coverage is not a lint
rule — that is the `apg plan verify` gate.

`apg spec` also carries git's durable-spec merge tooling.
`apg spec merge-driver <base> <ours> <theirs>` is the three-way merge driver
that `apg init` and `apg upgrade` (and `apg project start`'s self-heal) bind
`apg/layers/**` to
in `.gitattributes`, registering the command `apg spec merge-driver %O %A %B`
repo-locally; git invokes it per conflicted node file, it merges base/ours/
theirs, validates the result with the same per-node and per-out-edge validators
as the write path, and writes it canonically — a conflicting field or an
invalid result exits non-zero and leaves the path conflicted rather than
landing a bad node file. `apg spec conflicts` prints each unmerged
`apg/layers/**` file with its `base`, `ours` and `theirs` stages (`(absent)` for
an add/add conflict's missing base), and every graph read refuses while the
tree is unmerged, naming the same report. `apg spec resolve <fqn>
[--side base|ours|theirs] [--field body|properties.<key>=<side>]...
[--edge out|in:<kind>:<other>=<side>]...` resolves one conflicted file: it
starts from `--side` (default `ours`), replaces each named body/property/edge
with the chosen stage's value (a property or edge that stage lacks is removed),
validates the node, runs the resolution-scoped lint over the tree with the
resolution applied, and restores the conflicted file and refuses on a real
violation; on success it writes the canonical node file and stages it in the
index (clearing its conflict stages) without committing. This is the
conflict-scoped carve-out that works on the default branch, where the ordinary
`apg node`/`apg edge` mutations still refuse.

### Sessions (per-worktree live)

Database access goes through the worktree's **live session**: one long-lived
`apg session serve --worktree <path>` process per worktree, titled
`apg-session <project>` and holding the worktree `apg/.trans/db.lbug`
connection. `apg session serve` is a hidden subcommand: `apg --help` names it
only in its Sessions prose, not as a command entry, and the client spawns it
lazily. Its Unix-domain socket is
`/tmp/apg_<root-hash>_<project-hash>_<seed>.sock`; the prefix names the main
checkout and the project id (`main` on the main checkout, else the registered
project name, else the branch, else the checkout directory name). A session
client is handle-free: it attaches to the socket for the length of its
invocation and opens no database handle itself.

- **Lazy start.** No session starts ahead of time: the first request discovers
  the live socket and attaches. When no socket is found the caller takes the
  blocking `apg/.trans/session.lock` startup flock, re-runs discovery, and then
  sweeps stale sockets and spawns the detached `apg session serve --worktree
  <path>`; it keeps the lock until the spawned socket is bound, so concurrent
  first callers attach to the one elected session instead of spawning a
  second. A stream that ends before a terminal response (the idle-close race)
  re-discovers, re-sends the same request, up to three attempts.
- **One connection, one queue.** Every client connection pushes its requests
  onto a single shared queue that the session dispatches in order on its one
  held connection, so all clients see one consistent, serialised graph.
- **Idle close.** Every dispatched request resets the idle timeout (default
  300 s; `APG_SESSION_IDLE_TIMEOUT_SECS` overrides it with a positive whole
  number of seconds, an invalid value refused by name). On expiry the session
  enters Closing: it stops accepting new connections, drains the already-queued
  requests, drains every pending durable write, releases its held connection
  and its socket, and exits; the next request lazily starts a fresh session.
- **Write-then-durable.** `apg node add|update|rm` and `apg edge add|update|rm`
  send the validated change to the live session as one `write` request. The
  session applies it to its held connection at once — immediately queryable, a
  delete's row removed at once — and queues its durable step (write the node
  file(s) under `apg/layers/**`, make exactly one git commit, refresh the Scan
  row) behind every earlier pending write, in apply order. Without `--durable`
  the command returns once the change is applied, before that step runs;
  nothing reaches `apg/layers/**` or git until the durable step does.
- **`--durable`.** `apg node` and `apg edge` take `--durable` (boolean, default
  false; `--durable=false` opts out): a durable write returns only after its
  own durable step completes. `apg query`, `apg scan`, the `apg project`
  commands (`start`, `sync`, `merge`, `delete`, `data`), the `apg plan`
  commands (`phase|task add|update|rm`, `planned add|rm`, `task status`,
  `stamp`, `verify`, `render`) and the `apg review` commands (`add`, `action`,
  `resolve`, `reject`, `list`) also take `--durable` (boolean, default false;
  `--durable=false` opts out) for the durable barrier — the read-side barrier
  where the command only reads (`verify`, `review list`), with `render`
  accepting the flag for CLI uniformity and threading no session request. On
  the session wire the `durable` flag rides on reads too: a durable read waits
  behind every earlier pending write's durable step before replying and
  performs no write step of its own. The suite tools — the node/edge/query
  tools, the lookup tools, `apg_scan`, `apg_project`, the `apg_plan*` and
  `apg_review*` tools, `apg_stamp` included — take a `durable` boolean input
  (default false) that forwards `--durable`: a durable write returns only
  after its own durable step completes, and a durable read waits behind every
  earlier pending write's durable step before replying with no write step of
  its own.
- **Lock order.** `session.lock` is always taken before `specs.lock`. The
  active session holds no `session.lock`; its `transient`, `reproject` and
  `pending-removal` operations take the worktree's `specs.lock` (a contended
  one is parked and retried without blocking the rest of the queue).
- **No lifecycle.** There is no `apg session start|save|end|abort`, no
  `apg_session` suite tool, and `apg session save` is removed (not a no-op):
  durability is the durable step, not a session save. The only `apg session`
  spelling is the hidden `apg session serve --worktree <path>`.
- **Scan, merge and delete close the session.** A non-force `apg scan` over an
  existing `db.lbug` routes its database work to the live session as one
  exclusive `rebuild-scan` request on the session's queue (a first scan and
  `--force` rebuild in-process, `--force` closing the session first under
  `session.lock`); `apg project merge`, `apg project sync` and `apg project
  delete` close the worktree's live session under `session.lock` before their
  rebuild or removal. A close drains every pending durable write, and the next
  database call lazily starts a fresh session. `apg project start` leaves the
  new worktree session-free. Freshness is judged against the last commit.

### Planned Implementation nodes (the pre-build bridge)

Code a plan will build exists in the graph *before* it is written: the
plan-writer declares it as a **planned Implementation node** — a
`Module`/`File`/`Struct`/`Function` record at its **real code FQN** carrying
`status: planned` (`apg plan planned add <project> <kind> <fqn>`; revised by
`apg plan planned rm` then a re-add — there is no `planned update`). When the
code actually exists, the next **branch scan replaces the planned node**: the
scanner finds the FQN, clears `status`, fills in the location, and re-points
its incident edges. On `main` there are no planned nodes — every Implementation
node is real code, and the spine resolves straight through to it.

### Plans & feedback (transient)

The plan lives in the gitignored, branch-local split store at
`apg/.trans/plan/` — one per worktree, holding `phase-<n>.jsonl`,
`tasks-<n>.jsonl`, `planned.jsonl` and `progress.jsonl`; its companion
`.trans/plans/<project>.jsonl` carries feedback on plan targets only and is
never the plan. A plan is implicit — one per worktree, born with it and dead
with its branch, never created or removed as a whole: the authoring verbs act
on entities inside it (`apg plan phase|task add|update|rm`,
`apg plan planned add|rm`), and the plan-level spellings are refused by name.
Feedback lives in the `.trans/<tier>/`
mirrors (in the tier dir of the attached node). Both die with the branch —
nothing is committed. `apg plan phase|task add|update|rm`,
`apg plan planned add|rm`, `apg plan task status`, `apg plan stamp`,
`apg plan verify` and `apg plan render` accept `--durable` (boolean, default
false) for the durable barrier — threaded into the command's session request,
the read-side barrier where the command only reads (`verify`), with `render`
accepting the flag for CLI uniformity and threading no session request; the
`apg review add|action|resolve|reject|list` commands accept the same flag for
the durable barrier (the read-side barrier for the read-only `list`). A task's
own properties are **title** and **status**;
everything else about it is edges: exactly one **assigned-to** Agent, exactly
one **implements** Component (every task names the one Component it
implements), and its per-kind operation edges —
`creates` (a planned node), `modifies` (existing code, or a planned node
licensed at verify by a `creates` of the same FQN in an earlier plan phase),
`deletes` (existing code only), `renames`/`moves` (the live source, plus a
`target` edge to the planned destination). A target-less activity carries no
operation edge.

- `apg plan task status <project> <task-fqn> done` is an **implementer
  assertion** — no graph verification.
- **Phase completion is derived and latched**, never asserted by a milestone
  verb: a phase owning at least one task completes when every task is terminal,
  its valid `review:implementation-phase-<n>` stamp is present and zero open
  Feedback reviews it or its tasks — reported by the plan readers and by the
  verify gate's green summary, and terminal once latched; the gate itself
  refuses on missing or stale required stamps and on unresolved Feedback, never
  on an incomplete phase. The plan itself survives until verify.
- `apg plan verify <project>` runs the **pre-merge coherence gate** (every
  planned node **realized** — a branch scan found real code at its FQN; all
  feedback resolved; every `implemented-by` claim and added/changed requirement
  in the change-set delta is covered by a task or phase; every `modifies` of a
  planned node licensed by a `creates` of the same FQN in an earlier phase) and
  prints the merge handoff. `apg project merge <name>` (from the main checkout)
  first **syncs** the branch — the same rebase → re-scan → re-verify, a current
  branch a no-op — then runs verify → merge → guarded main rebuild, landing the
  change-set as exactly one squashed commit on the default branch — single
  parent = the pre-merge tip, tree = the merged tree — never a fast-forward and
  never a two-parent merge commit. A post-merge rebuild that
  fails — a returned error or a panic — unlands the merge instead of leaving a
  stale main graph, as does one that reports success but leaves the graph stale
  for the merged HEAD or drops a Language root the merged branch's graph
  carried: the default branch is hard-reset to the pre-merge commit, the stale
  main derived index (`apg/.trans/db.lbug`) is discarded, and the project
  branch and worktree stay so re-running `apg project merge <name>` retries with
  no manual main scan. Push/tag remain human-approved acts.

## Backlog queue

A single queue of work items lives on the **main checkout** at `apg/backlog/` —
one `apg/backlog/<id>.md` file per item (the file name is the id). Every item
names a **kind** — a stem resolving to a tracked definition file
`apg/types/<stem>.md`, whose fenced front-matter carries `merge: true|false`
(and an optional `emoji: <glyph>` line); `apg init` and `apg upgrade` seed
`feature`, `defect`, `chore` and `theme` with `merge: true` (the `theme`
definition carrying `emoji: 📁`) and `spike` with `merge: false`. Every item
holds exactly one of five states, ordered from coldest to terminal — `later`,
`next`, `now`, `doing`, `done` — plus one integer **rank**; a lower rank is the
earlier position within its state. `move` slots an item between its destination
bucket's neighbours with a sparse rank (`--before`/`--after`), rewriting only
that item's file and never renumbering the rest (an exhausted integer gap is the
one case that needs a bucket renumber).

The queue is **local** by default: `apg/backlog/` is gitignored and the items
are branch-local files. A repo opts into **durable** mode with the committed
`apg/config.json` flag:

```json
{ "durable": true }
```

Durable item files are tracked; `apg init`, `apg upgrade` and
`apg project start`'s self-heal keep the flag, the `.gitignore` entry and the
tracked set matched to the mode.
In both modes item markdown is never graphed: the tool-owned top-level `apg/`
layout is pruned config-independently — the filtered snapshot's built-in prunes
drop it before any claim glob matches (`is_builtin_prune`), the ingestor drops
any remaining `apg/` record (`under_apg_layout`), and `structfrontend` skips it
at the scan root — and the scaffold adds no scan `ignore` pattern. The `apg
backlog` verbs rewrite the item file and re-derive the
disposable `apg/.trans/backlog.db` index; in durable mode they leave the commit
to you (the project-lifecycle helpers below commit their own item change).

`apg backlog <sub> …` — run from the main checkout:

- `add <id> --kind <stem> --body <text> [--state <s>] [--rank <n>]` — create
  one item (state defaults to `later`; appended past the bucket's last rank when
  `--rank` is omitted; a repeated id is refused; a kind with no `apg/types/`
  definition is refused).
- `move <id> <state> [--before <id>] [--after <id>]` — re-bucket and position one
  item; with neither neighbour it is appended past the bucket's end.
- `rm <id>` — delete one item and drop its index row.
- `update <id> [--kind <stem>] [--body <text>] [--state <s>] [--rank <n>]` —
  edit an item in place (a kind with no `apg/types/` definition is refused).
- `list` — one tab-separated row per item in queue order, the columns `id`,
  `kind`, `state`, `blocked`, `reason`, `body` and `depends-on` (the item's full
  `depends-on` id list, comma-separated in one cell and empty when it has
  none), with no `project` column; `board` — the five buckets,
  each in queue order, every item tagged with its kind (`[<kind>]`, empty
  brackets for a legacy item with no kind).
- `promote <id>` — advance one state (`later` → `next` → `now` → `doing` →
  `done`).
- `complete <id> --merged|--dropped` — land the item in `done` with a required
  reason: `--merged` records `reason: merged`, `--dropped` records
  `reason: dropped`; a bare or both-flag completion refuses.
- `archive <id>…` — move each named `done` item out of the queue to
  `apg/backlog/archive/<id>.md`, content unchanged. Retention follows the
  committed `apg/config.json` `durable` flag per checkout: durable mode stages
  the move as one index rename per item (the file stays tracked); local mode
  refuses, naming the local mode, and creates no archive file. An id naming no
  `done` item refuses in either mode. Nothing is committed; the derived index is
  refreshed once at the end.
- `prune [<id>…] [--keep-done <n>] [--reason merged|dropped] [--yes]` — retire
  `done` items from the queue, selected by explicit ids, by keeping the first
  `n` `done` items in queue order (rank then id), or by completion reason. An
  explicit id naming a missing or non-`done` item refuses. Without `--yes` it is
  a dry run — reporting each `would archive` (durable mode) or `would delete`
  (local mode) item, the item count, and every dependent `depends-on` rewrite —
  touching no file and no index entry; `--yes` applies the selection: durable
  mode stages each move to `apg/backlog/archive/<id>.md` as an index rename,
  local mode deletes the item file; each pruned id is stripped from every
  remaining dependent's `depends-on` (an unstaged rewrite, every rewritten
  dependent named), the derived index is refreshed once, and nothing is
  committed. There is no `--archive` or `--delete` override — retention
  follows the committed mode.
- `sync` — bring the derived index in line with the item files (rebuilding only
  when stale or damaged); `rebuild` — force a full re-derivation.
- `lint` — report the queue's inconsistencies as errors: a duplicate rank within
  a state, a `doing` item whose id names no live registered project, a `done`
  item without a recorded reason, a non-`done` item that records a `reason`
  (the artifact of a reopen attempt), an item whose `kind` is absent or names no
  `apg/types/` definition.

`done` is terminal: `move` and `promote` refuse a `done` source — naming the
item, the terminality and the two paths of keeping it finished or adding a new
item — while `complete` still enters `done` from any state. No queue verb writes
`doing` directly — `add --state doing`, `move … doing`, an
`update --state doing` and a `promote` across `now → doing` all refuse, because
an item enters `doing` only through `apg project start <id>` (its claim). Every
other route into `done` follows the same requirement — `add --state done`, a
`move` or `update` to `done` on an item that records no reason, and a `promote`
across `doing → done` all refuse — so a `done` item without a recorded reason is
reachable only by hand-editing its file, which `lint` reports.

The suite mirrors the queue with `apg_backlog` (`view: "board"` or `"list"`),
`apg_backlog_add`, `apg_backlog_move`, `apg_backlog_update`, `apg_backlog_rm`
and `apg_backlog_promote`. Each tool takes a required `project`, resolves it to
that project's worktree and derives the main checkout root — the queue is only
ever read and written there, never in a project worktree.

The project lifecycle ties into the queue. `apg project start <id>` requires
and claims backlog item `<id>` — the positional id is both the item id and the
project name, so no separate link is stored. The claim moves the item to
`doing` (a claim records no bucket — the item's state is its queue position) in
one local commit on the default branch (never pushed) before the worktree is
cut, so the new branch inherits it (a local-mode item is gitignored and written
with no commit); a missing item refuses, naming the `apg/backlog/` queue and
the `now` bucket. `apg project delete <name>` abandons the project: it removes
the worktree and registry row and lands the linked `doing` item (the item whose
id equals the project name) `done` with reason `dropped` — exactly as
`apg backlog complete <id> --dropped` writes it — one local commit when tracked
(a gitignored write otherwise) before removing the worktree/branch. With
`--requeue <now|next|later>` the delete still removes the worktree, branch and
registry row, but lands the linked `doing` item in the named pre-start bucket
instead — appended at the bucket's end, body and kind preserved, completion
reason, doing sub-state and blocked record cleared, one local commit when
tracked — so `apg project start <id>` can claim it again; an invalid
destination is refused before the worktree is removed or the item changed. A
project with no linked `doing` item (the item absent or already terminal) is
still deleted and changes no backlog item, with or without `--requeue`. `done`
is terminal; the explicit `--requeue` on `apg project delete` is the only
project-lifecycle transition that returns a claimed item to a pre-start bucket,
and an abandon or requeue
failure refuses the delete rather than orphaning the item.
`apg project merge <name>` lands the item whose id equals the project name
`done` with `reason: merged`, inside
the one squashed merge commit (in local mode it writes the completed item to
the main working tree after the merge succeeds). A merge whose linked item is
not `doing` — missing, or in another state — refuses before the default branch
is touched, naming the project, `apg/backlog/<name>.md`, that state or the
absence, and the fix: abandon the project with `apg project delete <name>` (its
linked `doing` item, if any, lands `done` with reason `dropped`; `done` is
terminal), add a fresh item
with `apg backlog add <new-id> --kind <stem> --state now`, then claim it with
`apg project start <new-id>` — a surviving worktree and registry row make
`apg project start` refuse, and a terminal item cannot be re-claimed. Merge
likewise refuses a linked item whose kind is `merge: false` (a spike) or names
no `apg/types/` definition: an item of such a kind reaches `done` through
`apg backlog complete <id>` alone, never `apg project merge`.

## Configuration

`apg/config.json` (or a legacy `apg.json` at the project root) carries the scan
`ignore` list (below), the `frontends` frontend-option maps (below), the `cache`
section (described under *Cache materialisation at project start*), and the
backlog `durable` flag (see [Backlog queue](#backlog-queue)). There is no `default`/`types`/`structural`
key — code-type classification is **built-in-only**: every file is classified by
the built-in per-language rules (test/generated/external; for Rust, `test` =
`*_test.rs`, a `tests.rs` filename, or a `test`/`tests` path segment,
`generated` = `gen`/`generated` segment, `external` = `vendor`). A legacy config
that still carries those keys is accepted but ignored, classified by the same
built-in rules.

```json
{
  "ignore": ["dist/**"]
}
```

The optional **`ignore`** list excludes matching paths from the whole scan. It
is an array of gitignore-format patterns matched against repository-relative
paths, applied as one root-level ignore file: `*`, `?`, `[...]` and `**` globs,
a trailing `/` matching directories only, a leading `!` negating an earlier
entry, a leading `/` anchoring to the repository root, and a slash-free entry
matching at any depth. The last matching entry wins, and a directory an entry
excludes cannot be re-opened by a later `!` entry. Matching files and
directories — the module scaffolding of a matched directory included — are
dropped from every code, structural and agent stream (git-tracked paths
included) on a plain `apg scan` and on the main rebuild after `apg project
merge`. The key is additive: an absent key excludes nothing. It is the only
repository-configurable scan exclusion — no CLI flag or other config key
composes with it.

### Frontend options

`apg scan` has no per-frontend flags. A scanner's options live under the
`frontends` key, keyed by its language id; the core forwards each object's
canonical JSON text to that frontend's process in the `APG_CONFIG` environment
variable (`{}` when the key or the id is absent) and interprets none of it.

```json
{
  "frontends": {
    "cobol": { "dialect": "ibm", "copy-path": ["copybooks"] },
    "rust":  { "build-scripts": false }
  }
}
```

The COBOL frontend reads `dialect` (`cobol85` default; `cobol2002`,
`cobol2014`, `ibm`; `cobol2023` refused) and `copy-path` (a list of copybook
search directories, resolved against the scan root when relative). The Rust
frontend reads `build-scripts` (a boolean; `false` skips cargo build scripts and
the proc-macro server). A frontend ignores keys it does not know. Each stream's
`config_digest` is the digest of that stream's own `frontends.<id>` object, so
changing an option re-targets that stream and re-runs its scanner on the next
scan, leaving every other stream's record untouched. The scanner-side contract
is [SCANNER.md](SCANNER.md).

### Cache materialisation at project start

`apg/config.json` may carry a `cache` section selecting how `apg project start`
seeds the new worktree's toolchain cache:

```json
{
  "cache": { "project-start": "auto" }
}
```

`project-start` is `auto` | `clone` | `copy` | `skip`; the clone fallback
matrix is described under
[the project model](#graph-native-specs-and-plans-the-project-model).
`--cache-copy` and `APG_CACHE_COPY` override it — `--cache-copy` >
`APG_CACHE_COPY` > config > `auto` — and an unknown value is rejected with
`invalid cache-copy policy … — accepted values: auto, clone, copy, skip`.

## Java projects

`apg` scans Java via a `java` process using javac's public compiler API. It
requires **JDK 21 or newer** on your PATH; older JDK releases are not
supported. The brew formula depends on `openjdk`, but openjdk is keg-only, so
`java` is not on your PATH by default. Either link it or export it:

```sh
export PATH="$(brew --prefix openjdk)/bin:$PATH"
# or
brew link --force openjdk
```

## Building from source

Requires: a Rust toolchain and the native build deps — `gcc`/`g++` (the C++
frontend), Go ≥ 1.25 (the Go frontend), `javac` 21 (the Java frontend),
`node`/`npm` (the TypeScript frontend; `build.rs` runs `npm ci` in
`src/tslib`), and a .NET SDK (the C# and T-SQL frontends; `build.rs` runs
`dotnet publish` for `src/csharplib` and `src/sqllib`), plus a C compiler for
the PowerShell frontend (`src/pslib` compiles the tree-sitter runtime and the
grammar's generated C sources). Network is needed at
build time to fetch the pinned rust-analyzer and Ruff/ty engine crates,
`golang.org/x/tools`, the structural scanner's crates.io dependencies, the
PowerShell frontend's crates.io tree-sitter crates (`tree-sitter` and
`woodruffw-trough-tree-sitter-powershell`), and
NuGet packages (including `Microsoft.SqlServer.TransactSql.ScriptDom
180.140.0`).

The base binary does **not** bundle LadybugDB and needs no `cmake`: it links a
**prebuilt static `liblbug`** (0.22.3, fetched from the LadybugDB release and
pointed at with `LBUG_LIBRARY_DIR` / `LBUG_INCLUDE_DIR`) and links OpenSSL
(`openssl@3` on macOS; `pkg-config` + `libssl-dev` on Linux) dynamically. The
base scanner's build deps are therefore Rust + network + that prebuilt static
library; at scan time it needs nothing. The bundled structural scanner
(`src/structlib`, a standalone non-workspace crate) is built the same way and
is equally self-contained at scan time.

The toolchains that compile or stage a frontend are pinned in repo-visible
files consumed by every build path that compiles a frontend, exact where the
mechanism can enforce it: Rust `1.100.0` (the repo-root `rust-toolchain.toml`,
whose `channel` rustup's parent-walk applies to the main crate and every
cargo frontend crate — `src/rustlib`, `src/pylib`, `src/structlib`,
`src/agentlib`, `src/cobollib`, `src/pslib`, `src/terraformlib`,
`src/biceplib`), Node on the
`26.x` line (`src/tslib/package.json`'s `engines.node` range `>=26.8.1 <27`,
enforced fail-closed by `engine-strict=true` in `src/tslib/.npmrc`; CI pins the
exact `26.9.0`), and Go on the release Linux CI path (`GOTOOLCHAIN` +
`actions/setup-go`, `1.27.1`). Where a path cannot enforce an exact version the
requirement is a documented floor or line, not a floating latest:
`src/golib/go.mod`'s `toolchain go1.27.1` directive bounds the bottle/ambient
path (whose formula `depends_on "go"` is unversioned), so an ambient newer Go is
used as-is; the Homebrew `bottle` path's unversioned `rust`/`node` follow the
same model — its `rust` is not rustup and ignores the root `rust-toolchain.toml`,
and its `node` floats within the `26.x` line that `engine-strict` admits.

```sh
git clone git@github.com:antz29/apg.git
cd apg
cargo build --release
./target/release/apg --version
```

`build.rs` compiles the scanner frontends and stages them to
`target/<profile>/frontends`, which the binary finds at runtime relative to
itself (`<exe_dir>/frontends` or `<exe_dir>/../libexec/frontends`). Set
`APG_FRONTEND_DIR` to override, or `APG_BUILD_FRONTENDS` (comma-separated
allowlist: `go`, `java`, `cpp`, `rust`, `ts`, `csharp`, `struct`, `py`, `agent`, `cobol`, `sql`, `ps`, `terraform`, `bicep`;
`0` to skip all; `struct` is the bundled structural scanner and `agent` the
agent-definition frontend) to
limit what build.rs compiles — the split brew formulae rely on this.

Every worktree of a checkout shares one cargo target root: an exported,
non-empty `CARGO_TARGET_DIR` when set, else the main checkout's `target/`,
derived from `git rev-parse --git-common-dir` (which names the main checkout's
`.git` even from a linked worktree), so `target/<profile>/frontends` above is
`<target-root>/<profile>/frontends`. The gate exports that root so its binary,
`cargo build` and `cargo test --lib` write there, the e2e runner logs under it,
and `build.rs` passes `--target-dir`
at `<target-root>/frontend-crates` to its eight standalone-crate builds
(`src/{rustlib,structlib,pylib,cobollib,pslib,agentlib,terraformlib,biceplib}`) — no build writes a
worktree-local or crate-local `target/`. That nested directory is the dedicated
subdirectory the outer build never locks; `build.rs` resolves each
standalone-crate frontend from `<target-root>/frontend-crates/release/<bin>`,
and a structural guard fails the build when the nested target equals the outer
target root or lies inside the outer profile dir.

The test suite is split into three tiers (`global.constraint.test-tier-boundaries`):
**unit** (exactly one unit) and **int** (2+ units) are pure in-memory tests that
fake filesystem/database/git/process; **e2e** is any test that does real I/O (a
temp dir, `db.lbug`, git, or a spawned process) and is `#[ignore]`d by definition.
Unit and int tests live in a sibling `src/<module>/tests.rs` (or `src/tests.rs`
for a crate root) reached by a `#[cfg(test)] mod tests;` declaration, in inner
`unit` and `int` submodules; e2e tests live in each crate's top-level
`tests/<module>_e2e.rs` integration crate, wrapped in `mod e2e` (libtest paths
`e2e::…`) and `#[ignore]`d; only the root, structlib and pylib crates share a
`tests/common/mod.rs`; so the tiers run separately:

```sh
cargo test --lib    # fast default gate: unit+int only, seconds, no e2e
cargo test-unit     # unit tier only       (cargo test tests::unit::)
cargo test-int      # int tier only        (cargo test tests::int::)
cargo test-e2e      # e2e tier only, opt-in (cargo test e2e:: -- --ignored --test-threads=4)
```

The e2e tier is the opt-in final gate; it exercises a scratch `/tmp` git repo and
also runs the release-version guard (which reads `Cargo.toml`/`Cargo.lock`/
`README.md` and is therefore e2e), so the release gate is
`scripts/gate.sh --e2e-full` — the complete e2e selection (`cargo build` +
`cargo test --lib` + every e2e scenario).

The gate is `scripts/gate.sh` — the single command that runs, stopping at the
first failure: `actionlint` over `.github/workflows/*.yml` (skipped with a
warning where the dev-machine tool is absent) → a per-file `ruby -c` over
`Formula/*.rb` → the shell syntax check (`sh -n`/`bash -n` over `install.sh`
and each `scripts/*.sh`, the shell chosen per file by its shebang) →
`cargo fmt --check` → `build budget` (the automatic pre-build reclaim
described below) → `cargo clippy --all-targets -- -D warnings` →
`cargo build` → `cargo test --lib` (the fast unit+int default suite) → the
`opencode-suite/node_modules` bootstrap from the committed
`opencode-suite/bun.lock` (checks every dependency
`opencode-suite/package.json` declares and runs `bun install --frozen-lockfile`
when any declared dependency is missing, skipped when all are present) → the
suite-local type check (`tsc --noEmit -p tsconfig.json` in `opencode-suite/`)
→ `bun test` (in `opencode-suite/`) → `node --test` (in `src/tslib/`).
`scripts/gate.sh --e2e` and `scripts/gate.sh --e2e-full` both append the e2e
tier through the per-binary runner `bash scripts/test-e2e.sh`, and differ only
in that runner's selection: `--e2e` is the **hermetic**
selection — the built `apg` binary alone, so a scenario that spawns a
per-language frontend (an acceptance scan) or the pinned-scale 50k-file rescan
is excluded — while `--e2e-full` is the **complete** selection, running every
e2e scenario (the real-frontend acceptance scans and the pinned-scale rescan
included). The runner builds every `*_e2e` test binary once and runs each as
its own process under a bounded pool: `E2E_JOBS` concurrent binaries (default
`min(8, CPU cores)`) at `E2E_THREADS` libtest threads each (default 4), heavy
binaries capped at `min(2, E2E_THREADS)`, one log per binary under
`target/e2e-logs/`, and a non-zero exit on any failure — and the opencode-suite
boundary e2e. It is run-only for every agent except `build-implementer`, which
owns `scripts/**`.

`scripts/gate.sh --reclaim` removes the checkout's derived build trees — the
main checkout's `target/`, resolved from `git rev-parse --git-common-dir`,
plus the eight `src/{rustlib,structlib,pylib,cobollib,pslib,agentlib,terraformlib,biceplib}/target`
roots — and is the manual form of the same path every gate run now takes:
each default, `--e2e` and `--e2e-full` run carries a **build budget** step
between `cargo fmt --check` and the first compiling cargo step (`cargo clippy
--all-targets -- -D warnings`) that measures that same set (worktree-local
targets out of scope) and, over budget, reclaims it through `--reclaim` and
carries on — no human sign-off. The budget defaults to **10 GiB = 10737418240
bytes** and is overridden only through `APG_GATE_BUILD_BUDGET` (a plain integer
or a `K`/`M`/`G` binary suffix); a non-empty invalid value fails the gate
closed with a named error before any build step, and there is no CLI flag. A
cross-process lock spans measure and reclaim; an exported non-empty
`CARGO_TARGET_DIR` still means an explicitly pointed target root, so the
automatic step does nothing and `--reclaim` refuses with a named error and
deletes nothing, and no inside/outside-the-checkout path comparison is made.
The tracked tree, `apg/layers/**` and the `apg/.trans` scan fact store stay
untouched.

## Project layout

```
src/main.rs          apg CLI (init / scan / query / node / edge / plan / project / review) + pipeline driver
src/ingest.rs        two-pass ingestion, canonical FQN rendering
src/load/            PARQUET load files → db.lbug
src/classify.rs      code_type classification
src/layers.rs        node-file model: layers, validation, ingestion of apg/layers/
src/node_cmd.rs      durable node-file mutations (apg node / apg edge)
src/plan_cmd.rs      phased execution plan (apg plan, incl. the verify gate)
src/project_cmd.rs   project contexts (apg project start / merge, git2)
src/review_cmd.rs    coordinator-mediated writer↔reviewer feedback cycle (apg review)
src/specs.rs         plan/feedback JSONL serialization + re-ingest on scan
src/git.rs           git2 identity + worktree operations
src/version_gate.rs  apg/config.json layout version gate
src/golib/           Go scanner
src/javalib/         Java scanner (javac)
src/cpplib/          C++ scanner (tree-sitter)
src/rustlib/         Rust scanner (rust-analyzer engine; separate Cargo project)
src/tslib/           TypeScript scanner (official TypeScript compiler, Node)
src/csharplib/       C# scanner — .cs/.csx/.cshtml/.razor (Roslyn + Razor; project-aware; separate build)
src/pylib/           Python scanner (Astral ty/Ruff engine; separate Cargo project)
src/cobollib/        COBOL scanner (hand-written COBOL parser; separate Cargo project)
src/sqllib/          T-SQL scanner (ScriptDom; separate .NET project)
src/pslib/           PowerShell scanner (woodruffw-trough-tree-sitter-powershell; separate Cargo project)
src/terraformlib/    Terraform scanner (hcl-edit; separate Cargo project)
src/biceplib/        Bicep scanner (hand-written parser; separate Cargo project)
src/structlib/       bundled structural scanner — Markdown + shell/YAML/JSON/TOML/XML (incl. MSBuild .csproj/.vbproj/.vcxproj/.sqlproj/.props/.targets, .config/.resx)/sln/Dockerfile/Makefile/INI + residual misc (standalone non-workspace Rust crate; absorbs the retired src/mdlib)
src/agentlib/        bundled agent-definition frontend — `.opencode/agents/*.md` → Agent nodes (standalone non-workspace Rust crate)
opencode-suite/      install template for `apg init`/`apg upgrade` (plugins/, lib/, agents/; embedded in src/main.rs)
install.sh           curl | sh installer for Linux (prebuilt release tarballs)
Formula/scanner.rb     apg binary (ingestor + query CLI) + bundled structural and agent-definition frontends
Formula/apg-go.rb      Go scanner frontend
Formula/apg-java.rb    Java scanner frontend
Formula/apg-cpp.rb     C++ scanner frontend
Formula/apg-rust.rb    Rust scanner frontend
Formula/apg-ts.rb      TypeScript scanner frontend
Formula/apg-csharp.rb  C# scanner frontend
Formula/apg-py.rb      Python scanner frontend
Formula/apg-cobol.rb   COBOL scanner frontend
Formula/apg-sql.rb     T-SQL scanner frontend
Formula/apg-ps.rb      PowerShell scanner frontend
Formula/apg-terraform.rb  Terraform scanner frontend
Formula/apg-bicep.rb      Bicep scanner frontend
```

## License

MIT
