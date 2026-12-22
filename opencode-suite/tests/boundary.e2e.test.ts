// e2e boundary test for the curated suite tools: the stored<->absolute identity
// conversion (against a candidate `apg` binary) and the V2 plugin/fs-scope
// surface (a faked opencode 2.x tool context + scratch /tmp repos). All are
// real I/O, so all are opt-in suite e2e.
//
// OPT-IN: real I/O (a scratch /tmp git repo, spawning `apg query`, git
// subprocesses). Plain `bun test` skips it; run it with
//
//   APG_SUITE_E2E=1 APG_BINARY="$PWD/target/debug/apg" \
//     bun test tests/boundary.e2e.test.ts
//
// Never pointed at a real project — only a throwaway /tmp repo
// (`global.constraint.no-real-project-test`).
import { test, expect } from "bun:test"
import { existsSync } from "node:fs"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"

import {
  runCypher,
  runCli,
  runInProject,
  resolveProjectPath,
  resolveProjectWorktree,
  findSymbolRebaseColumns,
  fsScopeDecision,
  mainCheckoutRoot,
  csvToRows,
  lit,
  MISSING_WORKTREE_ERROR,
  NO_DB_ERROR,
  QUERY_FAILED_PREFIX,
  type ToolContext,
} from "../lib/apg.ts"
import { measureFill, parseContextPolicy, UNKNOWN_FILL } from "../lib/context_budget.ts"

// The ported V2 plugin. Importing the tool module runs
// `Plugin.define({ id, setup })` at module scope, so the registration-shape e2e
// below can assert the returned plugin object directly.
import apgQuery from "../tools/apg_query.ts"
import apgScan from "../tools/apg_scan.ts"
import apgProject from "../tools/apg_project.ts"
import apgUpgrade from "../tools/apg_upgrade.ts"
import apgBacklog from "../tools/apg_backlog.ts"
import apgBacklogComplete from "../tools/apg_backlog_complete.ts"
import apgBacklogBlock from "../tools/apg_backlog_block.ts"
import apgBacklogUnblock from "../tools/apg_backlog_unblock.ts"
import apgPlanPhases from "../tools/apg_plan_phases.ts"
import apgContext, { contextHandover, type ContextSurface } from "../tools/apg_context.ts"
// The apg.status TUI part: `Plugin.define` runs at module scope, so the returned
// `{ id, setup }` is asserted directly here. The `Plugin` namespace is
// type-only — its `Context` carries the slot-tree path type pinned below.
import tuiStatus, { buildSidebarModel } from "../plugins/apg_status/tui.tsx"
// The dependency's own test renderer: it mounts a slot's returned JSX through
// OpenTUI's headless renderer, so the sidebar's exact emitted lines can be
// pinned without a live opencode TUI.
import { createElement, insert, testRender } from "@opentui/solid"
import { RGBA } from "@opentui/core"
import type { Plugin } from "@opencode/plugin/tui"

/// A faked opencode 2.x tool-executor context — the V2 shape
/// `{ agent, sessionID, messageID, id }` (no V1 `directory`/`worktree`) — plus
/// the plugin instance's load `location` (`ctx.location`, captured at `setup`),
/// whose `directory` seeds `mainCheckoutRoot` when no project is resolved. A
/// project-bound scenario adds the resolved `worktree` (and `projectName`),
/// which is then the sole spawn anchor.
function v2Context(dir: string, overrides: Partial<ToolContext> = {}): ToolContext {
  return {
    agent: "test-agent",
    sessionID: "s1",
    messageID: "m1",
    id: "c1",
    location: { directory: dir },
    ...overrides,
  }
}

/// The candidate binary: `APG_BINARY`, else the in-repo debug build. The suite
/// e2e is only meaningful against a binary that renders repo-relative
/// identities, so a missing candidate skips rather than asserting.
function candidateBinary(): string | null {
  const env = process.env.APG_BINARY
  if (env && existsSync(env)) return env
  const repoRoot = path.resolve(import.meta.dir, "..", "..")
  const debug = path.join(repoRoot, "target", "debug", "apg")
  return existsSync(debug) ? debug : null
}

const enabled = process.env.APG_SUITE_E2E === "1"
const binary = enabled ? candidateBinary() : null

/// A scratch git repo with one Go package, committed. Returns its root.
function scratchRepo(): string {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-boundary-"))
  const repo = path.join(base, "repo")
  fs.mkdirSync(path.join(repo, "pkg"), { recursive: true })
  fs.writeFileSync(
    path.join(repo, "pkg", "a.go"),
    "package pkg\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf returns 1.\nfunc Leaf() int { return 1 }\n",
  )
  // The Go frontend loads packages through `go/packages`, which needs a module;
  // without `go.mod` the scan emits no Go nodes (mirrors every Rust e2e scratch
  // Go repo, e.g. `tests/main_e2e.rs`).
  fs.writeFileSync(path.join(repo, "go.mod"), "module scratch\n\ngo 1.21\n")
  const run = (cmd: string[]) => Bun.spawnSync({ cmd, cwd: repo, stdout: "pipe", stderr: "pipe" })
  run(["git", "init", "-q", "-b", "main"])
  run(["git", "config", "user.email", "apg@localhost"])
  run(["git", "config", "user.name", "apg"])
  run(["git", "add", "-A"])
  run(["git", "commit", "-q", "-m", "init"])
  return repo
}

/// Writes the `feature` backlog type definition `apg backlog add --kind feature`
/// resolves against — only when absent, so a later `apg init` seeding it is a
/// no-op. Called between `apg init` and the scaffold commit so the tracked tree
/// stays clean for `project start`.
function seedBacklogType(repo: string): void {
  const dir = path.join(repo, "apg", "types")
  const file = path.join(dir, "feature.md")
  if (existsSync(file)) return
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(file, "---\nmerge: true\n---\n")
}

/// One durable-spec node, written in the on-disk
/// `apg/layers/<layer>/<type>/<name>.json` shape. Every edge is recorded on
/// BOTH endpoints — the `out` half in the source's file, the matching `in`
/// half in the target's — because the branch scan's pairing check refuses an
/// unpaired edge (`layers::check_edge_pairing`, SPEC §4.1).
type SpecNode = {
  layer: string
  type: string
  name: string
  body: string
  properties?: Record<string, string>
  out?: { kind: string; target: string }[]
  in?: { kind: string; source: string }[]
}

/// Writes one `SpecNode` under `<apgRoot>/layers/<layer>/<type>/<name>.json`,
/// creating the tier dirs. The JSON carries the node-file fields verbatim and
/// an empty `properties` map on each edge half (the pairing check compares
/// them, so both halves must match).
function writeSpecNode(apgRoot: string, node: SpecNode): void {
  const { layer, type, name, body, properties = {}, out = [], in: inEdges = [] } = node
  const dir = path.join(apgRoot, "layers", layer, type)
  fs.mkdirSync(dir, { recursive: true })
  const text = JSON.stringify({
    layer,
    type,
    name,
    body,
    properties,
    out: out.map((e) => ({ kind: e.kind, target: e.target, properties: {} })),
    in: inEdges.map((e) => ({ kind: e.kind, source: e.source, properties: {} })),
  })
  fs.writeFileSync(path.join(dir, `${name}.json`), `${text}\n`)
}

/// Issues one `apg plan stamp <project> <name>` through the CLI against the SAME
/// project worktree its caller drives. The suite is TypeScript, so it cannot
/// call the Rust fixture seam `testutil::issue_plan_stamps`: the plan boundary's
/// predecessor reviews are issued by the binary under test instead.
function issueStamp(
  bin: string,
  worktree: string,
  env: typeof process.env,
  project: string,
  name: string,
  signer: string,
): void {
  const stamp = Bun.spawnSync({
    cmd: [bin, "plan", "stamp", project, name],
    cwd: worktree,
    env: { ...env, APG_CALLER_AGENT: signer },
    stdout: "pipe",
    stderr: "pipe",
  })
  if (stamp.exitCode !== 0) {
    throw new Error(`stamp ${name} failed: ${stamp.stderr.toString()}`)
  }
}

test.skipIf(!enabled || !binary)(
  "e2e: a required project resolves through the registry and rebases stored identities against its worktree",
  async () => {
    const bin = binary as string
    const previousBinary = process.env.APG_BINARY
    process.env.APG_BINARY = bin

    const repo = scratchRepo()
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-home-"))
    // Keep `apg init` hermetic: pre-create the plugin dir so it never shells
    // out to `bun install`.
    fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
      recursive: true,
    })
    const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
    const project = "suite-boundary"
    const worktreeRaw = path.join(repo, "apg", ".worktrees", project)
    try {
      const run = (args: string[], cwd: string = repo) =>
        Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
      const git = (args: string[]) =>
        Bun.spawnSync({ cmd: ["git", ...args], cwd: repo, stdout: "pipe", stderr: "pipe" })

      expect(run(["init", "."]).exitCode).toBe(0)
      seedBacklogType(repo)
      // Commit the scaffold so the recorded scan matches the checkout state.
      git(["add", "-A"])
      git(["commit", "-q", "-m", "apg init"])
      const scan = run(["scan", "."])
      if (scan.exitCode !== 0) {
        throw new Error(`scan failed: ${scan.stderr.toString()}`)
      }
      const started = run([
        "backlog",
        "add",
        project,
        "--kind",
        "feature",
        "--body",
        "claim me",
        "--state",
        "now",
      ])
      if (started.exitCode !== 0) {
        throw new Error(`backlog add failed: ${started.stderr.toString()}`)
      }
      const startedProject = run(["project", "start", project])
      if (startedProject.exitCode !== 0) {
        throw new Error(`project start failed: ${startedProject.stderr.toString()}`)
      }
      // The registry stores the canonical worktree path.
      const worktree = fs.realpathSync(worktreeRaw)

      // The caller sits in the MAIN checkout; the required project name
      // resolves through the registry to the project's own worktree.
      const context = v2Context(repo)
      expect(await resolveProjectWorktree(context, project)).toBe(worktree)

      // An unregistered name is refused by the binary, naming the registry path
      // and the registered names — never a fabricated path or a cwd fallback.
      let refusal = ""
      try {
        await resolveProjectWorktree(context, "no-such-project")
      } catch (e) {
        refusal = e instanceof Error ? e.message : String(e)
      }
      expect(refusal).toContain("not registered")
      expect(refusal).toContain("projects.db")
      expect(refusal).toContain("main")
      expect(refusal).toContain(project)
      // The refusal names the command it ran, that command's exit code and the
      // cwd the lookup ran against — the caller's context directory chain,
      // since no resolved worktree exists yet.
      const directRefusal = Bun.spawnSync({
        cmd: [bin, "project", "resolve", "no-such-project"],
        cwd: repo,
        stdout: "pipe",
        stderr: "pipe",
      })
      expect(directRefusal.exitCode).not.toBe(0)
      expect(refusal).toContain("apg project resolve no-such-project")
      expect(refusal).toContain(`failed (exit ${directRefusal.exitCode})`)
      expect(refusal).toContain(`cwd: ${repo}`)

      // A project-bound context: the caller's load location stays the MAIN
      // checkout; the resolved worktree is what every spawn runs in.
      const bound: ToolContext = { ...v2Context(repo), projectName: project, worktree }

      // The fs-scope frame is the MAIN checkout, decoded from the resolved
      // worktree alone.
      expect((await mainCheckoutRoot(bound))?.root).toBe(fs.realpathSync(repo))
      expect((await mainCheckoutRoot(bound))?.project).toBe(project)

      const query = "MATCH (f:File) RETURN f.fqn ORDER BY f.fqn"
      // RAW `apg query` is the graph view: the stored repo-relative form.
      const raw = await runCypher(bound, query)
      expect(raw).toContain("pkg/a.go")
      expect(raw).not.toContain(worktree)

      // A curated tool rebases the File-fqn column: the stored identity resolves
      // to an absolute path under the RESOLVED WORKTREE, not the caller's cwd.
      const rebased = await runCypher(bound, query, { rebaseColumns: [0] })
      const rows = csvToRows(rebased)
      const resolved = rows
        .slice(1)
        .map((r) => r[0])
        .find((v) => v.endsWith(path.join("pkg", "a.go")))
      expect(resolved).toBe(path.join(worktree, "pkg", "a.go"))
      expect(existsSync(resolved as string)).toBe(true)
      expect(resolveProjectPath(worktree, resolved as string)).toBe("pkg/a.go")
      // The caller's own checkout has no such absolute path: the rebase is
      // anchored on the resolved worktree, never on `context.location`.
      expect(resolved).not.toBe(path.join(repo, "pkg", "a.go"))

      // `runInProject` runs in the resolved worktree with the caller's project
      // environment set, leaving the caller's own cwd untouched.
      const cwdBefore = process.cwd()
      expect(await runInProject(bound, ["project", "resolve", project])).toBe(worktree)
      expect(process.cwd()).toBe(cwdBefore)

      // An INDUCED non-zero exit names the root/worktree the command actually
      // ran against, alongside the command, its exit code and its stderr — so
      // an operator reading a suite error knows which checkout produced it.
      const cliFailure = await runCli(bound, ["definitely-not-a-subcommand"])
      expect(typeof cliFailure).toBe("string")
      expect(cliFailure).toContain("definitely-not-a-subcommand")
      expect(cliFailure).toContain("failed (exit ")
      expect(cliFailure).toContain(`root: ${worktree}`)
      expect(cliFailure).toContain("unknown subcommand")

      const projectFailure = await runInProject(bound, ["definitely-not-a-subcommand"])
      expect(typeof projectFailure).toBe("string")
      expect(projectFailure).toContain("definitely-not-a-subcommand")
      expect(projectFailure).toContain("failed (exit ")
      expect(projectFailure).toContain(`worktree: ${worktree}`)
      expect(projectFailure).toContain("unknown subcommand")

      // An invalid Cypher still returns the QUERY_FAILED_PREFIX payload, with
      // the resolved worktree appended after it.
      const queryFailure = await runCypher(bound, "MATCH (")
      expect(queryFailure.startsWith(QUERY_FAILED_PREFIX)).toBe(true)
      expect(queryFailure).toContain(worktree)

      // `apg_find_symbol`'s kind-aware boundary: its one query returns a File
      // row whose identity is the `n.fqn` cell (column 1) and File nodes carry
      // no `path`, so `findSymbolRebaseColumns` resolves that fqn cell to an
      // absolute path under the resolved worktree.
      const toolQuery =
        "MATCH (n) WHERE n.fqn CONTAINS 'a.go' AND labels(n) = 'File' " +
        "RETURN labels(n) as kind, n.fqn, n.path, n.start_line, n.end_line"
      const toolRows = csvToRows(
        await runCypher(bound, toolQuery, { rebaseColumns: findSymbolRebaseColumns }),
      )
      const fileRow = toolRows.slice(1).find((r) => r[0] === "File")
      expect(fileRow).toBeDefined()
      expect((fileRow as string[])[1]).toBe(path.join(worktree, "pkg", "a.go"))
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
      fs.rmSync(home, { recursive: true, force: true })
    }
  },
)

// `apg_project`'s `start` is a main-checkout operation whose registry row is
// owned by the session `runCli` puts on its child env. The DISCRIMINATION PIN:
// this process starts with NO `APG_CALLER_SESSION` (deleted below, restored in
// finally), so no inherited `s1` can own the row — without runCli's own
// injection the row stays ownerless and the project-bound call below is
// refused. The POSITIVE half proves the opposite: the same session then makes a
// bound call with no claim round-trip. The NEGATIVE half, after the positive,
// rebuilds the live rows ownerless (`apg project reconstruct`) and the SAME
// bound call is refused with the binary's claim-required message. Real I/O
// (scratch /tmp repo, a real scan, a project worktree and registry), so opt-in
// suite e2e against a candidate binary
// (`global.constraint.no-real-project-test`).
test.skipIf(!enabled || !binary)(
  "e2e: apg_project start records runCli's injected caller session as the registry owner",
  async () => {
    const bin = binary as string
    const previousBinary = process.env.APG_BINARY
    const previousSession = process.env.APG_CALLER_SESSION
    process.env.APG_BINARY = bin
    // Discrimination pin: no ambient session may own the registry row — only
    // the env `runCli` injects on the start child may.
    delete process.env.APG_CALLER_SESSION

    const repo = scratchRepo()
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-project-home-"))
    // Keep `apg init` hermetic: pre-create the plugin dir so it never shells
    // out to `bun install`.
    fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
      recursive: true,
    })
    const env = { ...process.env, HOME: home }
    const project = "suite-root-plumbing"
    try {
      const run = (args: string[], cwd: string = repo) =>
        Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
      const git = (args: string[]) =>
        Bun.spawnSync({ cmd: ["git", ...args], cwd: repo, stdout: "pipe", stderr: "pipe" })

      expect(run(["init", "."]).exitCode).toBe(0)
      seedBacklogType(repo)
      // Commit the scaffold so the recorded scan matches the checkout state and
      // `project start`'s clean-default gate passes.
      git(["add", "-A"])
      git(["commit", "-q", "-m", "apg init"])
      const scan = run(["scan", "."])
      if (scan.exitCode !== 0) throw new Error(`scan failed: ${scan.stderr.toString()}`)
      // `apg project start <name>` claims the backlog item whose id is the
      // positional name, so seed that item in `now` before the start. In local
      // mode the queue is gitignored, so this never dirties the tracked tree.
      const seeded = run([
        "backlog",
        "add",
        project,
        "--kind",
        "feature",
        "--body",
        "claim me",
        "--state",
        "now",
      ])
      if (seeded.exitCode !== 0) throw new Error(`backlog add failed: ${seeded.stderr.toString()}`)

      // A faked plugin context: capture the tool added through `editor.add`.
      type AddedTool = {
        name?: string
        execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
      }
      const added: AddedTool[] = []
      const editor = { add: (tool: AddedTool) => added.push(tool) }
      await apgProject.setup({
        location: { directory: repo },
        permission: { assert: async () => {} },
        tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
      } as never)
      expect(added).toHaveLength(1)
      expect(added[0].name).toBe("apg_project")

      // The tool's `start` action runs from the main checkout and spawns through
      // `runCli`, whose child env names the caller session — the ONLY owner
      // source on this spawn (the ambient variable was deleted above).
      const started = await added[0].execute!({ project, action: "start" }, v2Context(repo))
      expect(started.content).toContain(`Project \`${project}\` started at`)
      expect(started.content).not.toContain("refused")

      const worktree = fs.realpathSync(path.join(repo, "apg", ".worktrees", project))
      const bound: ToolContext = {
        ...v2Context(repo, { sessionID: "s1" }),
        projectName: project,
        worktree,
      }

      // POSITIVE: the row is owned by `s1`, so the same session's project-bound
      // query succeeds — no claim round-trip. Without runCli's injection the row
      // would be ownerless and this would already be the claim-required
      // refusal.
      const owned = await runInProject(bound, ["query", "MATCH (n) RETURN count(*)"])
      expect(owned).not.toContain("failed (exit")
      expect(owned).not.toContain("registered with no owner")
      expect(owned).not.toContain("apg project claim")
      const ownedLines = owned.split("\n").filter((line) => line.length > 0)
      expect(ownedLines.length).toBeGreaterThanOrEqual(2)
      expect(Number(ownedLines[1])).toBeGreaterThan(0)

      // NEGATIVE (after the positive): reconstruct rebuilds every live row with
      // no owner, so the SAME session's bound call is refused with the binary's
      // claim-required message — the no-claim claim is demonstrable.
      const rebuilt = run(["project", "reconstruct"])
      if (rebuilt.exitCode !== 0) {
        throw new Error(`project reconstruct failed: ${rebuilt.stderr.toString()}`)
      }
      const refused = await runInProject(bound, ["query", "MATCH (n) RETURN count(*)"])
      expect(refused).toContain(`project \`${project}\``)
      expect(refused).toContain("registered with no owner")
      expect(refused).toContain("until it is claimed")
      expect(refused).toContain(`Fix: take ownership with \`apg project claim ${project}\``)

      // Free the single-active `doing` slot before the second `start` below
      // claims `suite-claim`: `project start` refuses while another item is
      // `doing.active`. Blocking keeps the claim and worktree, and in local
      // mode writes only the gitignored item file.
      const blocked = run([
        "backlog",
        "block",
        project,
        "--reason",
        "free the single-active slot for the suite-claim start",
      ])
      if (blocked.exitCode !== 0) {
        throw new Error(`backlog block failed: ${blocked.stderr.toString()}`)
      }

      // The same `start` action claims the positional backlog item: the
      // project name IS the item id, so start forwards it with no `--claim`
      // pair. Pre-create the item in the main checkout's queue (local mode:
      // gitignored, so it never dirties the tracked tree) and start a SECOND
      // project through the tool — the start above, with its own seeded item,
      // already proves that path succeeds. The positional claim must move the
      // item to `doing` with NO stored project link (the id is the project
      // name) and write no `bucket:` line.
      const claimProject = "suite-claim"
      const addedItem = run([
        "backlog",
        "add",
        claimProject,
        "--kind",
        "feature",
        "--body",
        "claim me",
        "--state",
        "next",
      ])
      if (addedItem.exitCode !== 0) {
        throw new Error(`backlog add failed: ${addedItem.stderr.toString()}`)
      }
      const itemPath = path.join(repo, "apg", "backlog", `${claimProject}.md`)
      expect(fs.readFileSync(itemPath, "utf8")).toContain("state: next")

      const claimed = await added[0].execute!(
        { project: claimProject, action: "start" },
        v2Context(repo),
      )
      expect(claimed.content).toContain(`Project \`${claimProject}\` started at`)
      expect(claimed.content).not.toContain("refused")

      const claimedItem = fs.readFileSync(itemPath, "utf8")
      expect(claimedItem).toContain("state: doing")
      expect(claimedItem).not.toContain("project:")
      expect(claimedItem).not.toContain("bucket:")
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      if (previousSession === undefined) delete process.env.APG_CALLER_SESSION
      else process.env.APG_CALLER_SESSION = previousSession
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
      fs.rmSync(home, { recursive: true, force: true })
    }
  },
  60000,
)

// `apg_project`'s `sync` is a main-checkout operation: it rebases a BEHIND
// project branch onto the default branch inside the project's worktree, then
// re-scans and re-verifies the branch graph, and a branch already current is a
// no-op that moves no ref. The default branch is read only as the rebase target
// and is never moved. Real I/O (scratch /tmp repo, real scans, a project
// worktree + registry), so opt-in suite e2e against a candidate binary
// (`global.constraint.no-real-project-test`).
test.skipIf(!enabled || !binary)(
  "e2e: apg_project sync rebases a behind branch onto the default and no-ops when current",
  async () => {
    const bin = binary as string
    const previousBinary = process.env.APG_BINARY
    process.env.APG_BINARY = bin

    const repo = scratchRepo()
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-sync-home-"))
    // Keep `apg init` hermetic: pre-create the plugin dir so it never shells
    // out to `bun install`.
    fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
      recursive: true,
    })
    const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
    const project = "suite-sync"
    try {
      const run = (args: string[], cwd: string = repo) =>
        Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
      const git = (args: string[], cwd: string = repo) => {
        const out = Bun.spawnSync({ cmd: ["git", ...args], cwd, stdout: "pipe", stderr: "pipe" })
        if (out.exitCode !== 0) {
          throw new Error(`git ${args.join(" ")} failed: ${out.stderr.toString()}`)
        }
        return out.stdout.toString().trim()
      }
      const headSha = (cwd: string) => git(["rev-parse", "HEAD"], cwd)

      expect(run(["init", "."]).exitCode).toBe(0)
      // `plan task add` resolves `--assigned-to` against the branch graph's Agent
      // roster, which `project start` copies from MAIN's scan — so the agent must
      // be in the scaffold commit the initial scan (and branch) carries.
      fs.mkdirSync(path.join(repo, ".opencode", "agents"), { recursive: true })
      fs.writeFileSync(
        path.join(repo, ".opencode", "agents", "sync-implementer.md"),
        "---\ndescription: the sync e2e implementer\n---\n\n# Sync implementer\n",
      )
      seedBacklogType(repo)
      // Commit the scaffold so the recorded scan matches the checkout state and
      // `project start`'s clean-default gate passes.
      git(["add", "-A"])
      git(["commit", "-q", "-m", "apg init"])
      const scan = run(["scan", "."])
      if (scan.exitCode !== 0) throw new Error(`scan failed: ${scan.stderr.toString()}`)

      // A faked plugin context: capture the tool added through `editor.add`.
      type AddedTool = {
        name?: string
        execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
      }
      const added: AddedTool[] = []
      const editor = { add: (tool: AddedTool) => added.push(tool) }
      await apgProject.setup({
        location: { directory: repo },
        permission: { assert: async () => {} },
        tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
      } as never)
      expect(added).toHaveLength(1)
      expect(added[0].name).toBe("apg_project")

      const seeded = run([
        "backlog",
        "add",
        project,
        "--kind",
        "feature",
        "--body",
        "claim me",
        "--state",
        "now",
      ])
      if (seeded.exitCode !== 0) throw new Error(`backlog add failed: ${seeded.stderr.toString()}`)
      const started = await added[0].execute!({ project, action: "start" }, v2Context(repo))
      expect(started.content).toContain(`Project \`${project}\` started at`)
      const worktree = fs.realpathSync(path.join(repo, "apg", ".worktrees", project))

      // A durable spec delta on the branch: a cardinality-valid spine under
      // `apg/layers/` committed on the branch (so the rebase replays it and the
      // post-rebase re-verify sees `sync-req` as a changed requirement in the
      // merge-base delta). The whole model must lint clean: `sync-req` is
      // driven by the sync service and rooted in the sync user, the leaf group
      // holds the service, and the component realises the service and holds the
      // role. NO node carries an `implemented-by` claim, so the change-set
      // coverage stays empty (the component with no claim is a warning only).
      const requirement = "sync-req"
      const apgRoot = path.join(worktree, "apg")
      writeSpecNode(apgRoot, {
        layer: "requirements",
        type: "user",
        name: "sync-user",
        body: "The user who starts a project sync from the main checkout.",
        out: [{ kind: "requires", target: "requirements.requirement.sync-req" }],
      })
      writeSpecNode(apgRoot, {
        layer: "requirements",
        type: "requirement",
        name: requirement,
        body: "A project sync brings the branch current with the default branch.",
        in: [
          { kind: "requires", source: "requirements.user.sync-user" },
          { kind: "driven-by", source: "domain.service.sync-svc" },
        ],
      })
      writeSpecNode(apgRoot, {
        layer: "domain",
        type: "service",
        name: "sync-svc",
        body: "The sync service brings a project branch current with the default branch.",
        out: [{ kind: "driven-by", target: "requirements.requirement.sync-req" }],
        in: [
          { kind: "contains", source: "domain.group.sync-grp" },
          { kind: "realises", source: "solution.component.sync-cmp" },
        ],
      })
      writeSpecNode(apgRoot, {
        layer: "domain",
        type: "group",
        name: "sync-grp",
        body: "The sync group holds the sync service.",
        properties: { attribute: "core" },
        out: [{ kind: "contains", target: "domain.service.sync-svc" }],
      })
      writeSpecNode(apgRoot, {
        layer: "solution",
        type: "component",
        name: "sync-cmp",
        body: "The sync component realises the sync service.",
        out: [
          { kind: "realises", target: "domain.service.sync-svc" },
          { kind: "is-role", target: "solution.role.sync-role" },
        ],
      })
      writeSpecNode(apgRoot, {
        layer: "solution",
        type: "role",
        name: "sync-role",
        body: "The sync role marks the responsibility of the sync component.",
        properties: { "applies-to": "component" },
        in: [{ kind: "is-role", source: "solution.component.sync-cmp" }],
      })
      // The verify gate's `review:global` stamp is required whenever the
      // branch's `apg/layers/global/**` delta is non-empty — and the merge-base
      // here carries no durable spec at all, so the global-delta fail-safe counts
      // the base as touched. `apg plan stamp` refuses a name whose own artifact
      // layer is empty (`relevant_set::artifact_exists` reads `apg/layers/<layer>/`),
      // so a durable global constraint must exist too.
      writeSpecNode(apgRoot, {
        layer: "global",
        type: "constraint",
        name: "sync-law",
        body: "A project sync brings the branch current with the default branch without moving the default branch.",
      })
      git(["add", "-A"], worktree)
      git(["commit", "-q", "-m", "add requirement spine"], worktree)

      // `project start` seeded the branch graph at the pre-requirement HEAD, so
      // the committed requirement leaves it stale and the mutating `plan phase add`
      // below refuses a stale graph. Re-scan the worktree so the branch graph is
      // fresh at the requirement commit. The scan writes only the gitignored
      // `apg/.trans/`, so the requirement stays a branch-only commit (still in
      // the branch-vs-main delta the post-rebase re-verify must cover).
      const rescan = run(["scan", "."], worktree)
      if (rescan.exitCode !== 0) throw new Error(`rescan failed: ${rescan.stderr.toString()}`)

      // The coherence gate `sync` re-runs after a rebase needs a plan; author a
      // minimal single-phase one inside the worktree (transient `.trans`, never
      // committed). The phase-add boundary demands a current `review:solution`,
      // plus `review:global` here because this fixture's merge-base carries no
      // parseable `apg/layers/**`, so `global_delta_touched` is fail-safe true.
      issueStamp(bin, worktree, env, project, "review:solution", "solution-reviewer")
      issueStamp(bin, worktree, env, project, "review:global", "constraints-reviewer")
      const phase = run(
        [
          "plan",
          "phase",
          "add",
          project,
          "1",
          "--title",
          "Sync",
          "--deliverable",
          "the synced change-set",
        ],
        worktree,
      )
      if (phase.exitCode !== 0) throw new Error(`plan phase add failed: ${phase.stderr.toString()}`)

      // The add landed `phase-1.jsonl`, so `review:plan-skeleton` now covers it;
      // the first task into the still-empty phase is gated on that name. The
      // task is a target-less activity, and it gives phase 1 the task phase 5's
      // `review:plan-phase-1` arm requires.
      issueStamp(bin, worktree, env, project, "review:plan-skeleton", "plan-review")
      const firstTask = run(
        [
          "plan",
          "task",
          "add",
          project,
          "1",
          "1",
          "--title",
          "the sync fixture task",
          "--assigned-to",
          "agent.sync-implementer",
          "--implements",
          "solution.component.sync-cmp",
        ],
        worktree,
      )
      if (firstTask.exitCode !== 0) {
        throw new Error(`plan task add failed: ${firstTask.stderr.toString()}`)
      }

      // `project sync`'s post-rebase re-verify (`src/project_cmd/sync.rs` calls
      // `plan_verify_at` once the rebase moves the branch) runs the same stamp
      // gate as `apg plan verify`, so every aggregate required name for this
      // phase state must be issued in the worktree before the sync. The signer
      // per name is fixed by the grant table (`src/artifacts/stamp/grant.rs`):
      // each tier reviewer signs its own `lint:`/`review:` pair, the constraints
      // reviewer signs `review:global`, and `plan-review` signs the plan bounds
      // in the order their arms demand: `review:plan-holistic` refuses while
      // phase 1 is unlatched without a current `review:plan-phase-1`, so the
      // per-phase review is issued first.
      const requiredStamps: [string, string][] = [
        ["lint:requirements", "requirements-reviewer"],
        ["review:requirements", "requirements-reviewer"],
        ["lint:domain", "domain-reviewer"],
        ["review:domain", "domain-reviewer"],
        ["lint:solution", "solution-reviewer"],
        ["review:solution", "solution-reviewer"],
        ["review:global", "constraints-reviewer"],
        ["review:plan-skeleton", "plan-review"],
        ["review:plan-phase-1", "plan-review"],
        ["review:plan-holistic", "plan-review"],
      ]
      for (const [name, signer] of requiredStamps) {
        const stamp = Bun.spawnSync({
          cmd: [bin, "plan", "stamp", project, name],
          cwd: worktree,
          env: { ...env, APG_CALLER_AGENT: signer },
          stdout: "pipe",
          stderr: "pipe",
        })
        if (stamp.exitCode !== 0) {
          throw new Error(`stamp ${name} failed: ${stamp.stderr.toString()}`)
        }
      }

      // The branch gains a commit the default lacks, and the default then gains
      // one the branch lacks — a genuine behind-and-ahead rebase, not a
      // fast-forward.
      fs.writeFileSync(path.join(worktree, "branch-only.txt"), "branch\n")
      git(["add", "branch-only.txt"], worktree)
      git(["commit", "-q", "-m", "branch work"], worktree)
      const branchBefore = headSha(worktree)

      fs.writeFileSync(path.join(repo, "main-only.txt"), "main\n")
      git(["add", "main-only.txt"])
      git(["commit", "-q", "-m", "advance main"])
      const mainTip = headSha(repo)
      expect(mainTip).not.toBe(branchBefore)
      // The branch is behind: the default tip is not yet an ancestor.
      expect(git(["merge-base", "HEAD", mainTip], worktree)).not.toBe(mainTip)

      // sync via the TOOL: the CLI runs `apg project sync <project>` from main.
      const synced = await added[0].execute!({ project, action: "sync" }, v2Context(repo))
      expect(synced.content).toContain(`Project \`${project}\` synced with the default branch.`)
      expect(synced.content).not.toContain("refused")

      // The branch head moved (its own commit replayed onto the default tip):
      // it is no longer the default tip, but it now contains it, and both sides'
      // work is present in the worktree.
      const branchAfter = headSha(worktree)
      expect(branchAfter).not.toBe(branchBefore)
      expect(branchAfter).not.toBe(mainTip)
      expect(git(["merge-base", "HEAD", mainTip], worktree)).toBe(mainTip)
      expect(existsSync(path.join(worktree, "branch-only.txt"))).toBe(true)
      expect(existsSync(path.join(worktree, "main-only.txt"))).toBe(true)
      // The default branch was a read-only target: it did not move.
      expect(headSha(repo)).toBe(mainTip)

      // A CURRENT branch is a no-op: re-running sync moves no ref.
      const noop = await added[0].execute!({ project, action: "sync" }, v2Context(repo))
      expect(noop.content).toContain(`Project \`${project}\` is already current with the default branch.`)
      expect(noop.content).not.toContain("refused")
      expect(headSha(worktree)).toBe(branchAfter)
      expect(headSha(repo)).toBe(mainTip)
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
      fs.rmSync(home, { recursive: true, force: true })
    }
  },
  120000,
)

// The V2 fs-scope gate. The V1 frontmatter-glob parser (`agentFsGlobs` /
// `editAllowGlobs`) is retired, so the fs tools (`apg_rm`/`apg_mv`/`apg_cp`) no
// longer re-derive an acting agent's edit grants here. They assert their
// resolved target path(s) through opencode 2.x's OWN permission engine —
// `ctx.permission.assert({ ..., action: "edit", resources })` — via the shared
// `fsScopeDecision`, and `throw new Error(reason)` when it refuses. The tool
// modules import `@opencode/plugin` (the V2 plugin dependency this suite
// installs); these scenarios stay plugin-free and drive the SAME sequence with
// a STUBBED `permission.assert` (a fake modelling opencode's resolve=allow /
// reject=deny) plus the real fs op gated on `decision.allowed`, against scratch
// /tmp git repos (no live opencode 2.x;
// `global.constraint.no-real-project-test`).

/// A scratch git repo with a `src/` tree and an out-of-scope `outside.txt`,
/// committed. Returns its root.
function scratchFsRepo(): string {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-fsscope-"))
  const repo = path.join(base, "repo")
  fs.mkdirSync(path.join(repo, "src"), { recursive: true })
  fs.writeFileSync(path.join(repo, "src", "a.rs"), "fn a() {}\n")
  fs.writeFileSync(path.join(repo, "src", "b.rs"), "fn b() {}\n")
  fs.writeFileSync(path.join(repo, "outside.txt"), "outside\n")
  const run = (cmd: string[]) => Bun.spawnSync({ cmd, cwd: repo, stdout: "pipe", stderr: "pipe" })
  run(["git", "init", "-q", "-b", "main"])
  run(["git", "config", "user.email", "apg@localhost"])
  run(["git", "config", "user.name", "apg"])
  run(["git", "add", "-A"])
  run(["git", "commit", "-q", "-m", "init"])
  return repo
}

/// A scratch main checkout carrying a REAL linked git worktree at
/// `<repo>/apg/.worktrees/demo` — the documented layout `mainCheckoutRoot`
/// decodes first, so the frame root is the main checkout while the directory
/// being processed is the worktree — plus a denied DESTINATION inside the main
/// checkout (never created: it is a destination) and a path genuinely outside
/// the checkout. Every path is returned raw AND canonical: macOS `os.tmpdir()`
/// sits behind the `/var` → `/private/var` symlink, so the frame root the
/// resolver returns is the `realpathSync` spelling, never the `mkdtemp` string.
/// Callers clean up `path.dirname(repo)` in `finally`, like `scratchFsRepo`.
function scratchWorktreeFsRepo(): {
  repo: string
  repoReal: string
  worktree: string
  worktreeReal: string
  file: string
  fileReal: string
  deniedDestination: string
  deniedDestinationReal: string
  outside: string
  outsideReal: string
} {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-worktree-"))
  const repo = path.join(base, "repo")
  const worktree = path.join(repo, "apg", ".worktrees", "demo")
  fs.mkdirSync(path.join(repo, "src"), { recursive: true })
  fs.writeFileSync(path.join(repo, "src", "a.rs"), "fn a() {}\n")
  fs.writeFileSync(path.join(repo, "src", "b.rs"), "fn b() {}\n")

  // A silently broken worktree would make the worktree scenarios assert nothing,
  // so every git step is checked and a failure rethrows the captured stderr.
  const git = (cmd: string[], cwd: string) => {
    const out = Bun.spawnSync({ cmd: ["git", ...cmd], cwd, stdout: "pipe", stderr: "pipe" })
    if (out.exitCode !== 0) {
      throw new Error(`git ${cmd.join(" ")} failed: ${out.stderr.toString()}`)
    }
  }
  git(["init", "-q", "-b", "main"], repo)
  git(["config", "user.email", "apg@localhost"], repo)
  git(["config", "user.name", "apg"], repo)
  git(["add", "-A"], repo)
  git(["commit", "-q", "-m", "init"], repo)
  fs.mkdirSync(path.join(repo, "apg", ".worktrees"), { recursive: true })
  git(["worktree", "add", "-b", "demo", worktree, "HEAD"], repo)

  const file = path.join(worktree, "scratch.txt")
  fs.writeFileSync(file, "scratch\n")
  const outside = path.join(base, "outside.txt")
  fs.writeFileSync(outside, "outside\n")
  const deniedDestination = path.join(repo, "denied", "scratch-moved.txt")

  const repoReal = fs.realpathSync(repo)
  return {
    repo,
    repoReal,
    worktree,
    worktreeReal: fs.realpathSync(worktree),
    file,
    fileReal: fs.realpathSync(file),
    deniedDestination,
    // Nothing exists yet below `<repo>`, so the deepest EXISTING ancestor
    // (`repoReal`) carries the canonical prefix and the destination tail is
    // re-appended lexically — the rule `canonicalPath` applies to a non-existent
    // destination.
    deniedDestinationReal: path.join(repoReal, "denied", path.basename(deniedDestination)),
    outside,
    outsideReal: fs.realpathSync(outside),
  }
}

/** A stubbed `ctx.permission` modelling opencode's `edit` decision: `assert`
 *  resolves (allow) unless the single call's `resources` include one of
 *  `denied`, in which case it throws a denial naming that path. `calls` records
 *  each args object, so a test pins the ONE-call / both-endpoints contract. */
function stubPermission(denied: readonly string[] = []): {
  permission: { assert: (args: unknown) => Promise<void> }
  calls: unknown[]
} {
  const calls: unknown[] = []
  const permission = {
    assert: async (args: unknown): Promise<void> => {
      calls.push(args)
      const { resources } = args as { resources: readonly string[] }
      const hit = resources.find((r) => denied.includes(r))
      if (hit !== undefined) {
        throw new Error(`path is not within the acting agent's granted globs: ${hit}`)
      }
    },
  }
  return { permission, calls }
}

test.skipIf(!enabled)(
  "e2e: fsScopeDecision fail-closes with no permission surface — the gated unlink never runs",
  async () => {
    const repo = scratchFsRepo()
    try {
      const target = path.join(repo, "src", "a.rs")
      const decision = await fsScopeDecision(undefined, v2Context(repo), [target], [target])
      expect(decision.allowed).toBe(false)
      expect(decision.reason).toContain("opencode permission surface unavailable")
      if (decision.allowed) fs.unlinkSync(target)
      expect(existsSync(target)).toBe(true)
    } finally {
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    }
  },
)

test.skipIf(!enabled)(
  "e2e: fsScopeDecision gates a real unlink — allow-on-resolve removes, deny-on-throw refuses",
  async () => {
    // macOS `os.tmpdir()` sits behind the `/var` → `/private/var` symlink, and
    // the decision's frame root is the canonical spelling: every path the case
    // asserts is derived from the canonical repo, never the raw `mkdtemp` string.
    const repo = fs.realpathSync(scratchFsRepo())
    try {
      // allow: `assert` resolves, so the real op mutates the tree.
      const allowedFile = path.join(repo, "src", "a.rs")
      const allow = await fsScopeDecision(
        stubPermission().permission,
        v2Context(repo),
        [allowedFile],
        [allowedFile],
      )
      expect(allow.allowed).toBe(true)
      expect(allow.reason).toBe(null)
      if (allow.allowed) fs.unlinkSync(allowedFile)
      expect(existsSync(allowedFile)).toBe(false)

      // deny: `assert` throws, so the decision carries the reason and the gated
      // op never runs — the tree is untouched. The stub keys on the
      // MAIN-ANCHORED resource the decision asserts (`outside.txt`), never the
      // absolute path: `stubPermission`'s exact-membership check compares
      // verbatim, so an absolute key would silently ALLOW.
      const deniedFile = path.join(repo, "outside.txt")
      const denyStub = stubPermission(["outside.txt"])
      const deny = await fsScopeDecision(
        denyStub.permission,
        v2Context(repo),
        [deniedFile],
        [deniedFile],
      )
      expect(deny.allowed).toBe(false)
      expect(deny.reason).toContain("granted globs")
      expect((denyStub.calls[0] as { resources: readonly string[] }).resources).toEqual([
        "outside.txt",
      ])
      if (deny.allowed) fs.unlinkSync(deniedFile)
      expect(existsSync(deniedFile)).toBe(true)
    } finally {
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    }
  },
)

test.skipIf(!enabled)(
  "e2e: apg_mv asserts BOTH endpoints in ONE call — a denied source or destination refuses the move",
  async () => {
    // Canonical frame spelling: every asserted value below is BARE
    // main-relative, derived from the root the decision resolves.
    const repo = fs.realpathSync(scratchFsRepo())
    try {
      // Both endpoints allowed: ONE assert call carries BOTH resolved paths, and
      // the gated rename runs.
      const from = path.join(repo, "src", "a.rs")
      const to = path.join(repo, "src", "a-moved.rs")
      const allowStub = stubPermission()
      const allow = await fsScopeDecision(
        allowStub.permission,
        v2Context(repo),
        [from, to],
        [from, to],
      )
      expect(allow.allowed).toBe(true)
      expect(allowStub.calls).toHaveLength(1)
      expect((allowStub.calls[0] as { resources: readonly string[] }).resources).toEqual([
        "src/a.rs",
        "src/a-moved.rs",
      ])
      if (allow.allowed) fs.renameSync(from, to)
      expect(existsSync(to)).toBe(true)
      expect(existsSync(from)).toBe(false)

      // A denied DESTINATION refuses the whole move: the source is allowed, but
      // the SAME single call carries the denied destination, so nothing moves.
      // Both the deny key and the reason pin use the anchored spelling.
      const deniedTo = path.join(repo, "outside-moved.rs")
      const dstStub = stubPermission(["outside-moved.rs"])
      const dstDeny = await fsScopeDecision(
        dstStub.permission,
        v2Context(repo),
        [to, deniedTo],
        [to, deniedTo],
      )
      expect(dstDeny.allowed).toBe(false)
      expect(dstDeny.reason).toContain("outside-moved.rs")
      expect(dstStub.calls).toHaveLength(1)
      if (dstDeny.allowed) fs.renameSync(to, deniedTo)
      expect(existsSync(to)).toBe(true)
      expect(existsSync(deniedTo)).toBe(false)

      // A denied SOURCE is likewise refused.
      const deniedFrom = path.join(repo, "outside.txt")
      const srcDeny = await fsScopeDecision(
        stubPermission(["outside.txt"]).permission,
        v2Context(repo),
        [deniedFrom, to],
        [deniedFrom, to],
      )
      expect(srcDeny.allowed).toBe(false)
      if (srcDeny.allowed) fs.renameSync(deniedFrom, to)
      expect(existsSync(deniedFrom)).toBe(true)
    } finally {
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    }
  },
)

test.skipIf(!enabled)(
  "e2e: apg_cp asserts BOTH endpoints in ONE call — a denied destination refuses the copy",
  async () => {
    const repo = fs.realpathSync(scratchFsRepo())
    try {
      const from = path.join(repo, "src", "a.rs")
      const to = path.join(repo, "src", "a-copy.rs")
      const allowStub = stubPermission()
      const allow = await fsScopeDecision(
        allowStub.permission,
        v2Context(repo),
        [from, to],
        [from, to],
      )
      expect(allow.allowed).toBe(true)
      expect(allowStub.calls).toHaveLength(1)
      if (allow.allowed) fs.cpSync(from, to, { recursive: true })
      expect(existsSync(to)).toBe(true)
      expect(existsSync(from)).toBe(true) // the source survives a copy

      // A denied destination refuses the copy: nothing is written. The stub keys
      // on the anchored destination (`outside-copy.rs`), never the absolute path.
      const deniedTo = path.join(repo, "outside-copy.rs")
      const deny = await fsScopeDecision(
        stubPermission(["outside-copy.rs"]).permission,
        v2Context(repo),
        [from, deniedTo],
        [from, deniedTo],
      )
      expect(deny.allowed).toBe(false)
      if (deny.allowed) fs.cpSync(from, deniedTo, { recursive: true })
      expect(existsSync(deniedTo)).toBe(false)
    } finally {
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    }
  },
)

// The WORKTREE frame: the acting agent's `edit` grants are written against the
// MAIN checkout (a code-writer's grants are `apg/.worktrees/*/<glob>`), while
// the directory being processed is the linked worktree. `fsScopeDecision`
// therefore resolves the frame root from `context.worktree` ALONE and asserts
// BARE main-relative resources — the form those grants match — never the
// absolute paths that would re-trigger the opening `*` deny. Every expectation
// below is derived from the fixture's canonical `realpathSync` spellings: macOS
// `os.tmpdir()` sits behind the `/var` → `/private/var` symlink, so the raw
// `mkdtemp` string is NOT the frame root.
async function worktreeScopePermission(): Promise<void> {
  const { repo, repoReal, worktree, file, fileReal, deniedDestination, deniedDestinationReal, outside, outsideReal } =
    scratchWorktreeFsRepo()
  // The bare main-relative resource the decision asserts for a canonical path.
  const anchored = (p: string) => path.relative(repoReal, p).split(path.sep).join("/")
  // The load location is deliberately NOT the worktree: the frame is anchored
  // on `context.worktree` alone, so a location that would resolve elsewhere
  // cannot change it.
  const ctx: ToolContext = { ...v2Context(os.tmpdir()), worktree }
  try {
    // The frame root is the MAIN checkout, decoded from the documented
    // `<repo>/apg/.worktrees/demo` layout the resolved worktree occupies — not
    // the worktree being processed.
    const root = await mainCheckoutRoot(ctx)
    expect(root).not.toBeNull()
    expect(root?.root).toBe(repoReal)
    expect(root?.project).toBe("demo")

    // Create-then-delete round trip through apg_rm's decision. The stub denies
    // the ABSOLUTE spelling, so an allow proves the asserted resource is the
    // bare main-relative form — and the pinned value names that form exactly.
    const rmStub = stubPermission([fileReal])
    const rm = await fsScopeDecision(rmStub.permission, ctx, [file], [file])
    expect(rm.allowed).toBe(true)
    expect(rm.reason).toBe(null)
    expect(rmStub.calls).toHaveLength(1)
    expect((rmStub.calls[0] as { resources: readonly string[] }).resources).toEqual([
      "apg/.worktrees/demo/scratch.txt",
    ])
    if (rm.allowed) fs.unlinkSync(file)
    expect(existsSync(file)).toBe(false)

    // A denied mv/cp DESTINATION refuses the whole operation: both endpoints
    // ride ONE assert call, so the call that allows the worktree source also
    // carries the denied destination (anchored) and nothing moves.
    const src = path.join(worktree, "src", "a.rs")
    const srcReal = fs.realpathSync(src)
    const dstStub = stubPermission([anchored(deniedDestinationReal)])
    const mv = await fsScopeDecision(
      dstStub.permission,
      ctx,
      [src, deniedDestination],
      [src, deniedDestination],
    )
    expect(mv.allowed).toBe(false)
    expect(dstStub.calls).toHaveLength(1)
    expect((dstStub.calls[0] as { resources: readonly string[] }).resources).toEqual([
      anchored(srcReal),
      anchored(deniedDestinationReal),
    ])
    expect(mv.reason).toContain(anchored(deniedDestinationReal))
    if (mv.allowed) fs.renameSync(src, deniedDestination)
    expect(existsSync(src)).toBe(true)
    expect(existsSync(deniedDestination)).toBe(false)

    // A path genuinely outside the main checkout has no main-relative spelling:
    // it stays ABSOLUTE (unchanged — not anchored) and is refused.
    const outsideStub = stubPermission([outsideReal])
    const external = await fsScopeDecision(
      outsideStub.permission,
      ctx,
      [outside],
      [outside],
    )
    expect(external.allowed).toBe(false)
    expect(outsideStub.calls).toHaveLength(1)
    expect((outsideStub.calls[0] as { resources: readonly string[] }).resources).toEqual([
      outsideReal,
    ])
    if (external.allowed) fs.unlinkSync(outside)
    expect(existsSync(outside)).toBe(true)
  } finally {
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: worktree fs-scope asserts bare main-relative resources — round trip, denied destination, out-of-checkout",
  worktreeScopePermission,
)

// `mainCheckoutRoot`'s fs-scope frame is anchored on `context.worktree` ALONE
// when one was resolved, falling back to the plugin load location
// (`ctx.location.directory`) otherwise. Real I/O (fs + a git subprocess), so
// opt-in suite e2e.

test.skipIf(!enabled)(
  "e2e: mainCheckoutRoot's frame is anchored on context.worktree alone",
  async () => {
    const repo = scratchRepo()
    // macOS `os.tmpdir()` sits behind the `/var` → `/private/var` symlink, so
    // the resolver returns the canonical spelling, never the raw `mkdtemp`
    // string `scratchRepo` hands back.
    const repoReal = fs.realpathSync(repo)
    try {
      const nested = path.join(repo, "pkg")
      // mainCheckoutRoot with no resolved worktree: the frame comes from
      // ctx.location.directory (canonicalised).
      expect(await mainCheckoutRoot(v2Context(repo))).toEqual({ root: repoReal, project: null })
      expect(await mainCheckoutRoot(v2Context(nested))).toEqual({ root: repoReal, project: null })
      // A resolved worktree is the sole anchor: the location cannot override it.
      expect(await mainCheckoutRoot(v2Context(os.tmpdir(), { worktree: repoReal }))).toEqual({
        root: repoReal,
        project: null,
      })
    } finally {
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    }
  },
)

// A caller with NO resolved project worktree (`context.worktree`) is refused by
// every project-bound helper with the shared MISSING_WORKTREE_ERROR signal —
// the helpers never walk up from the load location or cwd to find a database.
// The string-returning helpers (runCypher, runCli) return the refusal verbatim,
// while `runInProject` throws its own pre-existing missing-resolved-project
// refusal, which is a distinct message. Every path is a pure refusal (no spawn,
// no fs write), so the opt-in suite-e2e gate alone enables it.
test.skipIf(!enabled)(
  "e2e: a worktree-less context is refused by every project-bound helper",
  async () => {
    const context = v2Context(os.tmpdir())
    expect(context.worktree).toBeUndefined()

    expect(await runCypher(context, "MATCH (n) RETURN n")).toBe(MISSING_WORKTREE_ERROR)
    expect(await runCli(context, ["query", "MATCH (n) RETURN n"])).toBe(MISSING_WORKTREE_ERROR)

    let projectRefusal = ""
    try {
      await runInProject(context, ["project", "resolve", "main"])
    } catch (e) {
      projectRefusal = e instanceof Error ? e.message : String(e)
    }
    expect(projectRefusal).toContain("requires a resolved project")
    expect(projectRefusal).not.toBe(MISSING_WORKTREE_ERROR)
  },
)

// The ported suite tools are V2 `Plugin.define` plugins. Importing a tool
// module runs `Plugin.define({ id, setup })` at module scope; its `setup(ctx)`
// registers the tool through `ctx.tool.transform((editor) => editor.add({...}))`.
// Without a live opencode host this is pinned structurally: the plugin object
// carries the id + a setup function, a faked plugin context captures the added
// tool, and the tool's `execute` returns the `{ content }` result shape.
// `apg_query` requires a registered `project`; a project whose worktree has no
// database is refused by the binary, NAMING the project and its worktree, never
// the shared `NO_DB_ERROR` and never a fallback to another checkout's database.
test.skipIf(!enabled || !binary)(
  "e2e: a ported tool registers through Plugin.define/ctx.tool.transform(editor.add) and executes to {content}",
  async () => {
    const bin = binary as string
    const previousBinary = process.env.APG_BINARY
    process.env.APG_BINARY = bin

    // The default export IS the `Plugin.define` result (identity id + setup).
    expect(apgQuery.id).toBe("apg_query")
    expect(typeof apgQuery.setup).toBe("function")

    const repo = scratchRepo()
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-nodb-home-"))
    fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
      recursive: true,
    })
    try {
      // `apg init` registers the built-in `main` row in the registry; no scan
      // follows, so the registered project's worktree has no database.
      const env = { ...process.env, HOME: home }
      const init = Bun.spawnSync({ cmd: [bin, "init", "."], cwd: repo, env, stdout: "pipe", stderr: "pipe" })
      expect(init.exitCode).toBe(0)

      // A faked plugin context: `ctx.tool.transform` runs the editor callback and
      // captures the tool added through `editor.add`.
      type AddedTool = {
        name?: string
        description?: string
        execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
      }
      const added: AddedTool[] = []
      const editor = { add: (tool: AddedTool) => added.push(tool) }
      const pluginCtx = {
        location: { directory: repo },
        permission: { assert: async () => {} },
        tool: { transform: async (fn: (editorApi: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
      }
      await apgQuery.setup(pluginCtx as never)

      expect(added).toHaveLength(1)
      const tool = added[0]
      expect(tool.name).toBe("apg_query")
      expect(typeof tool.description).toBe("string")
      expect(typeof tool.execute).toBe("function")

      // A required registered project: `main` resolves through the registry to
      // the main checkout, whose missing database is the binary's project-named
      // refusal — not the shared NO_DB_ERROR string.
      const result = await tool.execute!(
        { query: "MATCH (n) RETURN n", project: "main" },
        v2Context(repo),
      )
      const content = result.content
      expect(content.startsWith(QUERY_FAILED_PREFIX)).toBe(true)
      expect(content).toContain("refused: project `main`")
      expect(content).toContain(fs.realpathSync(repo))
      expect(content).not.toBe(NO_DB_ERROR)
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
      fs.rmSync(home, { recursive: true, force: true })
    }
  },
)

// LIVE-SESSION durable writes. There is no session lifecycle: database access
// goes through the worktree's one lazily-started, long-lived `apg session
// serve --worktree <path>` process, which holds `apg/.trans/db.lbug` behind a
// `/tmp/apg_<root-hash>_<project-hash>_<seed>.sock` socket. A `--durable` `apg
// node` write sends one `write` request to that live session and returns only
// after its durable step lands the node file, makes exactly one commit and
// refreshes the Scan row; the socket exists while the session is live, and a
// separate `apg query` invocation attaches to that same session. Only
// `apg session serve` is accepted, so the save/start lifecycle spellings exit
// non-zero and write nothing. Real I/O (scratch /tmp git repo, a scanned
// db.lbug, git commits, a live session socket), so opt-in suite e2e against a
// candidate binary (`global.constraint.no-real-project-test`).
test.skipIf(!enabled || !binary)(
  "e2e: a durable apg node write attaches to the live session and lands its file, one commit and the projection",
  async () => {
    const bin = binary as string
    const previousBinary = process.env.APG_BINARY
    const previousHome = process.env.HOME
    process.env.APG_BINARY = bin

    const repo = scratchRepo()
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-live-session-home-"))
    // Keep `apg init` hermetic: pre-create the plugin dir so it never shells
    // out to `bun install`, and redirect HOME so nothing reads a real
    // `~/.config/opencode` (`global.constraint.no-real-project-test`).
    fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
      recursive: true,
    })
    process.env.HOME = home

    // A short idle timeout lets the live session exit after the test rather
    // than holding the deleted scratch database for the 300 s default.
    const env = { ...process.env, HOME: home, APG_SESSION_IDLE_TIMEOUT_SECS: "30" }
    const runIn = (dir: string, args: string[], extraEnv: Record<string, string> = {}) =>
      Bun.spawnSync({
        cmd: [bin, ...args],
        cwd: dir,
        env: { ...env, ...extraEnv },
        stdout: "pipe",
        stderr: "pipe",
      })
    const run = (args: string[], extraEnv: Record<string, string> = {}) => runIn(repo, args, extraEnv)
    const git = (dir: string, args: string[]) =>
      Bun.spawnSync({ cmd: ["git", ...args], cwd: dir, env, stdout: "pipe", stderr: "pipe" })
    const commitCount = (dir: string) =>
      Number(git(dir, ["rev-list", "--count", "HEAD"]).stdout.toString().trim())

    // The session socket name hashes the canonical main checkout path and the
    // project id (the registered project name) with FNV-1a 64-bit, matching
    // `rust.apg.session.socket.root_hash` / `project_hash` / `socket_prefix`.
    const fnv1a64 = (text: string) => {
      let hash = 0xcbf29ce484222325n
      for (const byte of Buffer.from(text, "utf8")) {
        hash = ((hash ^ BigInt(byte)) * 0x100000001b3n) & 0xffffffffffffffffn
      }
      return hash.toString(16).padStart(16, "0")
    }
    const project = "suite-live-session"
    const socketPrefixName = `apg_${fnv1a64(fs.realpathSync(repo))}_${fnv1a64(project)}_`
    const sessionSockets = () =>
      fs
        .readdirSync("/tmp")
        .filter((name) => name.startsWith(socketPrefixName) && name.endsWith(".sock"))

    try {
      expect(run(["init", "."]).exitCode).toBe(0)
      seedBacklogType(repo)
      // Commit the scaffold (the documented scratch flow) so the durable
      // write's own commit lands on a clean tracked tree.
      git(repo, ["add", "-A"])
      git(repo, ["commit", "-q", "-m", "apg init"])

      const scan = run(["scan", "."])
      if (scan.exitCode !== 0) throw new Error(`scan failed: ${scan.stderr.toString()}`)

      // Durable mutations are legal only inside a project worktree on the
      // project branch, so start a project from the scanned main checkout and
      // write from its worktree — the documented flow. `project start` leaves
      // the new worktree session-free: its session starts lazily on the first
      // request.
      const seeded = run([
        "backlog",
        "add",
        project,
        "--kind",
        "feature",
        "--body",
        "claim me",
        "--state",
        "now",
      ])
      if (seeded.exitCode !== 0) throw new Error(`backlog add failed: ${seeded.stderr.toString()}`)
      const startedProject = run(["project", "start", project], { APG_CALLER_SESSION: "s1" })
      if (startedProject.exitCode !== 0) {
        throw new Error(`project start failed: ${startedProject.stderr.toString()}`)
      }
      const worktree = path.join(repo, "apg", ".worktrees", project)
      const before = commitCount(worktree)
      expect(sessionSockets()).toEqual([])

      // (a) The durable write goes through the live session: `--durable`
      // returns only after the session's durable step has completed.
      const nodeFile = path.join(
        worktree,
        "apg",
        "layers",
        "global",
        "constraint",
        "session-node.json",
      )
      const added = runIn(worktree, [
        "node",
        "add",
        "global",
        "constraint",
        "session-node",
        "--body",
        "durable live-session write",
        "--durable",
      ])
      expect(added.exitCode).toBe(0)
      expect(added.stdout.toString().trim()).toBe("Added node global.constraint.session-node")

      // (b) The session's socket exists while it is live.
      const sockets = sessionSockets()
      expect(sockets).toHaveLength(1)
      expect(existsSync(path.join("/tmp", sockets[0]))).toBe(true)

      // (c) Durable: the node file exists the moment the command returns, and
      // the session's durable step made exactly one commit carrying it.
      expect(existsSync(nodeFile)).toBe(true)
      expect(commitCount(worktree)).toBe(before + 1)
      const committed = git(worktree, [
        "show",
        "--name-only",
        "--pretty=format:",
        "HEAD",
      ]).stdout.toString()
      expect(committed).toContain("apg/layers/global/constraint/session-node.json")

      // (d) The projection landed in the session's held handle: a separate
      // handle-free `apg query` invocation attaches to the same live session
      // and sees the FQN, with no `apg session save` in between.
      const query = runIn(worktree, [
        "query",
        "MATCH (n:Constraint {fqn:'global.constraint.session-node'}) RETURN n.fqn",
      ])
      expect(query.exitCode).toBe(0)
      expect(query.stdout.toString()).toContain("global.constraint.session-node")
      expect(sessionSockets()).toEqual(sockets)

      // (e) No session lifecycle exists: only `serve` is accepted, so each
      // call exits non-zero naming the serve usage, prints no save/start
      // success line, and writes nothing — no commit, clean tree, the node
      // file still in place.
      for (const sub of ["save", "start"]) {
        const session = runIn(worktree, ["session", sub])
        expect(session.exitCode).not.toBe(0)
        expect(session.stderr.toString()).toContain("usage: apg session serve --worktree")
        expect(session.stdout.toString()).not.toContain("Session saved")
        expect(session.stdout.toString()).not.toContain("Session started")
        expect(commitCount(worktree)).toBe(before + 1)
        expect(git(worktree, ["status", "--porcelain"]).stdout.toString().trim()).toBe("")
        expect(existsSync(nodeFile)).toBe(true)
      }
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      if (previousHome === undefined) delete process.env.HOME
      else process.env.HOME = previousHome
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
      fs.rmSync(home, { recursive: true, force: true })
    }
  },
  60000,
)

/** A scratch project served by an argv-recording stub binary: `project resolve`
 *  prints the resolved worktree (so the tool's project binding succeeds) and
 *  every other invocation records its argv, so `apg_scan`'s spawned scan can be
 *  inspected without a real scan — never against the apg repo
 *  (`global.constraint.no-real-project-test`). */
function scanStubTool(base: string): {
  repo: string
  worktree: string
  stub: string
  argv: () => string[]
} {
  const repo = path.join(base, "repo")
  const worktree = path.join(repo, "apg", ".worktrees", "suite-scan")
  fs.mkdirSync(path.join(repo, "apg", ".trans"), { recursive: true })
  fs.mkdirSync(worktree, { recursive: true })
  const recorded = path.join(base, "argv.txt")
  const stub = path.join(base, "stub-apg")
  fs.writeFileSync(
    stub,
    `#!/bin/sh\n` +
      `if [ "$1" = "project" ] && [ "$2" = "resolve" ]; then\n` +
      `  printf '%s\\n' '${worktree}'\n` +
      `  exit 0\n` +
      `fi\n` +
      `printf '%s\\n' "$@" > '${recorded}'\n` +
      `exit 0\n`,
    { mode: 0o755 },
  )
  const argv = () => fs.readFileSync(recorded, "utf8").split("\n").filter(Boolean)
  return { repo, worktree, stub, argv }
}

// The `apg_scan` tool's spawned argv carries `--force` when the caller asks for
// a from-scratch rebuild, and not otherwise. The required project resolves
// through the stub, and the scan runs in the RESOLVED WORKTREE — never an
// implicit workspace root.
test.skipIf(!enabled)(
  "e2e: apg_scan passes --force to the spawned scan only when force is set",
  async () => {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-scan-force-"))
    const { repo, worktree, stub, argv } = scanStubTool(base)

    type AddedTool = {
      execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
    }
    const added: AddedTool[] = []
    const editor = { add: (tool: AddedTool) => added.push(tool) }

    const previousBinary = process.env.APG_BINARY
    process.env.APG_BINARY = stub
    try {
      await apgScan.setup({
        location: { directory: repo },
        permission: { assert: async () => {} },
        tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
      } as never)
      expect(added).toHaveLength(1)
      const tool = added[0]

      // force: true -> the spawned scan carries --force.
      expect(await tool.execute!({ project: "suite-scan", force: true }, v2Context(repo))).toEqual({
        content: "Scan completed successfully.",
      })
      expect(argv()).toEqual(["scan", worktree, "--force"])

      // force omitted -> the default scan argv, with no --force.
      expect(await tool.execute!({ project: "suite-scan" }, v2Context(repo))).toEqual({
        content: "Scan completed successfully.",
      })
      expect(argv()).toEqual(["scan", worktree])
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      fs.rmSync(base, { recursive: true, force: true })
    }
  },
  15000,
)

// The `apg_scan` tool exposes `project`, `force` and `durable`; stale/removed inputs
// (`dialect`, `language`, `modules`, `excludePath`, `blacklist`) are ignored and
// never reach the spawned scan as `--std` or any removed flag. The scan CLI is
// flagless. Mirrors the stub-argv pattern above.
test.skipIf(!enabled)(
  "e2e: apg_scan ignores stale scan-flag inputs and never passes --std",
  async () => {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-scan-std-"))
    const { repo, worktree, stub, argv } = scanStubTool(base)

    type AddedTool = {
      execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
    }
    const added: AddedTool[] = []
    const editor = { add: (tool: AddedTool) => added.push(tool) }

    const previousBinary = process.env.APG_BINARY
    process.env.APG_BINARY = stub
    try {
      await apgScan.setup({
        location: { directory: repo },
        permission: { assert: async () => {} },
        tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
      } as never)
      expect(added).toHaveLength(1)
      const tool = added[0]

      // Stale inputs passed ON PURPOSE: the reduced schema ignores them, so the
      // spawned argv is the plain flagless scan and never --std or any removed
      // flag.
      expect(
        await tool.execute!(
          {
            project: "suite-scan",
            dialect: "cobol2002",
            language: "cobol",
            modules: "src",
            excludePath: "vendor/**",
            blacklist: "pkg.Old",
          },
          v2Context(repo),
        ),
      ).toEqual({
        content: "Scan completed successfully.",
      })
      expect(argv()).toEqual(["scan", worktree])

      // force still produces its single extra token, never --std.
      expect(
        await tool.execute!(
          { project: "suite-scan", force: true, dialect: "cobol2002" },
          v2Context(repo),
        ),
      ).toEqual({
        content: "Scan completed successfully.",
      })
      expect(argv()).toEqual(["scan", worktree, "--force"])
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      fs.rmSync(base, { recursive: true, force: true })
    }
  },
  15000,
)

// DELEGATED AUTHORISATION. A project's registry row is owned by the session
// that started it — the navigator. A tool call from a session the navigator
// SPAWNED must be authorised on that project: the tool derives the caller's
// session-id chain with `sessionAncestors` and exports it on the child env as
// `APG_CALLER_ANCESTORS`, and the binary's `require_owner` admits the call when
// the owner appears in that chain. A session OUTSIDE the chain is refused with
// the binary's ownership refusal. Both scenarios run through `apg_query`'s
// spawn — the real `callerEnv` → child path, never a hand-written env on the
// binary — and only against a scratch /tmp repo
// (`global.constraint.no-real-project-test`). The pair discriminates on the
// chain alone: `child` is not the owner but reaches it, `stranger` has no
// parentID, so only the admitted half can succeed.
test.skipIf(!enabled || !binary)(
  "e2e: a session delegated by the project's owning navigator is admitted, while a session outside its parentID chain is refused",
  async () => {
    const bin = binary as string
    const previousBinary = process.env.APG_BINARY
    const previousHome = process.env.HOME
    const previousSession = process.env.APG_CALLER_SESSION
    const previousAncestors = process.env.APG_CALLER_ANCESTORS
    const previousProject = process.env.APG_PROJECT
    // The ONLY caller context is what each spawn sets: nothing ambient may
    // admit either call (the owner is named explicitly on the start spawn).
    delete process.env.APG_CALLER_SESSION
    delete process.env.APG_CALLER_ANCESTORS
    delete process.env.APG_PROJECT

    const repo = scratchRepo()
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-delegation-home-"))
    // Keep `apg init` hermetic: pre-create the plugin dir so it never shells
    // out to `bun install`, and redirect HOME so no spawn reads a real
    // `~/.config/opencode` (`global.constraint.no-real-project-test`).
    fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
      recursive: true,
    })
    process.env.HOME = home
    const env = { ...process.env, HOME: home }
    const project = "suite-delegation"
    const owner = "navigator"
    try {
      const run = (args: string[], extraEnv: Record<string, string> = {}) =>
        Bun.spawnSync({
          cmd: [bin, ...args],
          cwd: repo,
          env: { ...env, ...extraEnv },
          stdout: "pipe",
          stderr: "pipe",
        })
      const git = (args: string[]) =>
        Bun.spawnSync({ cmd: ["git", ...args], cwd: repo, env, stdout: "pipe", stderr: "pipe" })

      // A recording shim in front of the candidate: it logs the literal
      // `APG_CALLER_ANCESTORS` the tool hands each `query` spawn (the env
      // `callerEnv` derives), then execs the real binary so admission/refusal
      // stays the binary's own behaviour.
      const envLog = path.join(path.dirname(repo), "caller-ancestors.log")
      const shim = path.join(path.dirname(repo), "stub-apg")
      fs.writeFileSync(
        shim,
        `#!/bin/sh\n` +
          `if [ "$1" = "query" ]; then\n` +
          `  printf '%s\\n' "\${APG_CALLER_ANCESTORS-}" >> '${envLog}'\n` +
          `fi\n` +
          `exec '${bin}' "$@"\n`,
        { mode: 0o755 },
      )
      const recordedAncestors = () =>
        existsSync(envLog)
          ? fs
              .readFileSync(envLog, "utf8")
              .split("\n")
              .filter((line) => line.length > 0)
          : []
      process.env.APG_BINARY = shim

      expect(run(["init", "."]).exitCode).toBe(0)
      seedBacklogType(repo)
      // Commit the scaffold so the recorded scan matches the checkout state and
      // `project start`'s clean-default gate passes.
      git(["add", "-A"])
      git(["commit", "-q", "-m", "apg init"])
      const scan = run(["scan", "."])
      if (scan.exitCode !== 0) throw new Error(`scan failed: ${scan.stderr.toString()}`)
      // The row is owned by the session that starts the project: the navigator.
      const seeded = run([
        "backlog",
        "add",
        project,
        "--kind",
        "feature",
        "--body",
        "claim me",
        "--state",
        "now",
      ])
      if (seeded.exitCode !== 0) throw new Error(`backlog add failed: ${seeded.stderr.toString()}`)
      const started = run(["project", "start", project], { APG_CALLER_SESSION: owner })
      if (started.exitCode !== 0) {
        throw new Error(`project start failed: ${started.stderr.toString()}`)
      }

      // The faked opencode 2.x session graph behind `sessionAncestors`:
      // `child` -> `mid` -> `navigator`, with `navigator` at the root (a lookup
      // with no parentID ends the walk). `stranger` is absent, so its chain is
      // itself alone.
      const parents: Record<string, string> = { child: "mid", mid: owner }
      type AddedTool = {
        execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
      }
      const added: AddedTool[] = []
      const editor = { add: (tool: AddedTool) => added.push(tool) }
      await apgQuery.setup({
        location: { directory: repo },
        permission: { assert: async () => {} },
        session: {
          get: async ({ sessionID }: { sessionID: string }) => {
            const parentID = parents[sessionID]
            return parentID ? { parentID } : {}
          },
        },
        tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
      } as never)
      expect(added).toHaveLength(1)
      const tool = added[0]
      const query = "MATCH (n) RETURN count(*)"

      // ADMITTED: `child` is NOT the owner, but its parentID chain reaches
      // `navigator`. The tool's spawn carries that chain as
      // `APG_CALLER_ANCESTORS` (`callerEnv`), and the binary admits the
      // project-bound query on it alone.
      const admitted = await tool.execute!({ project, query }, v2Context(repo, { sessionID: "child" }))
      expect(admitted.content.startsWith(QUERY_FAILED_PREFIX)).toBe(false)
      const rows = admitted.content.split("\n").filter((line) => line.length > 0)
      expect(rows.length).toBeGreaterThanOrEqual(2)
      expect(Number(rows[1])).toBeGreaterThan(0)
      // The child env carried exactly the derived outermost→innermost chain.
      expect(recordedAncestors()).toEqual(["navigator,mid,child"])

      // REFUSED: the SAME call from `stranger`, whose chain is itself alone,
      // is the binary's ownership refusal — so the chain (not the bare session
      // id) is what admits the delegated call.
      const refused = await tool.execute!(
        { project, query },
        v2Context(repo, { sessionID: "stranger" }),
      )
      expect(refused.content.startsWith(QUERY_FAILED_PREFIX)).toBe(true)
      expect(refused.content).toContain(`owned by session \`${owner}\``)
      expect(refused.content).toContain("parentID chain may use it")
      expect(refused.content).toContain(`apg project claim ${project}`)
      // A chain-less session's own chain is itself alone, never the owner's.
      expect(recordedAncestors()).toEqual(["navigator,mid,child", "stranger"])
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      if (previousHome === undefined) delete process.env.HOME
      else process.env.HOME = previousHome
      if (previousSession === undefined) delete process.env.APG_CALLER_SESSION
      else process.env.APG_CALLER_SESSION = previousSession
      if (previousAncestors === undefined) delete process.env.APG_CALLER_ANCESTORS
      else process.env.APG_CALLER_ANCESTORS = previousAncestors
      if (previousProject === undefined) delete process.env.APG_PROJECT
      else process.env.APG_PROJECT = previousProject
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
      fs.rmSync(home, { recursive: true, force: true })
    }
  },
  60000,
)

// CONTEXT-BUDGET HANDOVER, REAL I/O. `apg_context action=handover` is the one
// place this suite writes a durable document: `contextHandover` resolves the
// worktree, parses the `apg/config.json` `context` policy, validates the body
// against its cap, writes `<worktree>/apg/.scratch/handover-<project>-<n>.md`
// through its real `node:fs/promises` writer (the caller here omits
// `writeHandover`, so the production fallback writes), and queues exactly one
// steer compaction. The compaction-hook summary/no-op behaviour stays in the
// unit/int file (`tests/context_budget.test.ts`); this tier proves the
// worktree-rooted scratch path and the bytes on disk. Scratch /tmp fixture
// only, never a real project (`global.constraint.no-real-project-test`).
test.skipIf(!enabled)(
  "e2e: apg_context handover writes the durable scratch document under the worktree and queues one steer compaction",
  async () => {
    const fixture = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-handover-"))
    fs.mkdirSync(path.join(fixture, "apg"), { recursive: true })
    fs.writeFileSync(
      path.join(fixture, "apg", "config.json"),
      JSON.stringify({
        version: "0.0.0",
        context: {
          pauseAtPercent: 40,
          hardAtPercent: 60,
          rearmBelowPercent: 10,
          floorTokens: 4000,
          enforce: "watchdog",
          agents: ["codebase-navigator"],
          replaceMode: "handover-plus-tail",
          handover: { maxChars: 6000, scratch: true },
        },
      }),
    )

    // Only project resolution and the config read are shaped to the fixture; the
    // real filesystem write stays the production default.
    const deps = {
      resolveWorktree: async () => fixture,
      readConfig: async (worktree: string) =>
        (JSON.parse(fs.readFileSync(path.join(worktree, "apg", "config.json"), "utf8")) as { context?: unknown })
          .context,
    }

    const compactions: Array<{ sessionID: string; delivery?: "steer" | "queue" }> = []
    const surface = {
      session: {
        compact: async (input: { sessionID: string; delivery?: "steer" | "queue" }) => {
          compactions.push({ sessionID: input.sessionID, delivery: input.delivery })
        },
        context: async () => [],
        get: async () => ({}),
      },
      model: { list: async () => ({ data: [] }) },
    } as unknown as ContextSurface

    const body = [
      "## Where we are",
      "- project: proj",
      "- branch: navigator-context-budget",
      "",
      "## Staged flow position",
      "- stage: 8, phase 3, task 4",
      "",
      "## Next dispatch",
      "- agent.implementer against plan.phase-03.task-4",
    ].join("\n")

    try {
      const reply = await contextHandover(
        surface,
        v2Context(fixture),
        "proj",
        { body, nextTask: "plan.phase-03.task-4", nextAgent: "agent.implementer" },
        deps,
      )
      if ("error" in reply) throw new Error(`handover refused: ${reply.error}`)

      expect(reply.path).toBe(path.join(fixture, "apg", ".scratch", "handover-proj-1.md"))
      expect(existsSync(reply.path)).toBe(true)
      expect(fs.readFileSync(reply.path, "utf8")).toBe(body)
      expect(reply.note.length).toBeGreaterThan(0)
      expect(compactions).toEqual([{ sessionID: "s1", delivery: "steer" }])

      // A second handover lands the next ordinal; an over-cap body is refused
      // and writes and queues nothing.
      const second = await contextHandover(surface, v2Context(fixture), "proj", { body }, deps)
      if ("error" in second) throw new Error(`handover refused: ${second.error}`)
      expect(second.path).toBe(path.join(fixture, "apg", ".scratch", "handover-proj-2.md"))
      expect(fs.readFileSync(second.path, "utf8")).toBe(body)

      const refused = await contextHandover(
        surface,
        v2Context(fixture),
        "proj",
        { body: "x".repeat(6001) },
        deps,
      )
      if (!("error" in refused)) throw new Error("expected the over-cap body to be refused")
      expect(refused.error).toContain("6000-char cap")
      expect(compactions).toHaveLength(2)
      expect(fs.readdirSync(path.join(fixture, "apg", ".scratch")).sort()).toEqual([
        "handover-proj-1.md",
        "handover-proj-2.md",
      ])
    } finally {
      fs.rmSync(fixture, { recursive: true, force: true })
    }
  },
  15000,
)

// CONTEXT-BUDGET REGISTRATION, STRUCTURAL. `apg_context` is the suite plugin
// that registers session hooks: the per-step `context` hook, the `compaction`
// hook and the `experimental.idle` hard stop. The `context` hook appends the
// fixed per-band advisory line to the request's message tail on every request
// (no stored band state, so no per-band re-admission), and the
// `experimental.idle` hook queues a steered compaction at or over the hard
// threshold. Without a live opencode host the registration is pinned
// structurally: a faked plugin context records every
// `ctx.session.hook(name, cb)` beside the tool `editor.add` capture, and the
// fake session is never drained. Registering `experimental.idle` is the
// e2e-visible part of the pinned `@opencode/plugin@2.5.1` surface (a hook name
// the host must accept); the hook behaviour itself stays in the unit/int file
// (`tests/context_budget.test.ts`). No candidate binary, no live session,
// scratch /tmp fixture only (`global.constraint.no-real-project-test`).
test.skipIf(!enabled)(
  "e2e: apg_context registers the apg_context tool and the context/compaction/experimental.idle hooks",
  async () => {
    // The default export IS the `Plugin.define` result (identity id + setup).
    expect(apgContext.id).toBe("apg_context")
    expect(typeof apgContext.setup).toBe("function")

    const fixture = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-context-registration-"))
    try {
      // A faked plugin context: `ctx.tool.transform` runs the editor callback and
      // captures the added tool; `ctx.session.hook` records each registration.
      type AddedTool = {
        name?: string
        execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
      }
      const added: AddedTool[] = []
      const editor = { add: (tool: AddedTool) => added.push(tool) }
      const hooks: Array<{ name: string; cb: (...args: never[]) => unknown }> = []
      let drained = 0
      const spy = async () => {
        drained += 1
      }
      const pluginCtx = {
        location: { directory: fixture },
        permission: { assert: async () => {} },
        tool: { transform: async (fn: (editorApi: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
        session: {
          hook: async (name: string, cb: (...args: never[]) => unknown) => {
            hooks.push({ name, cb })
          },
          context: spy,
          compact: spy,
          synthetic: spy,
          interrupt: spy,
          get: spy,
        },
      }
      await apgContext.setup(pluginCtx as never)

      expect(added).toHaveLength(1)
      expect(added[0].name).toBe("apg_context")
      expect(typeof added[0].execute).toBe("function")

      expect(hooks.map((hook) => hook.name)).toEqual(["context", "compaction", "experimental.idle"])
      for (const hook of hooks) expect(typeof hook.cb).toBe("function")
      // Registration alone never drives the fake session's spies.
      expect(drained).toBe(0)
    } finally {
      fs.rmSync(fixture, { recursive: true, force: true })
    }
  },
  15000,
)

// `apg_upgrade` is a MAIN-CHECKOUT operation: it resolves the registered
// project's worktree, derives the MAIN checkout root that worktree shares its
// git dir with (`mainCheckoutRoot`), and runs `apg upgrade` THERE — never in the
// project worktree, which the binary refuses as a linked-worktree target. This
// case stages an OLDER layout on the main checkout of a scratch repo that also
// has a linked project worktree, then dispatches the real tool: the crossing's
// advice is parsed into the follow-up agents, and the binary's one upgrade
// commit lands on the MAIN checkout's branch while the project worktree's ref
// stays put. Real I/O (scratch /tmp git repo, a real scan, a project worktree +
// registry, a real `apg upgrade`), so opt-in suite e2e against a candidate
// binary (`global.constraint.no-real-project-test`).
async function upgrade_tool_resolves_main_and_returns_advice(): Promise<void> {
  const bin = binary as string
  const previousBinary = process.env.APG_BINARY
  const previousHome = process.env.HOME
  process.env.APG_BINARY = bin

  const repo = scratchRepo()
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-upgrade-home-"))
  // Keep the upgrade hermetic: a pre-created plugin dir with no manifest means
  // `ensure_plugin_installed` sees a present, version-unknown tree and never
  // shells out to `bun install`; a scratch HOME keeps every write off the real
  // `~/.config/opencode` (`global.constraint.no-real-project-test`).
  fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
    recursive: true,
  })
  process.env.HOME = home
  const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
  const project = "suite-upgrade"
  try {
    const run = (args: string[], cwd: string = repo) =>
      Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
    const git = (cwd: string, args: string[]) => {
      const out = Bun.spawnSync({ cmd: ["git", ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
      if (out.exitCode !== 0) throw new Error(`git ${args.join(" ")} failed: ${out.stderr.toString()}`)
      return out.stdout.toString().trim()
    }

    expect(run(["init", "."]).exitCode).toBe(0)
    seedBacklogType(repo)
    // Commit the scaffold so the recorded scan matches the checkout state and
    // `project start`'s clean-default gate passes.
    git(repo, ["add", "-A"])
    git(repo, ["commit", "-q", "-m", "apg init"])
    const scan = run(["scan", "."])
    if (scan.exitCode !== 0) throw new Error(`scan failed: ${scan.stderr.toString()}`)
    // A linked project worktree on its own branch: the main root must be derived
    // through the shared git dir, never read off the worktree itself.
    const seeded = run([
      "backlog",
      "add",
      project,
      "--kind",
      "feature",
      "--body",
      "claim me",
      "--state",
      "now",
    ])
    if (seeded.exitCode !== 0) throw new Error(`backlog add failed: ${seeded.stderr.toString()}`)
    const started = run(["project", "start", project])
    if (started.exitCode !== 0) throw new Error(`project start failed: ${started.stderr.toString()}`)
    const worktree = fs.realpathSync(path.join(repo, "apg", ".worktrees", project))
    const worktreeHead = git(worktree, ["rev-parse", "HEAD"])

    // An OLDER layout on the main checkout: rewrite the version init wrote and
    // commit, so the upgrade is a genuine crossing starting from a clean tree.
    // (The worktree keeps the current-version config on its own branch.)
    const configPath = path.join(repo, "apg", "config.json")
    const initial = JSON.parse(fs.readFileSync(configPath, "utf8")) as { version: string }
    const older = "0.0.1"
    expect(initial.version).not.toBe(older)
    fs.writeFileSync(configPath, JSON.stringify({ ...initial, version: older }, null, 2) + "\n")
    git(repo, ["add", "-A"])
    git(repo, ["commit", "-q", "-m", `layout at an older version (${older})`])
    const mainHeadBefore = git(repo, ["rev-parse", "HEAD"])

    // The tool's frame: from the RESOLVED WORKTREE it derives the MAIN root.
    const bound: ToolContext = { ...v2Context(repo), projectName: project, worktree }
    expect((await mainCheckoutRoot(bound))?.root).toBe(fs.realpathSync(repo))
    expect((await mainCheckoutRoot(bound))?.project).toBe(project)

    // Dispatch the real tool: `execute` resolves the project to the worktree,
    // derives the main root, and runs `apg upgrade` there.
    type AddedTool = {
      name?: string
      execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
    }
    const added: AddedTool[] = []
    const editor = { add: (tool: AddedTool) => added.push(tool) }
    await apgUpgrade.setup({
      location: { directory: repo },
      permission: { assert: async () => {} },
      tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
    } as never)
    expect(added).toHaveLength(1)
    expect(added[0].name).toBe("apg_upgrade")

    const result = await added[0].execute!({ project }, v2Context(repo))

    // The tool returned the PARSED advice, not the raw human summary: on a
    // crossing `agent-builder` is always advised, and the migration-agent only
    // when a `### Migration` section was sliced (so never asserted alone).
    expect(result.content).toContain("apg upgrade advises:")
    expect(result.content).toContain("agent-builder")
    expect(result.content).not.toContain("Upgraded apg/ from")
    expect(result.content).not.toContain("refused")
    expect(result.content).not.toContain("failed (exit")

    // MAIN-ROOT RESOLUTION: the upgrade's one commit landed on the MAIN checkout
    // (a linked-worktree target would have been refused instead), advancing its
    // config version, while the project worktree's ref did not move.
    expect(git(repo, ["rev-parse", "HEAD"])).not.toBe(mainHeadBefore)
    expect(git(repo, ["show", "-s", "--format=%s", "HEAD"])).toContain(
      "apg upgrade: advance the layout to v",
    )
    const advanced = JSON.parse(fs.readFileSync(configPath, "utf8")) as { version: string }
    expect(advanced.version).toBe(initial.version)
    expect(git(worktree, ["rev-parse", "HEAD"])).toBe(worktreeHead)
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    if (previousHome === undefined) delete process.env.HOME
    else process.env.HOME = previousHome
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    fs.rmSync(home, { recursive: true, force: true })
  }
}

test.skipIf(!enabled || !binary)(
  "e2e: apg_upgrade resolves the main checkout and returns the parsed upgrade advice",
  upgrade_tool_resolves_main_and_returns_advice,
  60000,
)

/// Mounts a sidebar slot's `render` through a reactive insert effect, the way
/// the opencode host calls it from JSX, so signal reads in the render body (the
/// accordion's open section) re-render the headless frame on a click.
function reactiveSlotNode(
  render: (args: { sessionID: string }) => never,
  sessionID = "s1",
): () => never {
  return () => {
    const box = createElement("box")
    insert(box, () => render({ sessionID }))
    return box as never
  }
}

// The slot-tree path type `@opencode/plugin/tui` publishes (`SlotMap` keyed by
// absolute, dot-separated paths). `SlotPath` itself is not re-exported from the
// package root, so it is derived from the one place the context exposes a
// slot's target: the placement key of a `SlotClaim`. A host rename of
// `sidebar.content`/`sidebar.footer` therefore fails `tsc` at these pins before
// the runtime claim assertion is ever reached.
type TuiSlotPath = Extract<Parameters<Plugin.Context["ui"]["slot"]>[0], { append: unknown }>["append"]
const sidebarContentPath: TuiSlotPath = "sidebar.content"
const sidebarFooterPath: TuiSlotPath = "sidebar.footer"

// The apg.status TUI part is a `Plugin.define({ id: "apg.status", setup })`
// object whose `setup(ctx)` claims sidebar slots through `ctx.ui.slot({ append:
// "sidebar.content", render })`. There is no live opencode TUI in a test, so
// this pins the registration structurally: a minimal mock context records every
// claim, `setup` is invoked once, and its returned cleanup clears the polling
// interval. The claimed paths are the ones the status view renders into.
async function tui_registers_the_status_plugin_and_sidebar_content_claim(): Promise<void> {
  // The default export IS the `Plugin.define` result (identity id + setup).
  expect(tuiStatus.id).toBe("apg.status")
  expect(typeof tuiStatus.setup).toBe("function")

  type Claim = {
    readonly append?: string
    readonly prepend?: string
    readonly before?: string
    readonly after?: string
    readonly replace?: string
  }
  const claims: Claim[] = []
  const mockCtx = {
    storage: {
      memory: (_key: string, options: { initial: unknown }) => [options.initial, async () => {}],
    },
    data: {
      session: { get: () => undefined },
      on: () => () => {},
    },
    ui: {
      slot: (claim: Claim) => {
        claims.push(claim)
        return () => {}
      },
    },
  }

  const cleanup = await tuiStatus.setup(mockCtx as never)
  if (typeof cleanup === "function") await cleanup()

  // Exactly one placement key names the target path; read whichever was used.
  const claimedPaths = claims.map((claim) => claim.append ?? claim.prepend ?? claim.before ?? claim.after ?? claim.replace)
  expect(claimedPaths).toContain(sidebarContentPath)
  expect(claimedPaths).toContain(sidebarFooterPath)
}

test.skipIf(!enabled)(
  "e2e: apg.status registers its module id, setup and sidebar.content/sidebar.footer claims",
  tui_registers_the_status_plugin_and_sidebar_content_claim,
)

// `buildSidebarModel` discriminates a genuine `apg backlog list` read by its
// fixed SEVEN-column TSV header (`id\tkind\tstate\tblocked\treason\tbody\tdepends-on`)
// and counts rows by the `state` cell; anything else is an error that leaves the
// buckets at 0. A scratch `apg` shim selected through `APG_BINARY` drives both
// calls deterministically: `backlog list` prints the header-under-test (+ rows),
// and `query` returns a valid empty result CSV so the branch-graph read cannot
// overwrite the backlog verdict. Real I/O (a scratch /tmp git repo for
// `mainCheckoutRoot`, spawned shims), so opt-in suite e2e and never a real
// project (`global.constraint.no-real-project-test`).
async function sidebar_pins_the_exact_backlog_list_header(): Promise<void> {
  const repo = scratchRepo()
  const shimDir = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-sidebar-shim-"))
  const shim = path.join(shimDir, "apg")
  const previousBinary = process.env.APG_BINARY

  // `$1` selects the subcommand. `printf`'s format string carries the one
  // newline; the TSV rows are single-quoted with their tabs literal.
  const writeShim = (backlogRows: string[]) => {
    fs.writeFileSync(
      shim,
      [
        "#!/bin/sh",
        'case "$1" in',
        `  backlog) printf '%s\\n' ${backlogRows.map((row) => `'${row}'`).join(" ")} ;;`,
        "  query) printf 'kind,name,status,title,number\\n' ;;",
        "esac",
        "exit 0",
        "",
      ].join("\n"),
      { mode: 0o755 },
    )
  }

  try {
    // ACCEPT: the exact seven-column header, with rows whose `state` cell names
    // a bucket and whose trailing cell carries the full depends-on list — the
    // model keeps no error and counts each row once.
    writeShim([
      "id\tkind\tstate\tblocked\treason\tbody\tdepends-on",
      "a\tfeature\tnow\t\t\tfirst\t",
      "b\tfeature\tdone\t\t\tsecond\ta",
    ])
    process.env.APG_BINARY = shim
    const accepted = await buildSidebarModel({ sessionID: "s1", directory: repo })
    expect(accepted.error).toBe("")
    expect(accepted.buckets).toEqual({ later: 0, next: 0, now: 1, doing: 0, done: 1 })

    // REJECT: the pre-change six-column header (no `depends-on` cell) is not a
    // genuine read — the error carries the whole output and nothing is counted.
    const staleRows = ["id\tkind\tstate\tblocked\treason\tbody", "a\tfeature\tnow\t\t\tfirst"]
    writeShim(staleRows)
    const rejected = await buildSidebarModel({ sessionID: "s1", directory: repo })
    expect(rejected.error).toBe(staleRows.join("\n"))
    expect(rejected.buckets).toEqual({ later: 0, next: 0, now: 0, doing: 0, done: 0 })
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    fs.rmSync(shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: buildSidebarModel accepts the exact seven-column backlog header and rejects a stale six-column one",
  sidebar_pins_the_exact_backlog_list_header,
  30000,
)

// `buildSidebarModel` tallies the five backlog buckets from the `state` cell of
// the rows `apg backlog list` prints. Since `done` items render compactly — the
// completion reason in `reason`, an empty body — each done item must still
// count once in `done` (the state cell is unchanged, not the body). A scratch
// /tmp repo holds one item per bucket (two `done`, one per reason); a shim in
// front of the candidate passes every command through to it except `query`,
// which answers the valid empty CSV so the branch-graph read cannot overwrite
// the backlog verdict. Real I/O (scratch /tmp repo, spawned binary), so opt-in
// suite e2e against a candidate binary
// (`global.constraint.no-real-project-test`).
async function sidebar_counts_compact_done_rows(): Promise<void> {
  const bin = binary as string
  const previousBinary = process.env.APG_BINARY
  process.env.APG_BINARY = bin

  const repo = scratchRepo()
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-sidebar-compact-home-"))
  // Keep `apg init` hermetic: pre-create the plugin dir so it never shells out
  // to `bun install`.
  fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
    recursive: true,
  })
  const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
  const shimDir = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-sidebar-compact-shim-"))
  const shim = path.join(shimDir, "apg")
  try {
    const run = (args: string[], cwd: string = repo) =>
      Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
    const ok = (result: ReturnType<typeof run>, what: string): string => {
      if (result.exitCode !== 0) throw new Error(`${what} failed: ${result.stderr.toString()}`)
      return result.stdout.toString()
    }

    ok(run(["init", "."]), "init")
    seedBacklogType(repo)

    for (const [id, state] of [
      ["sidebar-later", "later"],
      ["sidebar-next", "next"],
      ["sidebar-now", "now"],
    ] as const) {
      ok(
        run(["backlog", "add", id, "--kind", "feature", "--body", `${id} body`, "--state", state]),
        `backlog add ${id}`,
      )
    }
    // `doing` is claim-only through the CLI (`apg project start`), so model the
    // hand-edited/pulled queue item directly.
    fs.writeFileSync(
      path.join(repo, "apg", "backlog", "sidebar-doing.md"),
      "---\nstate: doing\nrank: 10\nkind: feature\n---\nsidebar-doing body\n",
    )
    for (const [id, reason] of [
      ["sidebar-dropped", "--dropped"],
      ["sidebar-merged", "--merged"],
    ] as const) {
      ok(
        run(["backlog", "add", id, "--kind", "feature", "--body", `${id} body`, "--state", "now"]),
        `backlog add ${id}`,
      )
      ok(run(["backlog", "complete", id, reason]), `backlog complete ${id} ${reason}`)
    }

    // The CLI's done rows are compact: completion reason in `reason`, empty
    // body and empty depends-on cell — the rows `buildSidebarModel` counts.
    const lines = ok(run(["backlog", "list"]), "backlog list").split("\n")
    expect(lines[0]).toBe("id\tkind\tstate\tblocked\treason\tbody\tdepends-on")
    for (const [id, reason] of [
      ["sidebar-dropped", "dropped"],
      ["sidebar-merged", "merged"],
    ] as const) {
      const row = lines.find((line) => line.startsWith(`${id}\t`))
      expect(row).toBeDefined()
      expect(row!.split("\t").slice(0, 5)).toEqual([id, "feature", "done", "", reason])
      expect(row!.split("\t").slice(5)).toEqual(["", ""])
    }

    fs.writeFileSync(
      shim,
      [
        "#!/bin/sh",
        'if [ "$1" = "query" ]; then',
        "  printf 'kind,name,status,title,number\\n'",
        "else",
        `  exec '${bin}' "$@"`,
        "fi",
        "exit 0",
        "",
      ].join("\n"),
      { mode: 0o755 },
    )
    process.env.APG_BINARY = shim

    const model = await buildSidebarModel({ sessionID: "s1", directory: repo })
    expect(model.error).toBe("")
    expect(model.buckets).toEqual({ later: 1, next: 1, now: 1, doing: 1, done: 2 })
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    fs.rmSync(home, { recursive: true, force: true })
    fs.rmSync(shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled || !binary)(
  "e2e: buildSidebarModel counts compact done backlog rows in the done bucket",
  sidebar_counts_compact_done_rows,
  60000,
)

// `buildSidebarModel` builds the sidebar hierarchy from the seven-column
// `apg backlog list` rows: top-level items are those named in no OTHER item's
// `depends-on`, a child item is never a bucket row, each top-level row carries
// its direct-child `childCount` (its own `depends-on` length, not recursive),
// each heading `count` tallies top-level rows alone, Done rows stay in queue
// order so the last is the latest completed item, and the doing item renders
// first in Now even when another item's `depends-on` names it. A scratch shim
// prints the fixture rows directly; `query` answers a valid empty CSV so the
// branch-graph read leaves the hierarchy alone. Real I/O (scratch /tmp git
// repo, spawned shims), so opt-in suite e2e and never a real project
// (`global.constraint.no-real-project-test`).
async function sidebar_classifies_top_level_rows_and_counts_headings(): Promise<void> {
  const repo = scratchRepo()
  const shimDir = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-sidebar-hierarchy-shim-"))
  const shim = path.join(shimDir, "apg")
  const previousBinary = process.env.APG_BINARY
  try {
    fs.writeFileSync(
      shim,
      [
        "#!/bin/sh",
        'case "$1" in',
        `  backlog) printf '%s\\n' ${[
          "id\tkind\tstate\tblocked\treason\tbody\tdepends-on",
          // Later: later-parent names its direct child later-child, so only the
          // two top-level later items are rows, in queue order.
          "later-child\tfeature\tlater\t\t\t\t",
          "later-parent\tfeature\tlater\t\t\t\tlater-child",
          "later-other\tfeature\tlater\t\t\t\t",
          // Next: next-top names two direct children; next-a names a further
          // child, so next-top's count stays two (direct, not recursive).
          "next-a\tfeature\tnext\t\t\t\tnext-leaf",
          "next-leaf\tfeature\tnext\t\t\t\t",
          "next-top\tfeature\tnext\t\t\t\tnext-a, next-b",
          "next-b\tfeature\tnext\t\t\t\t",
          "next-other\tfeature\tnext\t\t\t\tdone-child",
          // Now: now-top depends on the doing item and its child now-child; the
          // doing item stays a row, first in Now, even though now-top names it.
          "now-child\tfeature\tnow\t\t\t\t",
          "now-top\tfeature\tnow\t\t\t\tdoing-item, now-child",
          "now-other\tfeature\tnow\t\t\t\t",
          "doing-item\tfeature\tdoing\tactive\t\t\t",
          // Done: two top-level rows in queue order; done-child is named by
          // next-other's depends-on, so it is not a Done row or count.
          "done-old\tfeature\tdone\t\tmerged\t\t",
          "done-child\tfeature\tdone\t\tdropped\t\t",
          "done-latest\tfeature\tdone\t\tdropped\t\t",
        ]
          .map((row) => `'${row}'`)
          .join(" ")} ;;`,
        "  query) printf 'kind,name,status,title,number\\n' ;;",
        "esac",
        "exit 0",
        "",
      ].join("\n"),
      { mode: 0o755 },
    )
    process.env.APG_BINARY = shim
    const model = await buildSidebarModel({ sessionID: "s1", directory: repo })
    expect(model.error).toBe("")

    const ids = (section: "done" | "now" | "next" | "later") =>
      model.sections[section].rows.map((row) => row.id)
    const row = (section: "done" | "now" | "next" | "later", id: string) => {
      const found = model.sections[section].rows.find((candidate) => candidate.id === id)
      expect(found).toBeDefined()
      return found!
    }

    // Top-level rows per bucket, queue-ordered; every child is never a row.
    expect(ids("later")).toEqual(["later-parent", "later-other"])
    expect(ids("next")).toEqual(["next-top", "next-other"])
    expect(ids("now")).toEqual(["doing-item", "now-top", "now-other"])
    expect(ids("done")).toEqual(["done-old", "done-latest"])
    for (const child of ["later-child", "next-a", "next-leaf", "next-b", "now-child", "done-child"]) {
      for (const section of ["done", "now", "next", "later"] as const) {
        expect(ids(section)).not.toContain(child)
      }
    }

    // Direct-child counts: the item's own depends-on length, not recursive.
    expect(row("later", "later-parent").dependsOn).toEqual(["later-child"])
    expect(row("later", "later-parent").childCount).toBe(1)
    expect(row("later", "later-other").childCount).toBe(0)
    expect(row("next", "next-top").dependsOn).toEqual(["next-a", "next-b"])
    expect(row("next", "next-top").childCount).toBe(2)
    expect(row("now", "now-top").dependsOn).toEqual(["doing-item", "now-child"])
    expect(row("now", "now-top").childCount).toBe(2)
    expect(row("now", "now-other").childCount).toBe(0)

    // Heading counts tally top-level rows alone (children excluded).
    expect(model.sections.later.count).toBe(2)
    expect(model.sections.next.count).toBe(2)
    expect(model.sections.now.count).toBe(3)
    expect(model.sections.done.count).toBe(2)
    for (const section of ["done", "now", "next", "later"] as const) {
      expect(model.sections[section].count).toBe(model.sections[section].rows.length)
    }

    // Done rows keep queue order, so the last row is the latest completed item.
    expect(model.sections.done.rows.at(-1)?.id).toBe("done-latest")

    // The doing item is first in Now even though now-top's depends-on names it.
    expect(row("now", "now-top").dependsOn).toContain("doing-item")
    expect(model.sections.now.rows[0]?.id).toBe("doing-item")
    expect(model.sections.now.rows[0]?.state).toBe("doing")
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    fs.rmSync(shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: buildSidebarModel classifies top-level rows, counts direct children and headings, and keeps the doing item first in Now",
  sidebar_classifies_top_level_rows_and_counts_headings,
  30000,
)

// Fixture for the Now-row summary boundary coverage: a scratch repo with a
// linked `demo` worktree plus an `apg` shim answering the three reads
// `buildSidebarModel` makes — `backlog list`, the branch-graph `query` calls
// (the `table_info` probe and the plan/feedback union) and `project data
// <project>` — logging every invocation. Sentinel queue and plan files live in
// the main checkout so a write would show up in the before/after tree snapshot.
const SIDEBAR_SUMMARY_BACKLOG_ROWS = [
  "id\tkind\tstate\tblocked\treason\tbody\tdepends-on",
  "demo\tfeature\tdoing\tactive\t\tdemo body\t",
  "blocked-now\tfeature\tnow\tblocked\twaiting on review\t\t",
  "plain-now\tfeature\tnow\t\t\tplain body\t",
]
// Two phases (2 complete? no: phase 1 complete, phase 2 open) and three tasks
// (two done, one started): 2/3 rounds to 67%; the first open phase is 2/2 and
// the first not-done task in it is task 1/1. Feedback: 2 open, 1 actioned,
// 3 resolved.
const SIDEBAR_SUMMARY_PLAN_ROWS = [
  "kind,name,status,title,number,completion",
  "phase,demo/plan.phase-01,done,P1,1,true",
  "phase,demo/plan.phase-02,started,P2,2,",
  "task,demo/plan.phase-01.task-1,done,First,0,",
  "task,demo/plan.phase-01.task-2,done,Second,0,",
  "task,demo/plan.phase-02.task-1,started,Third,0,",
  "feedback,demo/feedback-1,open,,0,",
  "feedback,demo/feedback-2,open,,0,",
  "feedback,demo/feedback-3,actioned,,0,",
  "feedback,demo/feedback-4,resolved,,0,",
  "feedback,demo/feedback-5,resolved,,0,",
  "feedback,demo/feedback-6,resolved,,0,",
]

function writeSidebarSummaryShim(
  shim: string,
  log: string,
  projectData: string,
  backlogRows: string[] = SIDEBAR_SUMMARY_BACKLOG_ROWS,
  planRows: string[] = SIDEBAR_SUMMARY_PLAN_ROWS,
): void {
  const rows = (lines: string[]) => lines.map((line) => `'${line}'`).join(" ")
  fs.writeFileSync(
    shim,
    [
      "#!/bin/sh",
      'case "$1" in',
      `  backlog) printf 'backlog list\\n' >> '${log}'; printf '%s\\n' ${rows(backlogRows)} ;;`,
      "  query)",
      '    case "$2" in',
      `      *table_info*) printf 'query table_info\\n' >> '${log}'; printf 'name\\ncompletion\\n' ;;`,
      `      *) printf 'query plan\\n' >> '${log}'; printf '%s\\n' ${rows(planRows)} ;;`,
      "    esac ;;",
      `  project) printf 'project %s %s\\n' "$2" "$3" >> '${log}'; printf '%s\\n' ${rows(
        projectData.split("\n").filter((line) => line !== ""),
      )} ;;`,
      `  *) printf 'other %s\\n' "$*" >> '${log}' ;;`,
      "esac",
      "exit 0",
      "",
    ].join("\n"),
    { mode: 0o755 },
  )
}

async function sidebarSummaryFixture(
  projectData: string,
  backlogRows: string[] = SIDEBAR_SUMMARY_BACKLOG_ROWS,
  planRows: string[] = SIDEBAR_SUMMARY_PLAN_ROWS,
) {
  const repo = scratchRepo()
  const worktree = path.join(repo, "apg", ".worktrees", "demo")
  fs.mkdirSync(path.dirname(worktree), { recursive: true })
  const added = Bun.spawnSync({
    cmd: ["git", "worktree", "add", "-q", "-b", "demo", worktree, "HEAD"],
    cwd: repo,
    stdout: "pipe",
    stderr: "pipe",
  })
  if (added.exitCode !== 0) throw new Error(`git worktree add failed: ${added.stderr.toString()}`)
  // Sentinel main-checkout queue and plan files: a read must leave them alone.
  fs.mkdirSync(path.join(repo, "apg", "backlog"), { recursive: true })
  fs.mkdirSync(path.join(repo, "apg", ".trans", "plan"), { recursive: true })
  fs.writeFileSync(path.join(repo, "apg", "backlog", "keep.md"), "---\nstate: now\n---\nkeep body\n")
  fs.writeFileSync(path.join(repo, "apg", ".trans", "plan", "phase-1.jsonl"), '{"title":"keep"}\n')
  const shimDir = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-sidebar-summary-shim-"))
  const shim = path.join(shimDir, "apg")
  const log = path.join(shimDir, "calls.log")
  writeSidebarSummaryShim(shim, log, projectData, backlogRows, planRows)
  return { repo, worktree, shim, shimDir, log }
}

function snapshotTree(root: string): Record<string, string> {
  const files: Record<string, string> = {}
  const walk = (dir: string) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      if (entry.name === ".git") continue
      const full = path.join(dir, entry.name)
      if (entry.isDirectory()) walk(full)
      else files[path.relative(root, full)] = fs.readFileSync(full, "utf8")
    }
  }
  walk(root)
  return files
}

// `buildSidebarModel` attaches per-row summaries to Now: the rounded plan
// percent (or null for `~`), the inline `⛔` blocked marker, the
// project-data stage read, the first incomplete phase and first not-done task
// from the Implementation stage on, and the feedback tally. Real I/O (scratch
// /tmp git repo + worktree, spawned shim), so opt-in suite e2e and never a real
// project (`global.constraint.no-real-project-test`).
async function sidebar_attaches_now_row_summaries_from_plan_and_project_data(): Promise<void> {
  const previousBinary = process.env.APG_BINARY
  const fixture = await sidebarSummaryFixture(
    "project\tstage_number\tstage_name\ndemo\t6\tImplementation\n",
  )
  try {
    process.env.APG_BINARY = fixture.shim
    const model = await buildSidebarModel({ sessionID: "s1", directory: fixture.worktree })
    expect(model.error).toBe("")
    expect(model.project).toBe("demo")
    expect(model.plan).toEqual({ phases: 2, tasks: 3, done: 2 })
    expect(model.feedback).toEqual({ open: 2, actioned: 1, resolved: 3 })

    const row = (id: string) => {
      const found = model.sections.now.rows.find((candidate) => candidate.id === id)
      expect(found).toBeDefined()
      return found!
    }
    // The doing project item first, then the top-level now rows in queue order.
    expect(model.sections.now.rows.map((candidate) => candidate.id)).toEqual([
      "demo",
      "blocked-now",
      "plain-now",
    ])

    // Rounded plan progress: 2/3 done rounds to 67% (not truncated); a row
    // with no plan carries null (the `~` form).
    expect(row("demo").percent).toBe(67)
    expect(row("blocked-now").percent).toBeNull()
    expect(row("plain-now").percent).toBeNull()

    // Inline blocked marker on a blocked row alone; the active doing row none.
    expect(row("demo").blockedMarker).toBe("")
    expect(row("plain-now").blockedMarker).toBe("")
    expect(row("blocked-now").blockedMarker).toBe("⛔")

    // Stage from the binary's project-data read; feedback tally from the graph.
    expect(row("demo").stageLine).toBe("- stage 6/6 - Implementation")
    expect(row("demo").feedbackLine).toBe("- feedback - O:2 / A:1 / R:3")

    // From Implementation on: the first incomplete phase and the first
    // not-done task in it, with that phase's task count as the denominator.
    expect(row("demo").phaseLine).toBe("- phase 2/2")
    expect(row("demo").taskLine).toBe("- task 1/1")

    // Only the project's own row carries the project plan summary.
    for (const id of ["blocked-now", "plain-now"]) {
      expect(row(id).stageLine).toBe("")
      expect(row(id).phaseLine).toBe("")
      expect(row(id).taskLine).toBe("")
      expect(row(id).feedbackLine).toBe("")
    }
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(fixture.repo), { recursive: true, force: true })
    fs.rmSync(fixture.shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: buildSidebarModel attaches each Now row's rounded percent or ~, blocked marker, stage, phase/task position and feedback tally",
  sidebar_attaches_now_row_summaries_from_plan_and_project_data,
  30000,
)

// Below the Implementation stage the phase/task sub-lines are totals only
// (`—/T`, `—/N`), a missing project-data stage leaves the stage and project-
// data sub-lines absent, and the read touches only the queue, branch graph and
// project-data read — never writing the queue or the plan. Real I/O (scratch
// /tmp git repo + worktree, spawned shim), so opt-in suite e2e and never a real
// project (`global.constraint.no-real-project-test`).
async function sidebar_below_implementation_shows_totals_and_reads_without_writing(): Promise<void> {
  const previousBinary = process.env.APG_BINARY
  const fixture = await sidebarSummaryFixture(
    "project\tstage_number\tstage_name\ndemo\t4\tPlan Skeleton\n",
  )
  const before = snapshotTree(fixture.repo)
  try {
    process.env.APG_BINARY = fixture.shim
    const below = await buildSidebarModel({ sessionID: "s1", directory: fixture.worktree })
    expect(below.error).toBe("")
    const projectRow = (model: Awaited<ReturnType<typeof buildSidebarModel>>) => {
      const found = model.sections.now.rows.find((candidate) => candidate.id === "demo")
      expect(found).toBeDefined()
      return found!
    }
    const belowRow = projectRow(below)
    expect(belowRow.percent).toBe(67)
    expect(belowRow.stageLine).toBe("- stage 4/6 - Plan Skeleton")
    expect(belowRow.feedbackLine).toBe("- feedback - O:2 / A:1 / R:3")
    // Below Implementation: totals only, never a positioned phase/task.
    expect(belowRow.phaseLine).toBe("- phase —/2")
    expect(belowRow.taskLine).toBe("- task —/3")

    // Empty project-data stage: no stage, and the project-data sub-lines stay
    // absent rather than fabricated.
    writeSidebarSummaryShim(
      fixture.shim,
      fixture.log,
      "project\tstage_number\tstage_name\ndemo\t\t\n",
    )
    const absent = await buildSidebarModel({ sessionID: "s1", directory: fixture.worktree })
    expect(absent.error).toBe("")
    const absentRow = projectRow(absent)
    expect(absentRow.percent).toBe(67)
    expect(absentRow.stageLine).toBe("")
    expect(absentRow.feedbackLine).toBe("")
    expect(absentRow.phaseLine).toBe("")
    expect(absentRow.taskLine).toBe("")

    // Both reads issued exactly the read calls: the queue list, the branch-graph
    // probe + union, and the project-data stage read — no other CLI call reached
    // the binary, so nothing wrote the queue or the plan.
    expect(fs.readFileSync(fixture.log, "utf8").trimEnd().split("\n")).toEqual([
      "backlog list",
      "query table_info",
      "query plan",
      "project data demo",
      "backlog list",
      "query table_info",
      "query plan",
      "project data demo",
    ])
    // And the main checkout tree (sentinel queue and plan files included) is
    // byte-for-byte unchanged.
    expect(snapshotTree(fixture.repo)).toEqual(before)
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(fixture.repo), { recursive: true, force: true })
    fs.rmSync(fixture.shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: buildSidebarModel shows phase/task totals below Implementation, omits summaries without project data, and reads without writing the queue or plan",
  sidebar_below_implementation_shows_totals_and_reads_without_writing,
  30000,
)

// The sidebar content renders the four sections top to bottom (`Done`, `Now`,
// `Next`, `Later`) with `Next` open by default, `Now`/`Next`/`Later` an
// exclusive accordion, `Done (N)` always visible above only the latest done
// item (the last in queue order) with an independent expand toggle, counted
// `Next (N)`/`Later (N)` headings, the shared row chrome (direct-child `(N)`
// suffix, `⛔` blocked marker, host-theme closest-to-orange doing highlight)
// and each Now row's `id (NN%)`/`~` line with its stage, phase/task and
// feedback sub-lines. The model comes from `buildSidebarModel` on the shim
// fixture, then the plugin's `sidebar.content` slot is mounted through
// OpenTUI's headless `testRender` and the heading rows are clicked to drive the
// accordion and the Done toggle. Real I/O (scratch /tmp git repo + worktree,
// spawned shim), so opt-in suite e2e and never a real project
// (`global.constraint.no-real-project-test`).
const SIDEBAR_RENDER_BACKLOG_ROWS = [
  "id\tkind\tstate\tblocked\treason\tbody\tdepends-on",
  // Now: the doing project item, then a blocked top-level now item with one
  // direct child (the child is never a row) and no plan (`~`).
  "demo\tfeature\tdoing\tactive\t\tdemo body\t",
  "now-child\tfeature\tnow\t\t\t\t",
  "now-top\tfeature\tnow\tblocked\twaiting on review\t\tnow-child",
  // Next: one parent with a direct child (count 1) and one plain row.
  "next-parent\tfeature\tnext\t\t\t\tnext-child",
  "next-child\tfeature\tnext\t\t\t\t",
  "next-plain\tfeature\tnext\t\t\t\t",
  // Later: one row.
  "later-one\tfeature\tlater\t\t\t\t",
  // Done: queue order, so the last row is the latest completed item.
  "done-old\tfeature\tdone\t\tmerged\t\t",
  "done-latest\tfeature\tdone\t\tdropped\t\t",
]

async function sidebar_renders_sections_accordion_counts_chrome_and_now_sublines(): Promise<void> {
  const previousBinary = process.env.APG_BINARY
  const fixture = await sidebarSummaryFixture(
    "project\tstage_number\tstage_name\ndemo\t6\tImplementation\n",
    SIDEBAR_RENDER_BACKLOG_ROWS,
  )
  const theme = { text: "#ffffff", accent: "#e08a00", info: "#00aaff" }
  try {
    process.env.APG_BINARY = fixture.shim
    const model = await buildSidebarModel({ sessionID: "s1", directory: fixture.worktree })
    expect(model.error).toBe("")

    type SidebarClaim = {
      readonly append?: string
      readonly render?: (args: { sessionID: string }) => never
    }
    const claims: SidebarClaim[] = []
    const view = { view: model }
    const cleanup = await tuiStatus.setup({
      theme,
      storage: {
        memory: (_key: string, _options: { initial: unknown }) => [
          view,
          async (fn: (draft: typeof view) => void) => fn(view),
        ],
      },
      data: { session: { get: () => undefined }, on: () => () => {} },
      ui: {
        slot: (claim: SidebarClaim) => {
          claims.push(claim)
          return () => {}
        },
      },
    } as never)
    try {
      const content = claims.find((claim) => claim.append === "sidebar.content")
      expect(content?.render).toBeDefined()
      const render = content!.render as (args: { sessionID: string }) => never
      const screen = await testRender(reactiveSlotNode(render), { width: 64, height: 24 })
      const frameLines = async () => {
        await screen.renderOnce()
        await screen.flush()
        return screen.captureCharFrame()
          .split("\n")
          .map((line) => line.trimEnd())
      }
      const clickHeading = async (text: string) => {
        const y = (await frameLines()).indexOf(text)
        expect(y).toBeGreaterThanOrEqual(0)
        await screen.mockMouse.click(1, y)
      }
      try {
        // Initial frame: Done (2) visible above only the latest done item (the
        // last in queue order), Now, Next (2) open by default with its
        // top-level rows in queue order, and the collapsed Later (1).
        expect((await frameLines()).slice(0, 7)).toEqual([
          "Done (2)",
          "done-latest",
          "Now",
          "Next (2)",
          "next-parent (1)",
          "next-plain",
          "Later (1)",
        ])

        // Expanding Done shows every done item in queue order while Next stays
        // open — the Done toggle is independent of the Now/Next/Later accordion.
        await clickHeading("Done (2)")
        expect((await frameLines()).slice(0, 8)).toEqual([
          "Done (2)",
          "done-old",
          "done-latest",
          "Now",
          "Next (2)",
          "next-parent (1)",
          "next-plain",
          "Later (1)",
        ])

        // Selecting Later collapses Next (the exclusive accordion) and leaves
        // Done expanded.
        await clickHeading("Later (1)")
        expect((await frameLines()).slice(0, 7)).toEqual([
          "Done (2)",
          "done-old",
          "done-latest",
          "Now",
          "Next (2)",
          "Later (1)",
          "later-one",
        ])

        // Selecting Now collapses Later, leaves Done expanded, and renders each
        // Now row with its chrome and sub-lines: the doing project row's 67% and
        // stage/phase/task/feedback lines, then the blocked now row's `~`, direct
        // child count and `⛔` marker.
        await clickHeading("Now")
        expect((await frameLines()).slice(0, 12)).toEqual([
          "Done (2)",
          "done-old",
          "done-latest",
          "Now",
          "demo (67%)",
          "- stage 6/6 - Implementation",
          "- phase 2/2",
          "- task 1/1",
          "- feedback - O:2 / A:1 / R:3",
          "now-top ~ (1) ⛔",
          "Next (2)",
          "Later (1)",
        ])

        // The doing row's highlight is the host theme's closest-to-orange token
        // (here `accent`), never a fixed hex colour; a non-doing row is not
        // highlighted with it.
        const spans = screen.captureSpans()
        const spanText = (line: (typeof spans.lines)[number]) =>
          line.spans.map((span) => span.text).join("").trimEnd()
        const accent = RGBA.fromHex(theme.accent).toInts()
        const doingLine = spans.lines.find((line) => spanText(line) === "demo (67%)")
        expect(doingLine).toBeDefined()
        const doingSpan = doingLine!.spans.find((span) => span.text.includes("demo"))
        expect(doingSpan).toBeDefined()
        expect(doingSpan!.fg.toInts()).toEqual(accent)
        const plainLine = spans.lines.find((line) => spanText(line) === "now-top ~ (1) ⛔")
        expect(plainLine).toBeDefined()
        expect(plainLine!.spans.some((span) => span.fg.equals(RGBA.fromHex(theme.accent)))).toBe(false)

        // Collapsing Done leaves the open Now section unchanged.
        await clickHeading("Done (2)")
        expect((await frameLines()).slice(0, 11)).toEqual([
          "Done (2)",
          "done-latest",
          "Now",
          "demo (67%)",
          "- stage 6/6 - Implementation",
          "- phase 2/2",
          "- task 1/1",
          "- feedback - O:2 / A:1 / R:3",
          "now-top ~ (1) ⛔",
          "Next (2)",
          "Later (1)",
        ])
      } finally {
        await screen.dispose()
      }
    } finally {
      if (typeof cleanup === "function") await cleanup()
    }
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(fixture.repo), { recursive: true, force: true })
    fs.rmSync(fixture.shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: the status sidebar renders section order, accordion, heading counts, row chrome and Now sub-lines",
  sidebar_renders_sections_accordion_counts_chrome_and_now_sublines,
  30000,
)

// The sidebar footer is the context status bar: its full width is the project's
// hard-stop level (so a fill at the hard stop fills it), its label is the raw
// window percent (not the scaled bar fraction), and the fill is coloured green
// below `lowerAtPercent`, amber from `lowerAtPercent` to `hardAtPercent` minus
// `hardMarginPercent`, and red from there to the hard stop — read from the
// project's `context` policy. An unknown reading renders an empty neutral bar
// with no percent label anywhere in the frame. The model comes from
// `buildSidebarModel` on the shim fixture with controlled `contextFill`/
// `contextPolicy` inputs, then the plugin's `sidebar.footer` slot is mounted
// through OpenTUI's headless `testRender`. Real I/O (scratch /tmp git repo +
// worktree, spawned shim), so opt-in suite e2e and never a real project
// (`global.constraint.no-real-project-test`).
async function sidebar_footer_context_bar_bands_and_unknown(): Promise<void> {
  const previousBinary = process.env.APG_BINARY
  const fixture = await sidebarSummaryFixture(
    "project\tstage_number\tstage_name\ndemo\t6\tImplementation\n",
  )
  // Host theme tokens exact-match the four targets the footer's closest-colour
  // lookup scans for (green, amber, red, neutral), so each rendered band's fg
  // is the host theme token itself — never a fixed hex literal.
  const theme = {
    text: "#ffffff",
    green: "#00c800",
    amber: "#ffbf00",
    red: "#dc2828",
    neutral: "#808080",
  }
  const policy = parseContextPolicy(
    { lowerAtPercent: 20, pauseAtPercent: 30, hardAtPercent: 50, hardMarginPercent: 5 },
    () => {},
  )
  type SidebarClaim = {
    readonly append?: string
    readonly render?: (args: { sessionID: string }) => never
  }
  try {
    process.env.APG_BINARY = fixture.shim
    const model = await buildSidebarModel({ sessionID: "s1", directory: fixture.worktree })
    expect(model.error).toBe("")
    expect(model.updatedAt).toBeGreaterThan(0)

    const claims: SidebarClaim[] = []
    const view = { view: model }
    const cleanup = await tuiStatus.setup({
      theme,
      storage: {
        memory: (_key: string, _options: { initial: unknown }) => [
          view,
          async (fn: (draft: typeof view) => void) => fn(view),
        ],
      },
      data: { session: { get: () => undefined }, on: () => () => {} },
      ui: {
        slot: (claim: SidebarClaim) => {
          claims.push(claim)
          return () => {}
        },
      },
    } as never)
    try {
      const footer = claims.find((claim) => claim.append === "sidebar.footer")
      expect(footer?.render).toBeDefined()
      const render = footer!.render as (args: { sessionID: string }) => never
      const mountFooter = async () => {
        const screen = await testRender(reactiveSlotNode(render), { width: 64, height: 24 })
        await screen.renderOnce()
        await screen.flush()
        return screen
      }
      const bandColors = {
        green: RGBA.fromHex(theme.green),
        amber: RGBA.fromHex(theme.amber),
        red: RGBA.fromHex(theme.red),
        neutral: RGBA.fromHex(theme.neutral),
      }
      const setFill = (percent: number | null) => {
        view.view = {
          ...model,
          contextPolicy: policy,
          contextFill: percent === null ? { ...UNKNOWN_FILL } : { used: percent, limit: 100, percent },
        }
      }
      const renderBand = async (
        percent: number,
        expectedText: string,
        expectedBand: RGBA,
        full = false,
      ) => {
        setFill(percent)
        const screen = await mountFooter()
        try {
          const frame = screen.captureCharFrame()
          expect(frame.split("\n")[0].trimEnd()).toBe(expectedText)
          // The raw window percent label, never the scaled bar fraction.
          expect(frame).not.toContain("100%")
          const spans = screen.captureSpans().lines[0].spans
          const fill = spans.find((span) => span.text.includes("█"))
          const label = spans.find((span) => span.text.includes("%"))
          expect(fill).toBeDefined()
          expect(label).toBeDefined()
          expect(fill!.fg.toInts()).toEqual(expectedBand.toInts())
          expect(label!.fg.toInts()).toEqual(expectedBand.toInts())
          const empty = spans.find((span) => span.text.includes("░"))
          if (full) {
            // A fill at the hard stop fills the bar to full width: no empty cells.
            expect(empty).toBeUndefined()
          } else {
            expect(empty).toBeDefined()
            expect(empty!.fg.toInts()).toEqual(bandColors.neutral.toInts())
          }
        } finally {
          await screen.dispose()
        }
      }

      // Green below `lowerAtPercent` (10% of a 50% hard stop): 2 of 10 cells.
      await renderBand(10, "██░░░░░░░░ 10%", bandColors.green)
      // Amber at the `lowerAtPercent` boundary (20%) and below the red start (44%).
      await renderBand(20, "████░░░░░░ 20%", bandColors.amber)
      await renderBand(44, "█████████░ 44%", bandColors.amber)
      // Red at `hardAtPercent` minus `hardMarginPercent` (45%) and full width at
      // the hard stop (50%), whose label is the raw window 50%, not 100%.
      await renderBand(45, "█████████░ 45%", bandColors.red)
      await renderBand(50, "██████████ 50%", bandColors.red, true)

      // Unknown reading: an empty neutral bar, with no percent anywhere in the frame.
      setFill(null)
      const unknownScreen = await mountFooter()
      try {
        const frame = unknownScreen.captureCharFrame()
        expect(frame.split("\n")[0].trimEnd()).toBe("░░░░░░░░░░")
        expect(frame).not.toContain("%")
        const spans = unknownScreen
          .captureSpans()
          .lines[0].spans.filter((span) => span.text.trim() !== "")
        expect(spans.length).toBeGreaterThan(0)
        for (const span of spans) expect(span.fg.toInts()).toEqual(bandColors.neutral.toInts())
      } finally {
        await unknownScreen.dispose()
      }
    } finally {
      if (typeof cleanup === "function") await cleanup()
    }
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(fixture.repo), { recursive: true, force: true })
    fs.rmSync(fixture.shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: the sidebar footer context bar renders the green, amber and red policy bands at their thresholds and an empty neutral bar on an unknown reading",
  sidebar_footer_context_bar_bands_and_unknown,
  30000,
)

// The sidebar model reads the project worktree's own `apg/config.json`
// `context` section into `contextPolicy` and measures `contextFill` from the
// newest assistant step's token buckets against the model's `limit.context`;
// with no messages/model (or no token usage) the fill is the all-null unknown
// reading, never a fabricated zero. Real I/O (scratch /tmp git repo + worktree,
// spawned shim + config read), so opt-in suite e2e and never a real project
// (`global.constraint.no-real-project-test`).
const SIDEBAR_CONTEXT_POLICY = {
  lowerAtPercent: 15,
  pauseAtPercent: 25,
  hardAtPercent: 45,
  hardMarginPercent: 5,
  floorTokens: 1500,
  basis: "limit.context",
  agents: ["demo-agent"],
  handover: { maxChars: 3200 },
}

async function sidebar_context_policy_and_fill_from_worktree_config(): Promise<void> {
  const previousBinary = process.env.APG_BINARY
  const fixture = await sidebarSummaryFixture(
    "project\tstage_number\tstage_name\ndemo\t6\tImplementation\n",
  )
  try {
    process.env.APG_BINARY = fixture.shim
    fs.mkdirSync(path.join(fixture.worktree, "apg"), { recursive: true })
    fs.writeFileSync(
      path.join(fixture.worktree, "apg", "config.json"),
      JSON.stringify({ version: "0.0.0", context: SIDEBAR_CONTEXT_POLICY }),
    )

    const messages = [
      { id: "u1", type: "user" },
      {
        id: "a1",
        type: "assistant",
        tokens: { input: 1200, output: 300, reasoning: 100, cache: { read: 200, write: 200 } },
      },
    ]
    const sessionModel = { id: "m1", providerID: "p1", limit: { context: 4000 } }
    const measured = await buildSidebarModel({
      sessionID: "s1",
      directory: fixture.worktree,
      messages,
      model: sessionModel,
    })
    expect(measured.error).toBe("")
    expect(measured.contextPolicy).toEqual(parseContextPolicy(SIDEBAR_CONTEXT_POLICY, () => {}))
    expect(measured.contextPolicy.inert).toBe(false)
    // 1200+300+100+200+200 = 2000 tokens of a 4000-token window: 50%.
    expect(measured.contextFill).toEqual({ used: 2000, limit: 4000, percent: 50 })
    expect(measured.contextFill).toEqual(measureFill(messages, sessionModel))

    // No messages/model: the all-null unknown reading.
    const unknown = await buildSidebarModel({ sessionID: "s1", directory: fixture.worktree })
    expect(unknown.contextFill).toEqual({ ...UNKNOWN_FILL })
    expect(unknown.contextFill).toEqual({ used: null, limit: null, percent: null })

    // An assistant step with no token usage is still unknown.
    const noTokens = await buildSidebarModel({
      sessionID: "s1",
      directory: fixture.worktree,
      messages: [{ id: "a2", type: "assistant" }],
      model: sessionModel,
    })
    expect(noTokens.contextFill).toEqual({ used: null, limit: null, percent: null })
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(fixture.repo), { recursive: true, force: true })
    fs.rmSync(fixture.shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: buildSidebarModel reads the worktree context policy and measures fill from the newest assistant tokens, with the all-null unknown reading when absent",
  sidebar_context_policy_and_fill_from_worktree_config,
  30000,
)

// The sidebar's item details dialog: selecting a row opens the host dialog
// showing the item's id, kind, state, blocked state and full reason, the
// decoded body (`\\`, `\n`, `\t` decoded one pass — a literal `\n` stays
// literal) and its row's percent, stage, phase/task and feedback summary;
// closing returns to the sidebar. The model comes from `buildSidebarModel` on
// the shim fixture, the plugin's `sidebar.content` slot is mounted through
// OpenTUI's headless `testRender`, the rows are clicked, and a mock
// `ui.dialog` captures `show`/`clear` and renders the dialog content the way
// the host would. Real I/O (scratch /tmp git repo + worktree, spawned shim),
// so opt-in suite e2e and never a real project
// (`global.constraint.no-real-project-test`).
const SIDEBAR_DIALOG_BACKLOG_ROWS = [
  "id\tkind\tstate\tblocked\treason\tbody\tdepends-on",
  // The doing project row's body cell carries the CLI's `\\`, `\n` and `\t`
  // escapes plus a literal backslash-n (escaped as `\\n`).
  "demo\tfeature\tdoing\tactive\t\talpha\\\\beta\\ngamma\\tdelta\\nkeep \\\\n literal\t",
  // A blocked now row: the full `blocked by <ids>` label and long reason that
  // the sidebar shows only as its `⛔` marker.
  "now-blocked\tfeature\tnow\tblocked by dep-one, dep-two\twaiting on the review board and design sign-off\tshort body\t",
]

async function sidebar_row_opens_details_dialog_and_closing_returns(): Promise<void> {
  const previousBinary = process.env.APG_BINARY
  const fixture = await sidebarSummaryFixture(
    "project\tstage_number\tstage_name\ndemo\t6\tImplementation\n",
    SIDEBAR_DIALOG_BACKLOG_ROWS,
  )
  const theme = { text: "#ffffff", accent: "#e08a00", info: "#00aaff" }
  try {
    process.env.APG_BINARY = fixture.shim
    const model = await buildSidebarModel({ sessionID: "s1", directory: fixture.worktree })
    expect(model.error).toBe("")
    // The body is decoded once: `\\` → `\`, `\n` → newline, `\t` → tab, and a
    // literal `\n` (escaped `\\n`) stays backslash-n.
    const demoRow = model.sections.now.rows.find((row) => row.id === "demo")
    expect(demoRow?.body).toBe("alpha\\beta\ngamma\tdelta\nkeep \\n literal")

    type SidebarClaim = {
      readonly append?: string
      readonly render?: (args: { sessionID: string }) => never
    }
    interface HostDialog {
      render: () => never
      onClose?: () => void
    }
    const claims: SidebarClaim[] = []
    const dialogs: HostDialog[] = []
    let active: HostDialog | undefined
    let clears = 0
    const view = { view: model }
    const cleanup = await tuiStatus.setup({
      theme,
      storage: {
        memory: (_key: string, _options: { initial: unknown }) => [
          view,
          async (fn: (draft: typeof view) => void) => fn(view),
        ],
      },
      data: { session: { get: () => undefined }, on: () => () => {} },
      ui: {
        dialog: {
          show: (render: () => never, onClose?: () => void) => {
            active = { render, onClose }
            dialogs.push(active)
          },
          clear: () => {
            clears += 1
            active = undefined
          },
        },
        slot: (claim: SidebarClaim) => {
          claims.push(claim)
          return () => {}
        },
      },
    } as never)
    try {
      const content = claims.find((claim) => claim.append === "sidebar.content")
      expect(content?.render).toBeDefined()
      const render = content!.render as (args: { sessionID: string }) => never
      const screen = await testRender(reactiveSlotNode(render), { width: 64, height: 24 })
      const sidebarLines = async () => {
        await screen.renderOnce()
        await screen.flush()
        return screen.captureCharFrame()
          .split("\n")
          .map((line) => line.trimEnd())
      }
      const mountDialog = async (entry: HostDialog) => {
        const dialogScreen = await testRender(reactiveSlotNode(entry.render), {
          width: 64,
          height: 24,
        })
        const lines = async () => {
          await dialogScreen.renderOnce()
          await dialogScreen.flush()
          return dialogScreen.captureCharFrame()
            .split("\n")
            .map((line) => line.trimEnd())
        }
        return { dialogScreen, lines }
      }
      try {
        // Done (0) above the Now rows; Now is collapsed until selected.
        expect((await sidebarLines()).slice(0, 4)).toEqual(["Done (0)", "Now", "Next (0)", "Later (0)"])
        const nowY = (await sidebarLines()).indexOf("Now")
        expect(nowY).toBeGreaterThanOrEqual(0)
        await screen.mockMouse.click(1, nowY)
        const expanded = await sidebarLines()
        expect(expanded.slice(0, 9)).toEqual([
          "Done (0)",
          "Now",
          "demo (67%)",
          "- stage 6/6 - Implementation",
          "- phase 2/2",
          "- task 1/1",
          "- feedback - O:2 / A:1 / R:3",
          "now-blocked ~ ⛔",
          "Next (0)",
        ])

        // Selecting the doing row opens the details dialog with every field,
        // its percent and summary sub-lines, and the decoded body.
        const rowY = expanded.indexOf("demo (67%)")
        expect(rowY).toBeGreaterThanOrEqual(0)
        await screen.mockMouse.click(1, rowY)
        expect(dialogs).toHaveLength(1)
        expect(active).toBe(dialogs[0])
        const first = await mountDialog(dialogs[0])
        try {
          const firstRaw = await first.lines()
          const firstLines = firstRaw.filter((line) => line !== "")
          expect(firstLines.slice(0, 11)).toEqual([
            "id: demo",
            "kind: feature",
            "state: doing",
            "blocked: active",
            "reason:",
            "percent: 67%",
            "- stage 6/6 - Implementation",
            "- phase 2/2",
            "- task 1/1",
            "- feedback - O:2 / A:1 / R:3",
            "alpha\\beta",
          ])
          // The decoded tab stays a tab (rendered as whitespace, never as the
          // literal `\t` escape), and the literal backslash-n stays literal.
          expect(firstLines[11]).toMatch(/^gamma\s+delta$/)
          expect(firstLines[11]).not.toContain("\\t")
          expect(firstLines[12]).toBe("keep \\n literal")
          expect(firstLines[13]).toBe("Close")

          // The Close control clears the selection and closes the host dialog;
          // the dialog content empties and the sidebar is back in front.
          const closeY = firstRaw.indexOf("Close")
          expect(closeY).toBeGreaterThanOrEqual(0)
          await first.dialogScreen.mockMouse.click(1, closeY)
          expect(clears).toBe(1)
          expect(active).toBeUndefined()
          expect((await first.lines()).join("").trim()).toBe("")
          expect(await sidebarLines()).toContain("demo (67%)")
        } finally {
          await first.dialogScreen.dispose()
        }

        // Selecting the blocked row opens its dialog with the full blocked
        // reason (the sidebar row carried only the `⛔` marker) and no plan
        // summary (`~`); the host's own close clears the selection the same
        // way.
        const blockedY = expanded.indexOf("now-blocked ~ ⛔")
        expect(blockedY).toBeGreaterThanOrEqual(0)
        await screen.mockMouse.click(1, blockedY)
        expect(dialogs).toHaveLength(2)
        const second = await mountDialog(dialogs[1])
        try {
          const secondLines = (await second.lines()).filter((line) => line !== "")
          expect(secondLines).toEqual([
            "id: now-blocked",
            "kind: feature",
            "state: now",
            "blocked: blocked by dep-one, dep-two",
            "reason: waiting on the review board and design sign-off",
            "percent: ~",
            "short body",
            "Close",
          ])
          active = undefined
          dialogs[1].onClose?.()
          expect(clears).toBe(1)
          expect((await second.lines()).join("").trim()).toBe("")
          expect(await sidebarLines()).toContain("demo (67%)")
        } finally {
          await second.dialogScreen.dispose()
        }
      } finally {
        await screen.dispose()
      }
    } finally {
      if (typeof cleanup === "function") await cleanup()
    }
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(fixture.repo), { recursive: true, force: true })
    fs.rmSync(fixture.shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: selecting a sidebar row opens the item details dialog and closing returns to the sidebar",
  sidebar_row_opens_details_dialog_and_closing_returns,
  30000,
)

async function waitUntil(predicate: () => boolean, label: string, timeoutMs = 10000): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (!predicate()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${label}`)
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
}

// The sidebar's open section, Done expansion and selected item live in the
// `apg.status` plugin's session storage memory, keyed per session. After
// opening Now, expanding Done and selecting the doing row on session `s1`, a
// session event inside the two-second refresh throttle rebuilds nothing and
// loses nothing; switching to an unseen session `s2` renders the defaults and
// records `s2`'s own state; switching back restores `s1`'s state (including the
// selected item the dialog content renders); and a refresh past the throttle
// leaves it intact. One mock storage store is shared across the plugin setup's
// renders so the persisted map is what restores state. Real I/O (scratch /tmp
// git repo + worktree, spawned shim), so opt-in suite e2e and never a real
// project (`global.constraint.no-real-project-test`).
async function sidebar_ui_state_persists_in_session_storage_memory(): Promise<void> {
  const previousBinary = process.env.APG_BINARY
  const fixture = await sidebarSummaryFixture(
    "project\tstage_number\tstage_name\ndemo\t6\tImplementation\n",
    SIDEBAR_RENDER_BACKLOG_ROWS,
  )
  const theme = { text: "#ffffff", accent: "#e08a00", info: "#00aaff" }
  try {
    process.env.APG_BINARY = fixture.shim
    const model = await buildSidebarModel({ sessionID: "s1", directory: fixture.worktree })
    expect(model.error).toBe("")
    const backlogCalls = () =>
      fs
        .readFileSync(fixture.log, "utf8")
        .split("\n")
        .filter((line) => line === "backlog list").length
    // A refresh runs `buildSidebarModel` asynchronously and writes the view
    // back after the shim returns; wait for the backlog read plus the write.
    const settledBacklogCalls = async (previous: number) => {
      await waitUntil(() => backlogCalls() > previous, "a sidebar model refresh")
      await new Promise((resolve) => setTimeout(resolve, 20))
    }

    type SidebarClaim = {
      readonly append?: string
      readonly render?: (args: { sessionID: string }) => never
    }
    interface HostDialog {
      render: () => never
      onClose?: () => void
    }
    type SidebarUiState = {
      openSection: "now" | "next" | "later"
      doneOpen: boolean
      selectedId?: string
    }
    const store: {
      view: typeof model
      sessions: Record<string, SidebarUiState>
    } = { view: model, sessions: {} }
    const claims: SidebarClaim[] = []
    const dialogs: HostDialog[] = []
    const listeners = new Map<string, () => void>()
    let active: HostDialog | undefined
    const cleanup = await tuiStatus.setup({
      theme,
      storage: {
        memory: (_key: string, _options: { initial: unknown }) => [
          store,
          async (fn: (draft: typeof store) => void) => fn(store),
        ],
      },
      data: {
        session: {
          get: (id: string) =>
            id === "s1" || id === "s2"
              ? { location: { directory: fixture.worktree } }
              : undefined,
          message: { list: () => [] },
        },
        location: { model: { list: () => [] } },
        on: (type: string, cb: () => void) => {
          listeners.set(type, cb)
          return () => {}
        },
      },
      ui: {
        dialog: {
          show: (render: () => never, onClose?: () => void) => {
            active = { render, onClose }
            dialogs.push(active)
          },
          clear: () => {
            active = undefined
          },
        },
        slot: (claim: SidebarClaim) => {
          claims.push(claim)
          return () => {}
        },
      },
    } as never)
    let s1: Awaited<ReturnType<typeof testRender>> | undefined
    let s2: Awaited<ReturnType<typeof testRender>> | undefined
    let restored: Awaited<ReturnType<typeof testRender>> | undefined
    let dialogScreen: Awaited<ReturnType<typeof testRender>> | undefined
    try {
      const content = claims.find((claim) => claim.append === "sidebar.content")
      expect(content?.render).toBeDefined()
      const render = content!.render as (args: { sessionID: string }) => never
      const linesOf = async (screen: Awaited<ReturnType<typeof testRender>>) => {
        await screen.renderOnce()
        await screen.flush()
        return screen.captureCharFrame()
          .split("\n")
          .map((line) => line.trimEnd())
      }
      const mount = async (sessionID: string) => {
        const screen = await testRender(reactiveSlotNode(render, sessionID), {
          width: 64,
          height: 24,
        })
        await linesOf(screen)
        return screen
      }
      const clickLine = async (
        screen: Awaited<ReturnType<typeof testRender>>,
        text: string,
      ) => {
        const y = (await linesOf(screen)).indexOf(text)
        expect(y).toBeGreaterThanOrEqual(0)
        await screen.mockMouse.click(1, y)
      }
      const s1SelectedFrame = [
        "Done (2)",
        "done-old",
        "done-latest",
        "Now",
        "demo (67%)",
        "- stage 6/6 - Implementation",
        "- phase 2/2",
        "- task 1/1",
        "- feedback - O:2 / A:1 / R:3",
        "now-top ~ (1) ⛔",
        "Next (2)",
        "Later (1)",
      ]
      const s2DefaultFrame = [
        "Done (2)",
        "done-latest",
        "Now",
        "Next (2)",
        "next-parent (1)",
        "next-plain",
        "Later (1)",
      ]

      // Session s1 starts on the defaults: Next open, Done collapsed, nothing selected.
      let calls = backlogCalls()
      s1 = await mount("s1")
      expect((await linesOf(s1)).slice(0, 7)).toEqual(s2DefaultFrame)
      await settledBacklogCalls(calls)

      // Expand Done, open Now, then select the doing row: its dialog opens.
      await clickLine(s1, "Done (2)")
      await clickLine(s1, "Now")
      expect((await linesOf(s1)).slice(0, 12)).toEqual(s1SelectedFrame)
      await clickLine(s1, "demo (67%)")
      expect(dialogs).toHaveLength(1)
      expect(active).toBe(dialogs[0])
      dialogScreen = await testRender(reactiveSlotNode(dialogs[0].render), {
        width: 64,
        height: 24,
      })
      expect(
        (await linesOf(dialogScreen))
          .filter((line) => line !== "")
          .slice(0, 3),
      ).toEqual(["id: demo", "kind: feature", "state: doing"])
      // The open section, Done expansion and selected id are persisted per session.
      expect(store.sessions["s1"]).toEqual({
        openSection: "now",
        doneOpen: true,
        selectedId: "demo",
      })

      // A session event inside the two-second refresh throttle starts no
      // rebuild and leaves the persisted state and rendered sidebar untouched.
      calls = backlogCalls()
      listeners.get("session.tool.called")?.()
      await new Promise((resolve) => setTimeout(resolve, 100))
      expect(backlogCalls()).toBe(calls)
      expect(store.sessions["s1"]).toEqual({
        openSection: "now",
        doneOpen: true,
        selectedId: "demo",
      })
      expect((await linesOf(s1)).slice(0, 12)).toEqual(s1SelectedFrame)
      expect(
        (await linesOf(dialogScreen))
          .filter((line) => line !== "")
          .slice(0, 1),
      ).toEqual(["id: demo"])

      // Switch to the unseen session s2 (disposing s1's screen first so only one
      // session renders at a time): it gets the defaults, and the selection does
      // not carry over.
      await s1.dispose()
      s1 = undefined
      calls = backlogCalls()
      s2 = await mount("s2")
      expect((await linesOf(s2)).slice(0, 7)).toEqual(s2DefaultFrame)
      await settledBacklogCalls(calls)
      expect(store.sessions["s2"]).toBeUndefined()
      expect((await linesOf(dialogScreen)).join("").trim()).toBe("")

      // Give s2 its own distinct state: Later open, Done still collapsed.
      await clickLine(s2, "Later (1)")
      expect((await linesOf(s2)).slice(0, 6)).toEqual([
        "Done (2)",
        "done-latest",
        "Now",
        "Next (2)",
        "Later (1)",
        "later-one",
      ])
      expect(store.sessions["s2"]).toEqual({
        openSection: "later",
        doneOpen: false,
        selectedId: undefined,
      })
      expect(store.sessions["s1"]).toEqual({
        openSection: "now",
        doneOpen: true,
        selectedId: "demo",
      })
      await s2.dispose()
      s2 = undefined

      // Switch back to s1: the stored open section, Done expansion and selected
      // item are restored, including into the dialog content's signal.
      calls = backlogCalls()
      const previousUpdatedAt = store.view.updatedAt
      restored = await mount("s1")
      expect((await linesOf(restored)).slice(0, 12)).toEqual(s1SelectedFrame)
      await waitUntil(
        () => backlogCalls() > calls && store.view.updatedAt !== previousUpdatedAt,
        "the restored session's refresh to finish",
      )
      expect(store.sessions["s1"]).toEqual({
        openSection: "now",
        doneOpen: true,
        selectedId: "demo",
      })
      expect(store.sessions["s2"]).toEqual({
        openSection: "later",
        doneOpen: false,
        selectedId: undefined,
      })
      expect(
        (await linesOf(dialogScreen))
          .filter((line) => line !== "")
          .slice(0, 1),
      ).toEqual(["id: demo"])

      // Wait out the two-second throttle, then let a session event rebuild the
      // view: the open section, Done expansion and selection still survive.
      await new Promise((resolve) => setTimeout(resolve, 2100))
      const beforePostThrottleBuild = store.view.updatedAt
      calls = backlogCalls()
      listeners.get("session.idle")?.()
      await waitUntil(
        () => backlogCalls() > calls && store.view.updatedAt !== beforePostThrottleBuild,
        "the post-throttle refresh to finish",
      )
      expect(store.sessions["s1"]).toEqual({
        openSection: "now",
        doneOpen: true,
        selectedId: "demo",
      })
      expect((await linesOf(restored)).slice(0, 12)).toEqual(s1SelectedFrame)
      expect(
        (await linesOf(dialogScreen))
          .filter((line) => line !== "")
          .slice(0, 1),
      ).toEqual(["id: demo"])
    } finally {
      if (dialogScreen) await dialogScreen.dispose()
      if (restored) await restored.dispose()
      if (s2) await s2.dispose()
      if (s1) await s1.dispose()
      if (typeof cleanup === "function") await cleanup()
    }
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(fixture.repo), { recursive: true, force: true })
    fs.rmSync(fixture.shimDir, { recursive: true, force: true })
  }
}

test.skipIf(!enabled)(
  "e2e: the sidebar open section, Done expansion and selected item persist in session storage memory across the refresh throttle and a session switch",
  sidebar_ui_state_persists_in_session_storage_memory,
  30000,
)

// `apg_backlog_complete` is a MAIN-checkout queue write: it resolves the
// registered project to its worktree (here the `main` row `apg init` records,
// whose worktree IS the scratch repo), derives the main checkout root, and runs
// `apg backlog complete <id> --merged|--dropped` there. The faked opencode 2.x
// setup captures the tool through `editor.add` and executes it twice, one item
// per reason; each item file is read back to prove the CLI wrote the reasoned
// `done` state. Real I/O (scratch /tmp repo, spawned binary, item files), so
// opt-in suite e2e against a candidate binary
// (`global.constraint.no-real-project-test`).
test.skipIf(!enabled || !binary)(
  "e2e: apg_backlog_complete lands `done` with the matching reason through the main checkout's queue",
  async () => {
    const bin = binary as string
    const previousBinary = process.env.APG_BINARY
    process.env.APG_BINARY = bin

    const repo = scratchRepo()
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-complete-home-"))
    // Keep `apg init` hermetic: pre-create the plugin dir so it never shells
    // out to `bun install`.
    fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
      recursive: true,
    })
    const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
    try {
      const run = (args: string[], cwd: string = repo) =>
        Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })

      expect(run(["init", "."]).exitCode).toBe(0)
      seedBacklogType(repo)

      // A faked plugin context: capture the tool added through `editor.add`.
      type AddedTool = {
        name?: string
        execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
      }
      const added: AddedTool[] = []
      const editor = { add: (tool: AddedTool) => added.push(tool) }
      await apgBacklogComplete.setup({
        location: { directory: repo },
        permission: { assert: async () => {} },
        tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
      } as never)
      expect(added).toHaveLength(1)
      expect(added[0].name).toBe("apg_backlog_complete")

      // Two items in the main checkout's queue (local mode: gitignored). The
      // `main` project `apg init` registered resolves back to this repo, so the
      // tool's `resolveBacklogRoot` lands the writes on `apg/backlog/` here.
      const droppedId = "suite-complete-dropped"
      const mergedId = "suite-complete-merged"
      for (const id of [droppedId, mergedId]) {
        const seeded = run([
          "backlog",
          "add",
          id,
          "--kind",
          "feature",
          "--body",
          `complete ${id}`,
          "--state",
          "now",
        ])
        if (seeded.exitCode !== 0) throw new Error(`backlog add failed: ${seeded.stderr.toString()}`)
      }

      const dropped = await added[0].execute!(
        { project: "main", id: droppedId, reason: "dropped" },
        v2Context(repo),
      )
      expect(dropped.content).toContain(`Completed backlog item \`${droppedId}\``)
      const droppedFile = fs.readFileSync(path.join(repo, "apg", "backlog", `${droppedId}.md`), "utf8")
      expect(droppedFile).toContain("state: done")
      expect(droppedFile).toContain("reason: dropped")
      expect(droppedFile).not.toContain("reason: merged")

      const merged = await added[0].execute!(
        { project: "main", id: mergedId, reason: "merged" },
        v2Context(repo),
      )
      expect(merged.content).toContain(`Completed backlog item \`${mergedId}\``)
      const mergedFile = fs.readFileSync(path.join(repo, "apg", "backlog", `${mergedId}.md`), "utf8")
      expect(mergedFile).toContain("state: done")
      expect(mergedFile).toContain("reason: merged")
      expect(mergedFile).not.toContain("reason: dropped")
    } finally {
      if (previousBinary === undefined) delete process.env.APG_BINARY
      else process.env.APG_BINARY = previousBinary
      fs.rmSync(path.dirname(repo), { recursive: true, force: true })
      fs.rmSync(home, { recursive: true, force: true })
    }
  },
  60000,
)

// `apg_backlog` is a pass-through reader: it resolves the registered project to
// its worktree, derives the main checkout root, and returns the stdout of
// `apg backlog board` / `apg backlog list` verbatim — never re-expanding a
// compact `done` row. The scratch repo's queue holds one `dropped` and one
// `merged` done item (plus a non-done item), completed through the CLI; both
// views' content equals the CLI verb's stdout byte for byte, and the compact
// done rows carry the completion reason (`reason` cell in `list`, the board
// cell in `board`) with no body. Real I/O (scratch /tmp git repo, spawned
// binary), so opt-in suite e2e against a candidate binary
// (`global.constraint.no-real-project-test`).
async function backlog_suite_tool_returns_compact_done_rows_unchanged(): Promise<void> {
  const bin = binary as string
  const previousBinary = process.env.APG_BINARY
  process.env.APG_BINARY = bin

  const repo = scratchRepo()
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-backlog-read-home-"))
  // Keep `apg init` hermetic: pre-create the plugin dir so it never shells out
  // to `bun install`.
  fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
    recursive: true,
  })
  const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
  try {
    const run = (args: string[], cwd: string = repo) =>
      Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
    const ok = (result: ReturnType<typeof run>, what: string): string => {
      if (result.exitCode !== 0) throw new Error(`${what} failed: ${result.stderr.toString()}`)
      return result.stdout.toString()
    }

    ok(run(["init", "."]), "init")
    seedBacklogType(repo)

    const droppedId = "suite-backlog-read-dropped"
    const mergedId = "suite-backlog-read-merged"
    const openId = "suite-backlog-read-open"
    const addItems: [string, string, string][] = [
      [droppedId, "now", "the dropped item body"],
      [mergedId, "now", "the merged item body"],
      [openId, "next", "the open item body"],
    ]
    for (const [id, state, body] of addItems) {
      ok(
        run(["backlog", "add", id, "--kind", "feature", "--body", body, "--state", state]),
        "backlog add",
      )
    }
    ok(run(["backlog", "complete", droppedId, "--dropped"]), "backlog complete --dropped")
    ok(run(["backlog", "complete", mergedId, "--merged"]), "backlog complete --merged")

    // The CLI verbs' stdout, trimmed exactly as `runCli` returns it.
    const cliList = ok(run(["backlog", "list"]), "backlog list").trim()
    const cliBoard = ok(run(["backlog", "board"]), "backlog board").trim()
    const listLines = cliList.split("\n")
    expect(listLines[0]).toBe("id\tkind\tstate\tblocked\treason\tbody\tdepends-on")
    // Compact `done` list rows: completion reason in `reason`, empty body and
    // empty depends-on cell. `trim()` drops the trailing tabs of the final
    // (done) row, so only the first five cells are checked and a missing
    // trailing cell counts as empty.
    const droppedRow = listLines.find((line) => line.startsWith(`${droppedId}\t`))
    const mergedRow = listLines.find((line) => line.startsWith(`${mergedId}\t`))
    expect(droppedRow).toBeDefined()
    expect(mergedRow).toBeDefined()
    expect(droppedRow!.split("\t").slice(0, 5)).toEqual([droppedId, "feature", "done", "", "dropped"])
    expect(mergedRow!.split("\t").slice(0, 5)).toEqual([mergedId, "feature", "done", "", "merged"])
    expect(droppedRow!.split("\t")[5] ?? "").toBe("")
    expect(mergedRow!.split("\t")[5] ?? "").toBe("")
    expect(droppedRow!.split("\t")[6] ?? "").toBe("")
    expect(mergedRow!.split("\t")[6] ?? "").toBe("")
    expect(cliList).toContain(`${openId}\tfeature\tnext\t\t\tthe open item body\t`)
    expect(cliList).not.toContain("the dropped item body")
    expect(cliList).not.toContain("the merged item body")
    expect(cliBoard).toContain(`  ${droppedId}\t[feature]\tdropped`)
    expect(cliBoard).toContain(`  ${mergedId}\t[feature]\tmerged`)
    expect(cliBoard).toContain(`  ${openId}\t[feature]\tthe open item body`)
    expect(cliBoard).not.toContain("the dropped item body")
    expect(cliBoard).not.toContain("the merged item body")

    // Capture the `apg_backlog` tool through its plugin setup.
    type AddedTool = {
      name?: string
      execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
    }
    const added: AddedTool[] = []
    const editor = { add: (tool: AddedTool) => added.push(tool) }
    await apgBacklog.setup({
      location: { directory: repo },
      permission: { assert: async () => {} },
      tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
    } as never)
    expect(added).toHaveLength(1)
    expect(added[0].name).toBe("apg_backlog")

    // Both views return the CLI verb's stdout verbatim; the default view is
    // `board`.
    const list = await added[0].execute!({ project: "main", view: "list" }, v2Context(repo))
    const board = await added[0].execute!({ project: "main", view: "board" }, v2Context(repo))
    const defaultBoard = await added[0].execute!({ project: "main" }, v2Context(repo))
    expect(list.content).toBe(cliList)
    expect(board.content).toBe(cliBoard)
    expect(defaultBoard.content).toBe(cliBoard)

    // The tool-returned rows are the same compact done rows: the completion
    // reason is carried through, never re-expanded to the body.
    expect(list.content).not.toContain("the dropped item body")
    expect(list.content).not.toContain("the merged item body")
    expect(board.content).not.toContain("the dropped item body")
    expect(board.content).not.toContain("the merged item body")
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    fs.rmSync(home, { recursive: true, force: true })
  }
}

test.skipIf(!enabled || !binary)(
  "e2e: apg_backlog's board and list return the same compact done rows the CLI verbs print",
  backlog_suite_tool_returns_compact_done_rows_unchanged,
  60000,
)

// `apg_backlog_block` and `apg_backlog_unblock` are MAIN-checkout queue writes:
// each resolves the registered project to its worktree (here the `main` row
// `apg init` records, whose worktree IS the scratch repo), derives the main
// checkout root, and runs `apg backlog block <id> --reason <text>` /
// `apg backlog unblock <id>` there, returning the CLI verb's stdout verbatim.
// The scratch repo's queue holds one `doing` item seeded directly (`doing` is
// claim-only through the CLI); the CLI verbs are run first to capture their
// stdout, then the tools drive the same block/unblock transitions and the item
// file is read back after each. Real I/O (scratch /tmp repo, spawned binary,
// item files), so opt-in suite e2e against a candidate binary
// (`global.constraint.no-real-project-test`).
async function backlog_suite_block_unblock_tools_forward_to_the_main_queue(): Promise<void> {
  const bin = binary as string
  const previousBinary = process.env.APG_BINARY
  process.env.APG_BINARY = bin

  const repo = scratchRepo()
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-block-unblock-home-"))
  // Keep `apg init` hermetic: pre-create the plugin dir so it never shells out
  // to `bun install`.
  fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
    recursive: true,
  })
  const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
  try {
    const run = (args: string[], cwd: string = repo) =>
      Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
    const ok = (result: ReturnType<typeof run>, what: string): string => {
      if (result.exitCode !== 0) throw new Error(`${what} failed: ${result.stderr.toString()}`)
      return result.stdout.toString()
    }

    ok(run(["init", "."]), "init")
    seedBacklogType(repo)

    const id = "suite-block-unblock"
    const reason = "waiting on design"
    const file = path.join(repo, "apg", "backlog", `${id}.md`)
    // A `doing` item is claim-only through the CLI, so seed the item file
    // directly. It is the queue's only `doing` item, so `unblock` passes the
    // single-active and dependency checks.
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, "---\nstate: doing\nrank: 10\nkind: feature\n---\nblock/unblock body\n")

    // The CLI verbs' stdout, trimmed exactly as `runCli` returns it.
    const cliBlock = ok(
      run(["backlog", "block", id, "--reason", reason]),
      "backlog block",
    ).trim()
    expect(fs.readFileSync(file, "utf8")).toContain(`blocked: reason ${reason}`)
    const cliUnblock = ok(run(["backlog", "unblock", id]), "backlog unblock").trim()
    expect(fs.readFileSync(file, "utf8")).not.toContain("blocked:")

    // A faked plugin context: capture each tool added through `editor.add`.
    type AddedTool = {
      name?: string
      execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
    }
    const capture = async (
      setup: (ctx: never) => unknown,
      name: string,
    ): Promise<AddedTool> => {
      const added: AddedTool[] = []
      const editor = { add: (tool: AddedTool) => added.push(tool) }
      await setup({
        location: { directory: repo },
        permission: { assert: async () => {} },
        tool: {
          transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor),
        },
      } as never)
      expect(added).toHaveLength(1)
      expect(added[0].name).toBe(name)
      return added[0]
    }
    const blockTool = await capture(apgBacklogBlock.setup, "apg_backlog_block")
    const unblockTool = await capture(apgBacklogUnblock.setup, "apg_backlog_unblock")

    const blocked = await blockTool.execute!({ project: "main", id, reason }, v2Context(repo))
    expect(blocked.content).toBe(cliBlock)
    const blockedFile = fs.readFileSync(file, "utf8")
    expect(blockedFile).toContain("state: doing")
    expect(blockedFile).toContain("substate: blocked")
    expect(blockedFile).toContain(`blocked: reason ${reason}`)

    const unblocked = await unblockTool.execute!({ project: "main", id }, v2Context(repo))
    expect(unblocked.content).toBe(cliUnblock)
    const activeFile = fs.readFileSync(file, "utf8")
    expect(activeFile).toContain("state: doing")
    expect(activeFile).toContain("substate: active")
    expect(activeFile).not.toContain("blocked:")
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    fs.rmSync(home, { recursive: true, force: true })
  }
}

test.skipIf(!enabled || !binary)(
  "e2e: apg_backlog_block and apg_backlog_unblock forward to the main checkout's queue",
  backlog_suite_block_unblock_tools_forward_to_the_main_queue,
  60000,
)

// `PlanPhase.completion` is ONE derived verdict, projected from the plan store:
// a phase is complete when it owns at least one task, every task is terminal
// (`done` or `cancelled`), it carries a valid `review:implementation-phase-<n>`
// stamp, and no unresolved feedback names the phase or its tasks. Never a
// recorded review: the cell is latched by a plan write and re-projected by the
// scan, so it is already current before a rescan and the scan re-projects the
// same verdict. Both suite readers — `apg_plan_phases` and the status sidebar —
// read that cell through `phaseComplete(completionCell)` with no recorded
// `status` fallback. This scenario drives a scratch /tmp repo: one phase whose
// only task is CANCELLED out under an issued implementation-phase stamp, so the
// recorded status stays `pending` while the derived verdict is `true`. The
// completing stamp persists the latch, so the tool reads `complete: yes` both
// before and after the rescan, and the post-stamp plan write is refused; after
// it the sidebar summary counts the phase and marks its line `✓`. Real I/O (a scratch
// git repo, real scans, a project worktree + registry), so opt-in suite e2e on
// scratch /tmp only (`global.constraint.no-real-project-test`).

/// One sidebar slot claim, as captured from a mocked opencode 2.x context: the
/// placement key and the `render` the host would call.
type PlanSurfaceClaim = {
  readonly append?: string
  readonly render?: (args: { sessionID: string }) => unknown
}

async function derived_completion_is_one_verdict_for_both_plan_surfaces(): Promise<void> {
  const bin = binary as string
  const previousBinary = process.env.APG_BINARY
  process.env.APG_BINARY = bin

  const repo = scratchRepo()
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-completion-home-"))
  // Keep `apg init` hermetic: pre-create the plugin dir so it never shells out
  // to `bun install`.
  fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
    recursive: true,
  })
  const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
  const project = "suite-completion"
  try {
    const run = (args: string[], cwd: string = repo) =>
      Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
    const ok = (result: ReturnType<typeof run>, what: string): string => {
      if (result.exitCode !== 0) throw new Error(`${what} failed: ${result.stderr.toString()}`)
      return result.stdout.toString()
    }
    const git = (args: string[], cwd: string = repo): string => {
      const out = Bun.spawnSync({ cmd: ["git", ...args], cwd, stdout: "pipe", stderr: "pipe" })
      if (out.exitCode !== 0) throw new Error(`git ${args.join(" ")} failed: ${out.stderr.toString()}`)
      return out.stdout.toString().trim()
    }

    ok(run(["init", "."]), "init")
    // `apg plan task add` resolves `--assigned-to` against the branch graph's
    // Agent roster and `--implements` against the durable solution layer, so
    // MAIN's scan must carry one of each — the branch DB is copied from it at
    // `project start`, and no later commit may be needed to reach them.
    fs.mkdirSync(path.join(repo, ".opencode", "agents"), { recursive: true })
    fs.writeFileSync(
      path.join(repo, ".opencode", "agents", "boundary-implementer.md"),
      "---\ndescription: the boundary e2e implementer\n---\n\n# Boundary implementer\n",
    )
    writeSpecNode(path.join(repo, "apg"), {
      layer: "solution",
      type: "component",
      name: "boundary-cmp",
      body: "The boundary component the boundary task implements.",
    })
    seedBacklogType(repo)
    // Commit the scaffold so the recorded scan matches the checkout state and
    // `project start`'s clean-default gate passes.
    git(["add", "-A"])
    git(["commit", "-q", "-m", "apg init"])
    ok(run(["scan", "."]), "scan")
    ok(
      run(["backlog", "add", project, "--kind", "feature", "--body", "claim me", "--state", "now"]),
      "backlog add",
    )
    ok(run(["project", "start", project]), "project start")
    const worktree = fs.realpathSync(path.join(repo, "apg", ".worktrees", project))

    // One phase, one task, and the task CANCELLED out — a legal terminal status
    // the implementation-phase stamp's arm demands before it issues — then the
    // valid `review:implementation-phase-1` stamp, which — with the phase's
    // non-empty task set, every task `done` or `cancelled`, and zero open
    // Feedback reviewing the phase or its tasks — persists the completion latch
    // so the phase is terminal at once. The phase-add boundary demands a current
    // `review:solution`; this fixture's base already carries the parseable
    // solution component (`boundary-cmp`) and its delta touches no global node,
    // so `global_delta_touched` is false and no `review:global` is issued here.
    issueStamp(bin, worktree, env, project, "review:solution", "solution-reviewer")
    ok(
      run(
        [
          "plan",
          "phase",
          "add",
          project,
          "1",
          "--title",
          "Boundary",
          "--deliverable",
          "the boundary deliverable",
        ],
        worktree,
      ),
      "plan add phase",
    )
    // The add landed `phase-1.jsonl`, so the skeleton name covers it and the
    // first task into the still-empty phase is admitted.
    issueStamp(bin, worktree, env, project, "review:plan-skeleton", "plan-review")
    ok(
      run(
        [
          "plan",
          "task",
          "add",
          project,
          "1",
          "1",
          "--title",
          "the cancelled task",
          "--assigned-to",
          "agent.boundary-implementer",
          "--implements",
          "solution.component.boundary-cmp",
        ],
        worktree,
      ),
      "plan add task",
    )
    // The stamp's arm needs every member terminal, so the cancel lands first;
    // `planned → cancelled` is admitted with no predecessor (only
    // `planned → started` sits behind phase 4's first-start arm).
    ok(
      run(["plan", "task", "status", project, `${project}/plan.phase-01.task-1`, "cancelled"], worktree),
      "plan cancel",
    )
    const stamp = Bun.spawnSync({
      cmd: [bin, "plan", "stamp", project, "review:implementation-phase-1"],
      cwd: worktree,
      env: { ...env, APG_CALLER_AGENT: "agent.implementation-phase-reviewer" },
      stdout: "pipe",
      stderr: "pipe",
    })
    if (stamp.exitCode !== 0) {
      throw new Error(`stamp review:implementation-phase-1 failed: ${stamp.stderr.toString()}`)
    }
    // The valid `review:implementation-phase-1` stamp — with the phase's
    // non-empty task set, every task `done` or `cancelled`, and zero open
    // Feedback reviewing the phase or its tasks — persisted the latch, so phase 1
    // is terminal at once: a further plan write is refused, naming the stored
    // completion latch.
    const refusedUpdate = run(
      ["plan", "phase", "update", project, "1", "--title", "Boundary"],
      worktree,
    )
    expect(refusedUpdate.exitCode).not.toBe(0)
    const refusedStderr = refusedUpdate.stderr.toString()
    expect(refusedStderr).toContain("is complete (terminal)")
    expect(refusedStderr).toContain("stored completion latch is set")

    // The `apg_plan_phases` tool, captured through its plugin `setup`.
    type AddedTool = {
      name?: string
      execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
    }
    const added: AddedTool[] = []
    const editor = { add: (tool: AddedTool) => added.push(tool) }
    await apgPlanPhases.setup({
      location: { directory: repo },
      permission: { assert: async () => {} },
      tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
    } as never)
    expect(added).toHaveLength(1)
    expect(added[0].name).toBe("apg_plan_phases")

    // BEFORE the rescan: every plan write re-projects the derived verdict, so
    // the tool already reports the phase complete while its recorded status
    // stays `pending`.
    const before = await added[0].execute!({ project }, v2Context(repo))
    expect(before.content).toContain(`Phase 1 — Boundary (${project}/plan.phase-01)`)
    expect(before.content).toContain("  complete: yes")

    // Real branch work moves HEAD off the recorded scan, so the rescan runs the
    // pipeline's ingest, which re-projects the same verdict.
    fs.writeFileSync(
      path.join(worktree, "pkg", "a.go"),
      "package pkg\n\n// A is a struct.\ntype A struct {\n\tX int\n}\n\n// Leaf returns 1.\nfunc Leaf() int { return 1 }\n\n// More returns 2.\nfunc More() int { return 2 }\n",
    )
    git(["add", "pkg/a.go"], worktree)
    git(["commit", "-q", "-m", "branch work"], worktree)
    ok(run(["scan", "."], worktree), "rescan")

    // AFTER the scan the tool reports phase health from the projected `completion`
    // cell alone: the valid `review:implementation-phase-1` stamp — with the
    // phase's non-empty task set, every task `done` or `cancelled`, and zero open
    // Feedback reviewing the phase or its tasks — persisted the latch, so the
    // pre-rescan and post-rescan verdicts agree — `complete: yes` and the
    // `implementation review` stage — even though the phase's recorded status
    // never left `pending`.
    const after = await added[0].execute!({ project }, v2Context(repo))
    expect(after.content).toContain(`Phase 1 — Boundary (${project}/plan.phase-01)`)
    expect(after.content).toContain("  complete: yes")
    expect(after.content).not.toContain("  review:")
    expect(after.content).toContain("  stage: implementation review — 1/1 tasks done")
    expect(after.content).not.toContain("!! complete but under review")

    // The one verdict at its source: the projected column is `true` while the
    // recorded status stays `pending`, so both readers below read the derived
    // verdict rather than the status.
    const context: ToolContext = { ...v2Context(repo), projectName: project, worktree }
    const cells = csvToRows(
      await runCypher(
        context,
        `MATCH (pp:PlanPhase) WHERE pp.fqn STARTS WITH ${lit(`${project}/plan.phase-`)} RETURN pp.number, pp.status, pp.completion`,
      ),
    )
    expect(cells.slice(1)).toEqual([["1", "pending", "true"]])

    // The status sidebar's model reads the same column: one complete phase, its
    // single cancelled task counted terminal, nothing planned, `verify ready`.
    const model = await buildSidebarModel({ sessionID: "s1", directory: worktree })
    expect(model.error).toBe("")
    expect(model.project).toBe(project)
    expect(model.phases).toEqual([
      { number: 1, title: "Boundary", status: "pending", complete: true, tasks: 1, done: 1 },
    ])
    expect(model.plan).toEqual({ phases: 1, tasks: 1, done: 1 })
    expect(model.planned).toBe(0)
    expect(model.verify).toBe("ready")

    // The sidebar's sections, rendered through the dependency's own headless
    // OpenTUI renderer: Done/Now/Next/Later top to bottom with Next open by
    // default, and expanding Now shows the project row's 100% derived from the
    // complete phase's terminal task.
    const claims: PlanSurfaceClaim[] = []
    const view = { view: model }
    const cleanup = await tuiStatus.setup({
      storage: {
        memory: (_key: string, _options: { initial: unknown }) => [
          view,
          async (fn: (draft: typeof view) => void) => fn(view),
        ],
      },
      data: { session: { get: () => undefined }, on: () => () => {} },
      ui: {
        slot: (claim: PlanSurfaceClaim) => {
          claims.push(claim)
          return () => {}
        },
      },
    } as never)
    try {
      const content = claims.find((claim) => claim.append === "sidebar.content")
      expect(content?.render).toBeDefined()
      // `never` keeps the captured render assignable to `testRender`'s
      // `() => JSX.Element` without naming the JSX namespace from a `.ts` file.
      const render = content!.render as (args: { sessionID: string }) => never
      const screen = await testRender(reactiveSlotNode(render), { width: 64, height: 24 })
      try {
        // The mount schedules the first frame; force it settled before reading
        // the presented character frame.
        await screen.renderOnce()
        await screen.flush()
        const lines = screen
          .captureCharFrame()
          .split("\n")
          .map((line) => line.trimEnd())
        expect(lines.slice(0, 4)).toEqual(["Done (0)", "Now", "Next (0)", "Later (0)"])
        // Expand Now: the project's doing row carries the 100% progress of the
        // complete phase's one terminal (cancelled) task.
        const nowY = lines.indexOf("Now")
        await screen.mockMouse.click(1, nowY)
        await screen.renderOnce()
        await screen.flush()
        const expanded = screen
          .captureCharFrame()
          .split("\n")
          .map((line) => line.trimEnd())
        expect(expanded).toContain(`${project} (100%)`)
      } finally {
        await screen.dispose()
      }
    } finally {
      if (typeof cleanup === "function") await cleanup()
    }
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    fs.rmSync(home, { recursive: true, force: true })
  }
}

test.skipIf(!enabled || !binary)(
  "e2e: the scan-projected phase completion is the one verdict apg_plan_phases and the status sidebar both read",
  derived_completion_is_one_verdict_for_both_plan_surfaces,
  120000,
)

// The `apg project data <project>` read is the suite's staged-flow stage
// source: the exact TSV header `project`, `stage_number`, `stage_name` and one
// data row. A fresh worktree carries no change-set data, so both stage cells
// are empty; once the spec tier's review stamps are current, with no plan
// phases, the derived stage is 4/6, Plan Skeleton. The `apg_project` tool's
// `data` action parses the same live read through `parseProjectData` into
// `{ project, stageNumber, stageName }`. Real I/O (scratch /tmp git repo,
// spawned candidate binary), so opt-in suite e2e and never a real project
// (`global.constraint.no-real-project-test`).
async function project_data_pins_the_staged_flow_stage_format(): Promise<void> {
  const bin = binary as string
  const previousBinary = process.env.APG_BINARY
  process.env.APG_BINARY = bin

  const repo = scratchRepo()
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "apg-suite-project-data-home-"))
  // Keep `apg init` hermetic: pre-create the plugin dir so it never shells out
  // to `bun install`.
  fs.mkdirSync(path.join(home, ".config", "opencode", "node_modules", "@opencode", "plugin"), {
    recursive: true,
  })
  const env = { ...process.env, HOME: home, APG_CALLER_SESSION: "s1" }
  const project = "suite-project-data"
  try {
    const run = (args: string[], cwd: string = repo) =>
      Bun.spawnSync({ cmd: [bin, ...args], cwd, env, stdout: "pipe", stderr: "pipe" })
    const ok = (result: ReturnType<typeof run>, what: string): string => {
      if (result.exitCode !== 0) throw new Error(`${what} failed: ${result.stderr.toString()}`)
      return result.stdout.toString()
    }
    const git = (args: string[], cwd: string = repo): string => {
      const out = Bun.spawnSync({ cmd: ["git", ...args], cwd, stdout: "pipe", stderr: "pipe" })
      if (out.exitCode !== 0) throw new Error(`git ${args.join(" ")} failed: ${out.stderr.toString()}`)
      return out.stdout.toString().trim()
    }

    ok(run(["init", "."]), "init")
    // One node per spec tier: the CLI stamp issuer's artifact guard demands the
    // reviewed tier's layer holds at least one node.
    writeSpecNode(path.join(repo, "apg"), {
      layer: "requirements",
      type: "requirement",
      name: "data-req",
      body: "The project-data read reports the staged-flow stage.",
    })
    writeSpecNode(path.join(repo, "apg"), {
      layer: "domain",
      type: "value",
      name: "data-value",
      body: "The staged-flow stage format contract.",
    })
    writeSpecNode(path.join(repo, "apg"), {
      layer: "solution",
      type: "component",
      name: "data-cmp",
      body: "The component the project-data read realises.",
    })
    seedBacklogType(repo)
    // Commit the scaffold so the recorded scan matches the checkout state and
    // `project start`'s clean-default gate passes.
    git(["add", "-A"])
    git(["commit", "-q", "-m", "apg init"])
    ok(run(["scan", "."]), "scan")
    ok(
      run(["backlog", "add", project, "--kind", "feature", "--body", "claim me", "--state", "now"]),
      "backlog add",
    )
    ok(run(["project", "start", project]), "project start")
    const worktree = fs.realpathSync(path.join(repo, "apg", ".worktrees", project))

    // No change-set data in the fresh worktree: the fixed header and one data
    // row with both stage cells empty — never a fabricated stage.
    expect(ok(run(["project", "data", project]), "project data")).toBe(
      `project\tstage_number\tstage_name\n${project}\t\t\n`,
    )

    // The suite tool's `data` action parses the same live read through
    // `parseProjectData`: the empty stage cells are null fields, never a
    // fabricated default.
    type AddedTool = {
      name?: string
      execute?: (input: unknown, context: ToolContext) => Promise<{ content: string }>
    }
    const added: AddedTool[] = []
    const editor = { add: (tool: AddedTool) => added.push(tool) }
    await apgProject.setup({
      location: { directory: repo },
      permission: { assert: async () => {} },
      tool: { transform: async (fn: (e: { add: (tool: AddedTool) => void }) => void) => void fn(editor) },
    } as never)
    expect(added).toHaveLength(1)
    expect(added[0].name).toBe("apg_project")

    const empty = await added[0].execute!({ project, action: "data" }, v2Context(repo))
    expect(empty.content).toBe(JSON.stringify({ project, stageNumber: null, stageName: null }))

    // The spec tier's current review stamps — all green, with no plan phases —
    // derive stage 4/6, Plan Skeleton.
    issueStamp(bin, worktree, env, project, "lint:requirements", "requirements-reviewer")
    issueStamp(bin, worktree, env, project, "review:requirements", "requirements-reviewer")
    issueStamp(bin, worktree, env, project, "lint:domain", "domain-reviewer")
    issueStamp(bin, worktree, env, project, "review:domain", "domain-reviewer")
    issueStamp(bin, worktree, env, project, "lint:solution", "solution-reviewer")
    issueStamp(bin, worktree, env, project, "review:solution", "solution-reviewer")

    expect(ok(run(["project", "data", project]), "project data")).toBe(
      `project\tstage_number\tstage_name\n${project}\t4\tPlan Skeleton\n`,
    )

    // The same derived stage through the tool: the parsed stage row.
    const derived = await added[0].execute!({ project, action: "data" }, v2Context(repo))
    expect(derived.content).toBe(JSON.stringify({ project, stageNumber: 4, stageName: "Plan Skeleton" }))
  } finally {
    if (previousBinary === undefined) delete process.env.APG_BINARY
    else process.env.APG_BINARY = previousBinary
    fs.rmSync(path.dirname(repo), { recursive: true, force: true })
    fs.rmSync(home, { recursive: true, force: true })
  }
}

test.skipIf(!enabled || !binary)(
  "e2e: apg project data pins the project-data staged-flow stage format",
  project_data_pins_the_staged_flow_stage_format,
  60000,
)
