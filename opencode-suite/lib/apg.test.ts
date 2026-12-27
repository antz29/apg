// Unit tests for the shared suite plumbing (`opencode-suite/lib/apg.ts`).
//
// Runner: `bun test` (opencode-suite is a Bun package — `apg.ts` uses `Bun.$`
// in `runCypher`/`runCli`). Only the side-effect-free helpers are exercised
// here; the subprocess/fs paths are covered by the opt-in boundary e2e.
import { test, expect } from "bun:test"

import {
  type ToolContext,
  type SessionLookup,
  lit,
  csvToRows,
  projectOf,
  codeTypeCondition,
  noteIfEmpty,
  isQueryError,
  expectQueryOk,
  mainAnchoredResource,
  resolveProjectPath,
  findSymbolRebaseColumns,
  fsScopeDecision,
  sessionAncestors,
  SESSION_ANCESTOR_MAX_DEPTH,
  NO_DB_ERROR,
  QUERY_FAILED_PREFIX,
} from "./apg.ts"

// Every registered suite tool takes a REQUIRED registered `project` name and no
// `directory` selector. The full roster is imported so the contract is pinned
// tool by tool, not sampled.
import apgScan from "../tools/apg_scan.ts"
import apgQuery from "../tools/apg_query.ts"
import apgFindSymbol from "../tools/apg_find_symbol.ts"
import apgModules from "../tools/apg_modules.ts"
import apgModuleFiles from "../tools/apg_module_files.ts"
import apgModuleStructs from "../tools/apg_module_structs.ts"
import apgFileUnits from "../tools/apg_file_units.ts"
import apgFilePath from "../tools/apg_file_path.ts"
import apgMethods from "../tools/apg_methods.ts"
import apgStruct from "../tools/apg_struct.ts"
import apgCallers from "../tools/apg_callers.ts"
import apgCallees from "../tools/apg_callees.ts"
import apgUses from "../tools/apg_uses.ts"
import apgUnresolved from "../tools/apg_unresolved.ts"
import apgHunk from "../tools/apg_hunk.ts"
import apgProject from "../tools/apg_project.ts"
import { startArgv } from "../tools/apg_project.ts"
import apgNode from "../tools/apg_node.ts"
import apgEdge from "../tools/apg_edge.ts"
import apgPlanAdd from "../tools/apg_plan_add.ts"
import apgPlan from "../tools/apg_plan.ts"
import apgPlanPhases from "../tools/apg_plan_phases.ts"
import apgPlanTasks from "../tools/apg_plan_tasks.ts"
import apgPlanVerify from "../tools/apg_plan_verify.ts"
import apgPlanDone from "../tools/apg_plan_done.ts"
import apgPlanStart from "../tools/apg_plan_start.ts"
import apgPlanCancel from "../tools/apg_plan_cancel.ts"
import apgPlanRender from "../tools/apg_plan_render.ts"
import apgPlanNote from "../tools/apg_plan_note.ts"
import apgReview from "../tools/apg_review.ts"
import apgReviewAdd from "../tools/apg_review_add.ts"
import apgReviewAction from "../tools/apg_review_action.ts"
import apgReviewResolve from "../tools/apg_review_resolve.ts"
import apgReviewReject from "../tools/apg_review_reject.ts"
import apgSpecLint from "../tools/apg_spec_lint.ts"
import apgRm from "../tools/apg_rm.ts"
import apgMv from "../tools/apg_mv.ts"
import apgCp from "../tools/apg_cp.ts"
import apgBacklog from "../tools/apg_backlog.ts"
import apgBacklogAdd from "../tools/apg_backlog_add.ts"
import apgBacklogMove from "../tools/apg_backlog_move.ts"
import apgBacklogUpdate from "../tools/apg_backlog_update.ts"
import apgBacklogRm from "../tools/apg_backlog_rm.ts"
import apgBacklogPromote from "../tools/apg_backlog_promote.ts"
import apgBacklogComplete from "../tools/apg_backlog_complete.ts"
import apgBacklogBlock from "../tools/apg_backlog_block.ts"
import apgBacklogUnblock from "../tools/apg_backlog_unblock.ts"
import apgBacklogArchive from "../tools/apg_backlog_archive.ts"
import apgBacklogPrune from "../tools/apg_backlog_prune.ts"

test("lit single-quotes and escapes \\ ' \" and newlines", () => {
  expect(lit("plain")).toBe("'plain'")
  expect(lit("a'b")).toBe("'a\\'b'")
  expect(lit('a"b')).toBe("'a\\\"b'")
  expect(lit("a\\b")).toBe("'a\\\\b'")
  expect(lit("a\nb")).toBe("'a\\nb'")
  expect(lit("a\rb")).toBe("'a\\rb'")
})

test("codeTypeCondition is empty for all/default and a quoted predicate otherwise", () => {
  expect(codeTypeCondition("n")).toBe("")
  expect(codeTypeCondition("n", "all")).toBe("")
  expect(codeTypeCondition("n", "test")).toBe("n.code_type = 'test'")
})

test("projectOf extracts the project prefix from a plan-family FQN", () => {
  expect(projectOf("proj/plan.phase-01")).toBe("proj")
  expect(projectOf("proj/feedback-1")).toBe("proj")
  expect(projectOf("requirements.requirement.x")).toBe(null)
})

test("csvToRows parses a header + rows with quoted fields", () => {
  expect(csvToRows("a,b\n1,2\n")).toEqual([
    ["a", "b"],
    ["1", "2"],
  ])
  expect(csvToRows('a,b\n"x,y",z\n')).toEqual([
    ["a", "b"],
    ["x,y", "z"],
  ])
  expect(csvToRows('a\n"he said ""hi"""\n')).toEqual([["a"], ['he said "hi"']])
})

test("isQueryError / expectQueryOk guard the two runCypher failure signals", () => {
  expect(isQueryError(NO_DB_ERROR)).toBe(true)
  expect(isQueryError(`${QUERY_FAILED_PREFIX} (exit 1):boom`)).toBe(true)
  expect(isQueryError("a,b\n1,2")).toBe(false)
  expect(() => expectQueryOk(NO_DB_ERROR)).toThrow()
  expect(expectQueryOk("a\n1")).toBe("a\n1")
})

test("noteIfEmpty appends only when there are no data rows", () => {
  expect(noteIfEmpty("headers\n", "(none)")).toBe("headers\n\n(none)")
  expect(noteIfEmpty("headers\nrow\n", "(none)")).toBe("headers\nrow\n")
})

// The pure stored<->absolute conversion. No fs, no subprocess, no apg spawn —
// `resolveProjectPath` is a path spelling transform only.
test("resolveProjectPath maps a stored repo-relative identity to an absolute path", () => {
  const dir = "/home/u/repo"
  expect(resolveProjectPath(dir, "src/a.rs")).toBe("/home/u/repo/src/a.rs")
  expect(resolveProjectPath(dir, "pkg/sub/b.go")).toBe("/home/u/repo/pkg/sub/b.go")
})

test("resolveProjectPath recognizes an already-absolute input and maps it back to the stored value", () => {
  const dir = "/home/u/repo"
  expect(resolveProjectPath(dir, "/home/u/repo/src/a.rs")).toBe("src/a.rs")
  // An absolute path outside the project dir has no stored spelling: unchanged.
  expect(resolveProjectPath(dir, "/elsewhere/a.rs")).toBe("/elsewhere/a.rs")
  // The empty cell (an absent path column) passes through.
  expect(resolveProjectPath(dir, "")).toBe("")
})

test("resolveProjectPath round-trips in both directions", () => {
  const dir = "/home/u/repo"
  const stored = "src/deep/a.rs"
  const absolute = "/home/u/repo/src/deep/a.rs"
  expect(resolveProjectPath(dir, resolveProjectPath(dir, stored))).toBe(stored)
  expect(resolveProjectPath(dir, resolveProjectPath(dir, absolute))).toBe(absolute)
})

// `apg_find_symbol` is the one curated tool whose identity cell is
// kind-dependent — a File row's fqn (column 1) is its path, a symbol row's fqn
// is a symbol name and its path (column 2) is the path. The selector must pick
// the identity cell per kind, never blind-rebase column 1 (which would join a
// symbol name under the project dir).
test("findSymbolRebaseColumns rebases a File's fqn but a symbol's path", () => {
  // kind, n.fqn, n.path, start, end
  expect(findSymbolRebaseColumns(["File", "src/a.rs", "", "1", "9"])).toEqual([1, 2])
  expect(findSymbolRebaseColumns(["Struct", "pkg.A", "src/a.go", "1", "5"])).toEqual([2])
  expect(findSymbolRebaseColumns(["Function", "pkg.Leaf", "src/a.go", "7", "9"])).toEqual([2])
  // Module/UnresolvedTarget carry neither cell; the path column is a no-op.
  expect(findSymbolRebaseColumns(["Module", "go.example/repo", "", "", ""])).toEqual([2])
})

// The failure this fixes: a blind column rebase of a symbol fqn would turn
// `pkg.A` into `<projectDir>/pkg.A` (a path that does not exist). The selector
// must never rebase column 1 for a non-File row.
test("findSymbolRebaseColumns does not turn a symbol fqn into a path", () => {
  const symbol = ["Struct", "pkg.A", "pkg/a.go", "1", "5"]
  expect(findSymbolRebaseColumns(symbol)).not.toContain(1)
  const file = ["File", "pkg/a.go", "", "1", "9"]
  expect(findSymbolRebaseColumns(file)).toContain(1)
})

// The V2 fs-scope decision. `fsScopeDecision` does not re-derive an agent's
// edit grants (the retired `editAllowGlobs` parser): it asserts an operation's
// resolved path(s) through opencode 2.x's permission engine
// (`ctx.permission.assert`, the `edit` action) and reduces the outcome to
// `{ allowed, reason }`.
//
// TIER: in production the decision's frame does real I/O — `mainCheckoutRoot`
// shells `git rev-parse` and `canonicalPath` calls `realpathSync` — so the REAL
// frame is covered only by the opt-in boundary e2e. Here the same decision is
// driven with the injected PURE frame (`pureFrame`: a fixed root resolver plus an
// identity canonicaliser) and a stubbed `permission.assert`, which makes this
// file's `fsScopeDecision` coverage INT — two units wired (the decision over
// `mainAnchoredResource`, plus the rule-set stub) — kept pure precisely by the
// seam. `mainAnchoredResource` alone is the pure unit tier.
//
// `permission.assert` is never imported from `@opencode/plugin` here: it is a
// structurally-typed `{ assert }` seam the tools pass through, so a stub models
// opencode's decision (resolve = allow, reject = deny) with no live opencode 2.x.

/** A faked opencode 2.x tool-executor context — the V2 shape
 *  `{ agent, sessionID, messageID, id }` (no V1 `directory`/`worktree`). */
function v2Context(overrides: Partial<ToolContext> = {}): ToolContext {
  return { agent: "implementer", sessionID: "s1", messageID: "m1", id: "c1", ...overrides }
}

/** The pure frame `fsScopeDecision` takes as its injectable seam: a fixed root
 *  resolver plus an identity canonicaliser (its inputs are already canonical).
 *  The real default resolves the root with `git rev-parse` and canonicalises
 *  through `realpathSync` — real I/O — so injecting this stand-in is what keeps
 *  these int-tier cases pure. */
const FIXED_ROOT = "/repo"
const pureFrame = {
  resolveRoot: async () => FIXED_ROOT,
  canonicalise: (p: string) => p,
}

/** A stubbed `ctx.permission` whose single `assert` either resolves (allow) or
 *  throws/rejects the given error (deny), capturing every args object it was
 *  called with so a test can assert on the constructed call. */
function stubPermission(reject?: unknown): {
  permission: { assert: (args: unknown) => Promise<void> }
  calls: unknown[]
} {
  const calls: unknown[] = []
  const permission = {
    assert: async (args: unknown): Promise<void> => {
      calls.push(args)
      if (reject !== undefined) throw reject
    },
  }
  return { permission, calls }
}

/** An opencode edit rule: `{ action, resource, effect }`, evaluated in order. */
interface ScopeRule {
  action: string
  resource: string
  effect: "allow" | "deny" | "ask"
}

/** Whole-resource glob match: `*` spans `/` (zero or more), `?` is exactly one
 *  character; backslashes normalise to `/`. No prefix or substring magic — the
 *  pattern must match the ENTIRE resource. */
function scopeRuleMatches(pattern: string, resource: string): boolean {
  const source = pattern
    .replace(/\\/g, "/")
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*/g, ".*")
    .replace(/\?/g, ".")
  return new RegExp(`^${source}$`).test(resource.replace(/\\/g, "/"))
}

/** A stubbed `ctx.permission` that models opencode's edit decision over an
 *  ORDERED rule list in TWO stages: per resource the LAST rule whose action AND
 *  resource patterns both match (whole-string, `*`/`?` wildcards) wins and no
 *  match falls back to `ask` (never allow), then across the resources of ONE
 *  call any `deny` -> deny, else any `ask` -> ask, else allow. A later specific
 *  `allow` therefore overrides an earlier broad `*` `deny` — the any-deny
 *  precedence exists only across resources, never across rules. `allow`
 *  resolves; `deny`/`ask` throw an Error naming the offending resource so
 *  `fsScopeDecision` reduces it to `{ allowed: false, reason }`. */
function scopeRulePermission(rules: readonly ScopeRule[]): {
  permission: { assert: (args: unknown) => Promise<void> }
  calls: unknown[]
} {
  const calls: unknown[] = []
  const permission = {
    assert: async (args: unknown): Promise<void> => {
      calls.push(args)
      const { action, resources } = args as { action: string; resources: readonly string[] }
      // Stage 1 — per resource, the last rule whose action and resource
      // patterns both match wins.
      const effects = resources.map((resource) => {
        let effect: ScopeRule["effect"] = "ask"
        for (const rule of rules) {
          if (scopeRuleMatches(rule.action, action) && scopeRuleMatches(rule.resource, resource)) effect = rule.effect
        }
        return effect
      })
      // Stage 2 — across this call's resources only.
      const refusal = effects.includes("deny") ? "deny" : effects.includes("ask") ? "ask" : null
      if (refusal === null) return
      const hit = resources[effects.indexOf(refusal)]
      throw new Error(refusal === "deny" ? `path denied: ${hit}` : `path asks for approval: ${hit}`)
    },
  }
  return { permission, calls }
}

// ORDERED RULES — the two-stage edit decision `scopeRulePermission` models.

test("scopeRulePermission lets a later worktree allow override the broad `*` deny and rejects its absolute spelling", async () => {
  // This repo's core-implementer grant shape: the real base policy allows
  // everything, then the agent denies all edits and allows the worktree globs.
  // The later, more specific allow must win — a deny-wins-over-the-rule-list
  // implementation refuses the worktree path here.
  const { permission, calls } = scopeRulePermission([
    { action: "*", resource: "*", effect: "allow" },
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "apg/.worktrees/*/**", effect: "allow" },
  ])
  const anchored = "apg/.worktrees/fs-scope-frame/opencode-suite/lib/apg.test.ts"
  await permission.assert({ action: "edit", resources: [anchored] })
  expect(calls).toHaveLength(1)

  // The SAME file in its absolute spelling matches neither pattern as written
  // (the allow is worktree-relative), so it falls through to the base allow and
  // the broad edit deny — main-anchoring the resource is what makes the
  // override possible.
  await expect(
    permission.assert({ action: "edit", resources: [`/repo/${anchored}`] }),
  ).rejects.toThrow(`path denied: /repo/${anchored}`)

  // A resource matched ONLY by the base rule resolves: no edit rule matches
  // `read`, so the base `*`/`*` allow decides — exact action equality would
  // fall back to `ask`.
  await permission.assert({ action: "read", resources: ["docs/readme.txt"] })
})

test("scopeRulePermission asks on no match and refuses a call when ANY resource is denied", async () => {
  // No matching rule is `ask` — never allow.
  const noMatch = scopeRulePermission([{ action: "edit", resource: "src/**", effect: "allow" }])
  await expect(
    noMatch.permission.assert({ action: "edit", resources: ["apg/notes.md"] }),
  ).rejects.toThrow("path asks for approval: apg/notes.md")

  // Stage 2 is across the resources of ONE call: an allowed source plus a denied
  // destination refuses the whole operation, even though the two verdicts come
  // from different rules and the broad deny comes FIRST in the list.
  const { permission } = scopeRulePermission([
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "src/**", effect: "allow" },
  ])
  await expect(
    permission.assert({ action: "edit", resources: ["src/a.rs", "outside/b.rs"] }),
  ).rejects.toThrow("path denied: outside/b.rs")
  await permission.assert({ action: "edit", resources: ["src/a.rs", "src/b.rs"] })
})

// FAIL-CLOSED — no permission surface, or one whose `assert` is not a function.

test("fsScopeDecision fail-closes when the permission surface is absent", async () => {
  const ctx = v2Context()
  const missing = await fsScopeDecision(undefined, ctx, ["/repo/src/a.rs"])
  expect(missing.allowed).toBe(false)
  expect(missing.reason).toContain("opencode permission surface unavailable")
})

test("fsScopeDecision fail-closes when permission.assert is undefined", async () => {
  const noAssert = {
    assert: undefined as unknown as (args: unknown) => Promise<void>,
  }
  const d = await fsScopeDecision(noAssert, v2Context(), ["/repo/src/a.rs"])
  expect(d.allowed).toBe(false)
  expect(d.reason).toContain("opencode permission surface unavailable")
})

// ALLOW / DENY — the assert outcome reduced to the decision. Every case injects
// `pureFrame`, so no case reaches the real frame's fs/git I/O.

test("fsScopeDecision allows when permission.assert resolves", async () => {
  const { permission } = stubPermission()
  const d = await fsScopeDecision(permission, v2Context(), ["/repo/src/a.rs"], undefined, pureFrame)
  expect(d.allowed).toBe(true)
  expect(d.reason).toBe(null)
})

test("fsScopeDecision refuses with the thrown error's message", async () => {
  const { permission } = stubPermission(new Error("path is outside the granted scope"))
  const d = await fsScopeDecision(permission, v2Context(), ["/repo/src/a.rs"], undefined, pureFrame)
  expect(d.allowed).toBe(false)
  expect(d.reason).toBe("path is outside the granted scope")
})

test("fsScopeDecision extracts reason from a rejection carrying only a reason field", async () => {
  // A rejected permission prompt surfaces as a Tool.Error-shaped object whose
  // refusal lives on `reason`, not `message`.
  const { permission } = stubPermission({ reason: "denied by the user prompt" })
  const d = await fsScopeDecision(permission, v2Context(), ["/repo/src/a.rs"], undefined, pureFrame)
  expect(d.allowed).toBe(false)
  expect(d.reason).toBe("denied by the user prompt")
})

test("fsScopeDecision refuses a rejected promise (async deny)", async () => {
  const permission = {
    assert: (_args: unknown): Promise<void> => Promise.reject(new Error("async deny")),
  }
  const d = await fsScopeDecision(permission, v2Context(), ["/repo/src/a.rs"], undefined, pureFrame)
  expect(d.allowed).toBe(false)
  expect(d.reason).toBe("async deny")
})

// ASSERT-ARGS CONSTRUCTION — the call built from the V2 context.

test("fsScopeDecision builds the assert args from the V2 context", async () => {
  const ctx = v2Context({ agent: "implementer", sessionID: "s1", messageID: "m1", id: "c1" })
  const { permission, calls } = stubPermission()
  await fsScopeDecision(
    permission,
    ctx,
    ["/repo/src/a.rs", "/repo/src/b.rs"],
    undefined,
    pureFrame,
  )

  expect(calls).toHaveLength(1)
  const args = calls[0] as Record<string, unknown>
  expect(args.action).toBe("edit")
  // The resources the frame rebuilds are MAIN-ANCHORED, not the absolute inputs.
  expect(args.resources).toEqual(["src/a.rs", "src/b.rs"])
  expect(args.sessionID).toBe("s1")
  const source = args.source as Record<string, unknown>
  expect(source.type).toBe("tool")
  expect(source.messageID).toBe("m1")
  expect(source.id).toBe("c1")
  expect(args.agent).toBe("implementer")
  expect("save" in args).toBe(false)
})

test("fsScopeDecision omits agent when the context agent is empty", async () => {
  // An absent agent lets opencode default to the session's agent.
  const { permission, calls } = stubPermission()
  await fsScopeDecision(permission, v2Context({ agent: "" }), ["/repo/src/a.rs"], undefined, pureFrame)
  const args = calls[0] as Record<string, unknown>
  expect("agent" in args).toBe(false)
})

test("fsScopeDecision omits save when absent or empty", async () => {
  const absent = stubPermission()
  await fsScopeDecision(absent.permission, v2Context(), ["/repo/src/a.rs"], undefined, pureFrame)
  expect("save" in (absent.calls[0] as Record<string, unknown>)).toBe(false)

  const empty = stubPermission()
  await fsScopeDecision(empty.permission, v2Context(), ["/repo/src/a.rs"], [], pureFrame)
  expect("save" in (empty.calls[0] as Record<string, unknown>)).toBe(false)
})

// MULTI-RESOURCE (mv/cp both-paths) — BOTH paths in ONE assert call, so a denied
// source OR a denied destination refuses the whole operation. The rule sets make
// the anchoring observable: the decision asserts `src/a.rs` / `dst/b.rs`, which
// the `src/**` / `dst/**` allows match (an absolute spelling would not).

test("fsScopeDecision asserts both mv/cp paths in one anchored call and allows when neither is denied", async () => {
  const { permission, calls } = scopeRulePermission([
    { action: "*", resource: "*", effect: "allow" },
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "src/**", effect: "allow" },
    { action: "edit", resource: "dst/**", effect: "allow" },
  ])
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/repo/src/a.rs", "/repo/dst/b.rs"],
    undefined,
    pureFrame,
  )
  expect(d.allowed).toBe(true)
  expect(d.reason).toBe(null)
  expect(calls).toHaveLength(1)
  expect((calls[0] as Record<string, unknown>).resources).toEqual(["src/a.rs", "dst/b.rs"])
})

test("fsScopeDecision refuses when a mv/cp SOURCE is denied", async () => {
  const { permission, calls } = scopeRulePermission([
    { action: "*", resource: "*", effect: "allow" },
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "dst/**", effect: "allow" },
  ])
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/repo/src/a.rs", "/repo/dst/b.rs"],
    undefined,
    pureFrame,
  )
  expect(d.allowed).toBe(false)
  expect(d.reason).toBe("path denied: src/a.rs")
  // Both paths still reached the single call — the deny is opencode's across the set.
  expect((calls[0] as Record<string, unknown>).resources).toEqual(["src/a.rs", "dst/b.rs"])
})

test("fsScopeDecision refuses when a mv/cp DESTINATION is denied", async () => {
  const { permission, calls } = scopeRulePermission([
    { action: "*", resource: "*", effect: "allow" },
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "src/**", effect: "allow" },
  ])
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/repo/src/a.rs", "/repo/dst/b.rs"],
    undefined,
    pureFrame,
  )
  expect(d.allowed).toBe(false)
  expect(d.reason).toBe("path denied: dst/b.rs")
  expect((calls[0] as Record<string, unknown>).resources).toEqual(["src/a.rs", "dst/b.rs"])
})

// MAIN-ANCHORING THROUGH THE DECISION — only the main-anchored resource reaches
// `permission.assert`; the rule set (not the shape) makes the direction
// observable, since an absolute spelling matches the broad `*` edit deny.

test("fsScopeDecision asserts only the main-anchored resource, so the worktree allow matches", async () => {
  const { permission, calls } = scopeRulePermission([
    { action: "*", resource: "*", effect: "allow" },
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "apg/.worktrees/*/**", effect: "allow" },
  ])
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/repo/apg/.worktrees/fs-scope-frame/x.txt"],
    undefined,
    pureFrame,
  )
  expect(d.allowed).toBe(true)
  expect(calls).toHaveLength(1)
  // Had the decision asserted the absolute form, the `*` edit deny would fire.
  expect((calls[0] as Record<string, unknown>).resources).toEqual([
    "apg/.worktrees/fs-scope-frame/x.txt",
  ])
})

test("fsScopeDecision keeps an external path absolute and refuses it", async () => {
  const { permission, calls } = scopeRulePermission([
    { action: "*", resource: "*", effect: "allow" },
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "apg/.worktrees/*/**", effect: "allow" },
  ])
  const d = await fsScopeDecision(permission, v2Context(), ["/outside/x.rs"], undefined, pureFrame)
  expect(d.allowed).toBe(false)
  expect(d.reason).toContain("path denied: /outside/x.rs")
  // No main-relative spelling exists outside `/repo`, so it is asserted unchanged.
  expect((calls[0] as Record<string, unknown>).resources).toEqual(["/outside/x.rs"])
})

// SAVE — a populated always-allow set rides the SAME single call as `resources`,
// main-anchored, because what it stores is what the next decision matches.

test("fsScopeDecision maps a populated save alongside resources in ONE call", async () => {
  const { permission, calls } = scopeRulePermission([
    { action: "*", resource: "*", effect: "allow" },
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "src/**", effect: "allow" },
  ])
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/repo/src/a.rs"],
    ["/repo/src/**"],
    pureFrame,
  )
  expect(d.allowed).toBe(true)
  expect(calls).toHaveLength(1)
  const args = calls[0] as Record<string, unknown>
  expect(args.resources).toEqual(["src/a.rs"])
  // The pattern rides the SAME single call through the frame seam: its literal
  // prefix goes through the (here identity) canonicaliser and the glob tail is
  // preserved verbatim, then both are mapped into the main-anchored frame.
  expect(args.save).toEqual(["src/**"])
})

// SAVE-FRAME MAPPING — patterns ride the same canonical frame as resources.
//
// `fsScopeDecision` splits each always-allow pattern at its FIRST wildcard: a
// wildcard-free pattern is canonicalised wholesale; an ABSOLUTE literal prefix
// is canonicalised (the real `canonicalPath` resolves its deepest existing
// ancestor) with the glob tail re-appended verbatim; an EMPTY or RELATIVE prefix
// is NOT canonicalised at all (canonicalPath("") would resolve `process.cwd()`,
// and a relative prefix is cwd-coupled) and the whole pattern maps lexically.
// These pins drive that split through the injected pure frame — a
// symlink-mapping canonicaliser stand-in (`/var` is a symlink to `/private/var`
// on macOS) plus a fixed root — so no real fs/git/process I/O runs.

const CANON_ROOT = "/private/var/repo"
const canonicaliseSymlink = (p: string) => p.replace(/^\/var\//, "/private/var/")
const symlinkFrame = {
  resolveRoot: async () => CANON_ROOT,
  canonicalise: canonicaliseSymlink,
}

test("fsScopeDecision anchors a RAW save pattern like its canonical spelling", async () => {
  // The rules make the anchoring observable: the anchored `src/a.rs` matches the
  // `src/**` allow, an absolute spelling would hit the broad `*` edit deny.
  const { permission, calls } = scopeRulePermission([
    { action: "*", resource: "*", effect: "allow" },
    { action: "edit", resource: "*", effect: "deny" },
    { action: "edit", resource: "src/**", effect: "allow" },
  ])
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/private/var/repo/src/a.rs"],
    ["/var/repo/src/a.rs"],
    symlinkFrame,
  )
  expect(d.allowed).toBe(true)
  expect(d.reason).toBe(null)
  expect(calls).toHaveLength(1)
  const args = calls[0] as Record<string, unknown>
  expect(args.resources).toEqual(["src/a.rs"])
  // A raw `path.resolve`d save (what the fs tools pass) must anchor identically
  // to its canonical spelling, or an "always allow" stored today never matches
  // the next decision's resource.
  expect(args.save).toEqual(["src/a.rs"])
})

test("fsScopeDecision keeps a save glob tail verbatim while its literal prefix anchors", async () => {
  const { permission, calls } = stubPermission()
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/private/var/repo/src/a.rs"],
    ["/var/repo/src/**"],
    symlinkFrame,
  )
  expect(d.allowed).toBe(true)
  expect(calls).toHaveLength(1)
  const args = calls[0] as Record<string, unknown>
  expect(args.resources).toEqual(["src/a.rs"])
  // The literal prefix canonicalises AND anchors, the tail rides verbatim — not
  // `src**` (the separator survives), not the absolute pattern.
  expect(args.save).toEqual(["src/**"])
})

test("fsScopeDecision canonicalises an absolute save prefix whose directory does not exist", async () => {
  const seen: string[] = []
  const recordingFrame = {
    resolveRoot: async () => CANON_ROOT,
    canonicalise: (p: string) => {
      seen.push(p)
      return canonicaliseSymlink(p)
    },
  }
  const { permission, calls } = stubPermission()
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/private/var/repo/src/a.rs"],
    ["/var/repo/denied/**"],
    recordingFrame,
  )
  expect(d.allowed).toBe(true)
  const args = calls[0] as Record<string, unknown>
  expect(args.resources).toEqual(["src/a.rs"])
  // `denied/` need not exist: an ABSOLUTE literal prefix is still canonicalised
  // (deepest-existing-ancestor rule), so it anchors instead of escaping absolute.
  expect(args.save).toEqual(["denied/**"])
  expect(seen).toContain("/var/repo/denied/")
})

test("fsScopeDecision maps empty-prefix and relative save patterns lexically and never canonicalises them", async () => {
  const seen: string[] = []
  const patterns = ["*", "**/x", "src/**"]
  const guardedFrame = {
    resolveRoot: async () => CANON_ROOT,
    canonicalise: (p: string) => {
      seen.push(p)
      // A save pattern reaching the canonicaliser is exactly the bug these pins
      // exist to catch: `canonicalPath("")` resolves `process.cwd()` and a
      // relative prefix is cwd-coupled, so neither may be canonicalised.
      if (patterns.includes(p)) throw new Error(`save pattern canonicalised: ${p}`)
      return canonicaliseSymlink(p)
    },
  }
  const { permission, calls } = stubPermission()
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/private/var/repo/src/a.rs"],
    patterns,
    guardedFrame,
  )
  expect(d.allowed).toBe(true)
  expect(calls).toHaveLength(1)
  const args = calls[0] as Record<string, unknown>
  // The resource still rides the canonicaliser — the resource pin is not weakened.
  expect(args.resources).toEqual(["src/a.rs"])
  expect(args.save).toEqual(["*", "**/x", "src/**"])
  // ...and no save pattern reached it (the throw above is the first proof).
  for (const p of patterns) expect(seen).not.toContain(p)
})

// UNRESOLVABLE FRAME ROOT — fail closed BEFORE any assert: nothing escapes, in
// any spelling, with or without a `save` set.

test("fsScopeDecision refuses when the frame root cannot be resolved and never asserts", async () => {
  const nullFrame = {
    resolveRoot: async () => null,
    canonicalise: (p: string) => p,
  }
  const { permission, calls } = stubPermission()
  const d = await fsScopeDecision(
    permission,
    v2Context(),
    ["/repo/src/a.rs"],
    undefined,
    nullFrame,
  )
  expect(d.allowed).toBe(false)
  expect(d.reason).toContain("main checkout root unavailable")
  expect(calls).toHaveLength(0)

  // A populated `save` does not escape either.
  const withSave = stubPermission()
  const ds = await fsScopeDecision(
    withSave.permission,
    v2Context(),
    ["/repo/src/a.rs"],
    ["/repo/src/**"],
    nullFrame,
  )
  expect(ds.allowed).toBe(false)
  expect(ds.reason).toContain("main checkout root unavailable")
  expect(withSave.calls).toHaveLength(0)
})

// MAIN-ANCHORED RESOURCE — the pure path→resource mapping.

test("mainAnchoredResource maps a path inside the frame root to a bare `/`-separated resource", () => {
  // Both arguments are taken as already canonical: the frame root is a stand-in
  // string and the mapping does no fs/git/process work.
  const root = "/repo"
  // Strictly below the root: the bare spelling an agent's `edit` globs are
  // written against, with no leading `/`.
  expect(mainAnchoredResource("/repo/src/a.rs", root)).toBe("src/a.rs")
  // A nested worktree path keeps its full depth.
  expect(mainAnchoredResource("/repo/apg/.worktrees/fs-scope-frame/x.txt", root)).toBe(
    "apg/.worktrees/fs-scope-frame/x.txt",
  )
})

test("mainAnchoredResource leaves a root-equal, outside, or escaping path unchanged absolute", () => {
  const root = "/repo"
  // Root-equal has no non-empty relative spelling to offer.
  expect(mainAnchoredResource("/repo", root)).toBe("/repo")
  // Genuinely outside the frame root.
  expect(mainAnchoredResource("/other/x.rs", root)).toBe("/other/x.rs")
  // Escaping the root via `..`.
  expect(mainAnchoredResource("/repo/../x.rs", root)).toBe("/repo/../x.rs")
  // A sibling whose STRING starts with the root is not inside it: the relative
  // form is `../repo-other/x.rs`, so it must stay absolute.
  expect(mainAnchoredResource("/repo-other/x.rs", root)).toBe("/repo-other/x.rs")
})

test("mainAnchoredResource takes no canonicaliser argument", () => {
  // Canonicalisation is fsScopeDecision's injected seam, never this mapping's:
  // the helper is exactly `(path, root)` and stays pure.
  expect(mainAnchoredResource.length).toBe(2)
})

// SESSION ANCESTOR WALK — the pure unit tier. `sessionAncestors` reads one
// injected `SessionLookup` (the narrow `session.get({ sessionID })` seam the
// tools fill from the plugin context) and produces the id chain the binary's
// `APG_CALLER_ANCESTORS` expects, outermost→innermost. No plugin import and no
// real session graph here: the fake is an in-memory parent map, so this is one
// unit under test with everything else faked.

/** An injected `SessionLookup` over a fixed parent map — no plugin, no I/O. */
function parentLookup(parents: Readonly<Record<string, string | undefined>>): SessionLookup {
  return { get: async ({ sessionID }) => ({ parentID: parents[sessionID] }) }
}

test("sessionAncestors walks parentID outermost→innermost with the current session last", async () => {
  const chain = await sessionAncestors(parentLookup({ s3: "s2", s2: "s1" }), "s3")
  expect(chain).toEqual(["s1", "s2", "s3"])
  // The current session is last — the order `APG_CALLER_ANCESTORS` expects.
  expect(chain.at(-1)).toBe("s3")
})

test("sessionAncestors bounds the walk to SESSION_ANCESTOR_MAX_DEPTH ids", async () => {
  const start = `s${SESSION_ANCESTOR_MAX_DEPTH + 4}`
  const asked: string[] = []
  const chain = await sessionAncestors(
    {
      get: async ({ sessionID }) => {
        asked.push(sessionID)
        const n = Number(sessionID.slice(1))
        return { parentID: n > 0 ? `s${n - 1}` : undefined }
      },
    },
    start,
  )
  // A chain longer than the bound is truncated safely, never exceeded.
  expect(chain).toHaveLength(SESSION_ANCESTOR_MAX_DEPTH)
  expect(asked.length).toBeLessThanOrEqual(SESSION_ANCESTOR_MAX_DEPTH)
  expect(new Set(chain).size).toBe(chain.length)
  // The current session survives at the innermost end, and the outermost end is
  // exactly the bound's worth of hops away — not the true root.
  expect(chain.at(-1)).toBe(start)
  expect(chain[0]).toBe(`s${Number(start.slice(1)) - (SESSION_ANCESTOR_MAX_DEPTH - 1)}`)
})

test("sessionAncestors stops at a parentID cycle with no duplicate ids", async () => {
  const chain = await sessionAncestors(parentLookup({ s1: "s2", s2: "s1" }), "s1")
  expect(chain).toEqual(["s2", "s1"])
  expect(new Set(chain).size).toBe(chain.length)
})

test("sessionAncestors ends the chain at a session with no parentID", async () => {
  // An undefined lookup result and a missing `parentID` field both end the walk.
  expect(await sessionAncestors(parentLookup({ s1: undefined }), "s1")).toEqual(["s1"])
  expect(await sessionAncestors({ get: async () => ({}) }, "s1")).toEqual(["s1"])
  expect(await sessionAncestors({ get: async () => undefined }, "s1")).toEqual(["s1"])
})

test("sessionAncestors keeps the chain derived so far when a lookup throws", async () => {
  const asked: string[] = []
  const chain = await sessionAncestors(
    {
      get: async ({ sessionID }) => {
        asked.push(sessionID)
        if (sessionID === "s2") throw new Error("session lookup failed")
        return { parentID: "s2" }
      },
    },
    "s3",
  )
  // Never throws; the two hops before the failure are kept, outermost first.
  expect(chain).toEqual(["s2", "s3"])
  expect(asked).toEqual(["s3", "s2"])
})

test("sessionAncestors returns [] for a blank session and the lone id with no accessor", async () => {
  expect(await sessionAncestors(parentLookup({}), "")).toEqual([])
  expect(await sessionAncestors(parentLookup({}), "   ")).toEqual([])
  // An omitted accessor still yields the current session and never throws.
  expect(await sessionAncestors(undefined, "s1")).toEqual(["s1"])
})

// Every registered suite tool names a REQUIRED registered `project` and has no
// `directory` selector. A tool is a V2 `Plugin.define` plugin: its `setup(ctx)`
// registers through `ctx.tool.transform(editor.add)`, faked below; `execute`
// never runs, so the test stays pure in-memory.

type AddedToolProperty = {
  type?: string
  description?: string
  items?: { properties?: Record<string, AddedToolProperty>; required?: string[] }
}

type AddedTool = {
  name?: string
  description?: string
  input?: { properties?: Record<string, AddedToolProperty>; required?: string[] }
  execute?: (raw: Record<string, unknown>, context: Record<string, unknown>) => Promise<{ content: string }>
}

/** Register one tool against a faked plugin context and return what it added. */
async function registeredTool(plugin: { setup: (ctx: never) => unknown }): Promise<AddedTool> {
  const added: AddedTool[] = []
  const editor = { add: (tool: AddedTool) => added.push(tool) }
  const ctx = {
    location: { directory: "/tmp" },
    permission: { assert: async () => {} },
    tool: { transform: async (fn: (e: typeof editor) => void) => void fn(editor) },
  }
  await plugin.setup(ctx as never)
  expect(added).toHaveLength(1)
  return added[0]
}

type RegisteredPlugin = { setup: (ctx: never) => unknown }

const SUITE_TOOLS: Record<string, RegisteredPlugin> = {
  apg_scan: apgScan,
  apg_query: apgQuery,
  apg_find_symbol: apgFindSymbol,
  apg_modules: apgModules,
  apg_module_files: apgModuleFiles,
  apg_module_structs: apgModuleStructs,
  apg_file_units: apgFileUnits,
  apg_file_path: apgFilePath,
  apg_methods: apgMethods,
  apg_struct: apgStruct,
  apg_callers: apgCallers,
  apg_callees: apgCallees,
  apg_uses: apgUses,
  apg_unresolved: apgUnresolved,
  apg_hunk: apgHunk,
  apg_project: apgProject,
  apg_node: apgNode,
  apg_edge: apgEdge,
  apg_plan_add: apgPlanAdd,
  apg_plan: apgPlan,
  apg_plan_phases: apgPlanPhases,
  apg_plan_tasks: apgPlanTasks,
  apg_plan_verify: apgPlanVerify,
  apg_plan_done: apgPlanDone,
  apg_plan_start: apgPlanStart,
  apg_plan_cancel: apgPlanCancel,
  apg_plan_render: apgPlanRender,
  apg_plan_note: apgPlanNote,
  apg_review: apgReview,
  apg_review_add: apgReviewAdd,
  apg_review_action: apgReviewAction,
  apg_review_resolve: apgReviewResolve,
  apg_review_reject: apgReviewReject,
  apg_spec_lint: apgSpecLint,
  apg_rm: apgRm,
  apg_mv: apgMv,
  apg_cp: apgCp,
  apg_backlog: apgBacklog,
  apg_backlog_add: apgBacklogAdd,
  apg_backlog_move: apgBacklogMove,
  apg_backlog_update: apgBacklogUpdate,
  apg_backlog_rm: apgBacklogRm,
  apg_backlog_promote: apgBacklogPromote,
  apg_backlog_complete: apgBacklogComplete,
  apg_backlog_block: apgBacklogBlock,
  apg_backlog_unblock: apgBacklogUnblock,
  apg_backlog_archive: apgBacklogArchive,
  apg_backlog_prune: apgBacklogPrune,
}

// The whole registered roster — the code-graph reads, the durable mutations,
// the plan/review/project tools and the fs/scan tools — takes a
// REQUIRED registered `project` name, resolves it to that project's worktree,
// and exposes no `directory` input at all.
test("every registered suite tool declares a required project and no directory selector", async () => {
  expect(Object.keys(SUITE_TOOLS)).toHaveLength(48)
  for (const [name, plugin] of Object.entries(SUITE_TOOLS)) {
    const tool = await registeredTool(plugin)
    expect(tool.name).toBe(name)
    const props = tool.input?.properties ?? {}
    // No directory selector survives on any tool.
    expect(props.directory).toBeUndefined()
    // The project is a required string naming the registered project and the
    // tool's own worktree resolution.
    expect(props.project?.type).toBe("string")
    expect(props.project?.description).toContain("registered project name")
    expect(props.project?.description).toContain("worktree")
    expect(tool.input?.required ?? []).toContain("project")
  }
})

// `apg_project` exposes the `claim` verb as one of its actions — the tool that
// takes ownership of an ownerless registered project (e.g. one recorded by
// `apg project reconstruct`).
test("apg_project exposes the claim action for an ownerless registered project", async () => {
  const tool = await registeredTool(apgProject)
  expect(tool.name).toBe("apg_project")
  const description = tool.description ?? ""
  expect(description).toContain("claim")
  expect(description).toContain("ownerless")
  const action = tool.input?.properties?.action
  expect(action?.type).toBe("string")
  expect(action?.description ?? "").toContain('"claim"')
})

// `apg project start` forwards the positional project name alone: the name is
// BOTH the project name and the backlog item id it claims, so there is no
// separate claim pair. The pure helper is pinned here so no subprocess runs.
test("startArgv forwards the positional project name alone", () => {
  expect(startArgv("demo")).toEqual(["project", "start", "demo"])
})

// The `apg_project` schema exposes no `claim` input (start claims the positional
// item), while the description keeps the required registered `project` (never a
// `directory` selector), the start-time positional claim, and the distinct
// `claim <project>` ownership action.
test("apg_project declares no claim input and the positional start/claim wording", async () => {
  const tool = await registeredTool(apgProject)
  const props = tool.input?.properties ?? {}
  expect(props.claim).toBeUndefined()
  expect(props.directory).toBeUndefined()

  const description = tool.description ?? ""
  expect(description).toContain("required registered `project` name")
  expect(description).toContain("no `directory`")
  expect(description).toContain("backlog item id")
  expect(description).toContain("claim <project>")
})

// The plan-authoring tools speak the task tier's EDGE vocabulary. A task carries
// its assigned-to Agent (`assignedTo`), its implements Component (`implements`)
// and its per-kind operation edges (`operations`, each exactly `{kind, verb,
// target}`), plus the renames/moves `target` destination — never the retired
// taskKind/tier/verb/to task fields. `fqn` survives as a PLANNED-NODE input
// only, so the no-fqn pin is scoped to the task surface (the operation entries
// and the planned-node description) rather than deleting the planned-node
// input.

test("apg_plan_add's task inputs name the assigned Agent, implements Component and operation edges only", async () => {
  const tool = await registeredTool(apgPlanAdd)
  const props = tool.input?.properties ?? {}
  const desc = (name: string) => props[name]?.description ?? ""

  expect(desc("assignedTo")).toContain("Agent FQN")
  expect(desc("assignedTo")).toContain("assigned-to edge")
  expect(desc("implements")).toContain("Component FQN")
  expect(desc("implements")).toContain("implements edge")
  expect(desc("operations")).toContain("per-kind operation edges")
  expect(desc("target")).toContain("destination FQN")

  // One operation entry is exactly the edge triple — no fqn, no destination.
  expect(Object.keys(props.operations?.items?.properties ?? {})).toEqual([
    "kind",
    "verb",
    "target",
  ])
  expect(props.operations?.items?.required).toEqual(["kind", "verb", "target"])

  // The retired task fields are not task inputs; `verb` lives only inside an
  // operation entry and `fqn` only on the planned-node surface.
  for (const gone of ["taskKind", "tier", "verb", "to"]) expect(props[gone]).toBeUndefined()
  expect(tool.description ?? "").not.toContain("taskKind")
  expect(desc("fqn")).toContain("planned node")
})

test("apg_plan_tasks lists the assigned Agent and operation edges", async () => {
  const tool = await registeredTool(apgPlanTasks)
  const description = tool.description ?? ""
  expect(description).toContain("assigned Agent")
  expect(description).toContain("assigned-to edge")
  expect(description).toContain("implements edge")
  expect(description).toContain("operation edges")
  expect(description).toContain("kind, verb and target")
  expect(description).toContain("destination")
})

test("apg_plan's overview derives each phase's targets from the operation edges", async () => {
  const tool = await registeredTool(apgPlan)
  expect(tool.description ?? "").toContain(
    "targets — derived from each task's assigned Agent, implements Component and per-kind operation edges",
  )
})

// `apg scan --force` is a true rebuild (discard the derived index + export,
// re-run the present-file languages' frontends rather than reusing the shared
// fact store). The tool-level `description` is the surface an agent reads to
// DISCOVER the option, so both it and the `force` input are pinned; the argv it
// assembles is pinned over the in-memory `Bun.spawn` stand-in below.
test("apg_scan declares a boolean force input and names the from-scratch rebuild in its description", async () => {
  const tool = await registeredTool(apgScan)
  expect(tool.name).toBe("apg_scan")
  expect(tool.input?.properties?.force?.type).toBe("boolean")
  expect(tool.input?.properties?.force?.description).toContain("from-scratch rebuild")
  expect(tool.description ?? "").toContain("from-scratch rebuild")
})

// The `apg_scan` tool exposes exactly `project`, `force` and `durable`; the
// retired `dialect` input (and the removed scan flags) are gone from the schema.
test("apg_scan exposes only the project, force and durable inputs", async () => {
  const tool = await registeredTool(apgScan)
  const props = tool.input?.properties ?? {}
  expect(Object.keys(props).sort()).toEqual(["durable", "force", "project"])
  expect(props.project?.type).toBe("string")
  expect(props.force?.type).toBe("boolean")
  expect(props.durable?.type).toBe("boolean")
  expect(props.durable?.description ?? "").toContain("forward --durable to `apg scan`")
  expect(props.durable?.description ?? "").toContain("Default false")
  expect(tool.input?.required ?? []).not.toContain("durable")
  for (const gone of ["dialect", "language", "modules", "blacklist", "excludePath"]) {
    expect(props[gone]).toBeUndefined()
  }
})

// The database tools' description prose and `durable` input are the surface an
// agent reads to DISCOVER the live-session contract — the worktree's one
// long-lived session, its single held connection and idle close — and the
// `--durable` barrier. Pinned tool by tool; `execute` forwarding is pinned over
// the in-memory `Bun.$` stand-in below (no process is spawned).

test("apg_node's description pins the live-session write contract", async () => {
  const tool = await registeredTool(apgNode)
  expect(tool.name).toBe("apg_node")
  const description = tool.description ?? ""
  expect(description).toContain("worktree's live session")
  expect(description).toContain("one long-lived `apg session serve --worktree <path>` process")
  expect(description).toContain("lazily started by the first request")
  expect(description).toContain("one `apg/.trans/db.lbug` connection")
  expect(description).toContain("dispatches every client's requests in order")
  expect(description).toContain("idle timeout (default 300 s")
  expect(description).toContain("the next request lazily starts a fresh session")
  expect(description).toContain(
    "A mutation sends the validated change to the live session as one `write` request",
  )
  expect(description).toContain("the session applies it to its held connection at once (immediately queryable)")
  expect(description).toContain("queues its durable step")
  expect(description).toContain("behind earlier pending writes, in apply order")
  expect(description).toContain("Without `durable` the tool returns once the change is applied, before that step runs")
  expect(description).toContain("nothing reaches apg/layers/** or git until the durable step does")
  expect(description).toContain(
    "With `durable: true` it forwards `--durable` and returns only after this write's own durable step completes",
  )
  // The retired per-invocation contract is gone.
  expect(description).not.toContain("per-invocation")
  expect(description).not.toContain("no session is started, saved or ended")
})

test("apg_edge's description pins the live-session write contract", async () => {
  const tool = await registeredTool(apgEdge)
  expect(tool.name).toBe("apg_edge")
  const description = tool.description ?? ""
  expect(description).toContain("worktree's live session")
  expect(description).toContain("one long-lived `apg session serve --worktree <path>` process")
  expect(description).toContain("lazily started by the first request")
  expect(description).toContain("one `apg/.trans/db.lbug` connection")
  expect(description).toContain("dispatches every client's requests in order")
  expect(description).toContain("idle timeout (default 300 s")
  expect(description).toContain(
    "A mutation sends the validated change to the live session as one `write` request",
  )
  expect(description).toContain(
    "writing BOTH endpoint files (the out half in the source's file, the matching in half in the target's)",
  )
  expect(description).toContain("queues its durable step")
  expect(description).toContain("Without `durable` the tool returns once the change is applied, before that step runs")
  expect(description).toContain("nothing reaches apg/layers/** or git until the durable step does")
  expect(description).toContain(
    "With `durable: true` it forwards `--durable` and returns only after this edge write's own durable step completes",
  )
  expect(description).not.toContain("per-invocation")
  expect(description).not.toContain("no session is started, saved or ended")
})

test("apg_query's description pins the live-session read contract", async () => {
  const tool = await registeredTool(apgQuery)
  expect(tool.name).toBe("apg_query")
  const description = tool.description ?? ""
  expect(description).toContain("The query runs on the worktree's live session")
  expect(description).toContain("one long-lived `apg session serve --worktree <path>` process")
  expect(description).toContain("lazily started by the first request")
  expect(description).toContain("holding one `apg/.trans/db.lbug` connection")
  expect(description).toContain("dispatches every client's requests in order")
  expect(description).toContain("idle timeout (default 300 s")
  expect(description).toContain("the next request lazily starts a fresh session")
  expect(description).not.toContain("per-invocation")
})

// The `durable` boolean input on the database tools: present, boolean, not
// required, and its description names the forward/read-barrier contract.
test("apg_node, apg_edge and apg_query expose a boolean durable input (default false)", async () => {
  const cases = [
    { name: "apg_node", plugin: apgNode, phrase: "forward --durable to `apg node`" },
    { name: "apg_edge", plugin: apgEdge, phrase: "forward --durable to `apg edge`" },
    { name: "apg_query", plugin: apgQuery, phrase: "the read request carries durable=true" },
  ]
  for (const { name, plugin, phrase } of cases) {
    const tool = await registeredTool(plugin)
    expect(tool.name).toBe(name)
    const durable = tool.input?.properties?.durable
    expect(durable?.type).toBe("boolean")
    expect(durable?.description ?? "").toContain(phrase)
    expect(durable?.description ?? "").toContain("Default false")
    expect(tool.input?.required ?? []).not.toContain("durable")
  }
})

/** One `Bun.$` invocation captured by the in-memory shell stand-in: the
 *  template's literal parts and its interpolated values (the binary, then the
 *  resolve project name or the argv array). */
type ShellCall = { template: readonly string[]; values: unknown[] }

/** Replace `Bun.$` with an in-memory stand-in for the duration of `fn`: it
 *  records every invocation and returns an exit-0 result whose stdout is a fake
 *  worktree path, so a tool's `execute` argv forwarding is pinned without
 *  spawning a process (pure in-memory — no fs, no subprocess). */
async function withCapturedShell<T>(
  fn: () => Promise<T>,
): Promise<{ result: T; calls: ShellCall[] }> {
  const calls: ShellCall[] = []
  const bun = Bun as unknown as { $: unknown }
  const original = bun.$
  const shellResult = () => {
    const chain: Record<string, unknown> = {
      cwd: () => chain,
      env: () => chain,
      quiet: () => chain,
      nothrow: () => chain,
      exitCode: 0,
      stdout: { toString: () => "/tmp/fake-worktree" },
      stderr: { toString: () => "" },
    }
    return chain
  }
  bun.$ = (template: TemplateStringsArray, ...values: unknown[]) => {
    calls.push({ template: [...template], values })
    return shellResult()
  }
  try {
    return { result: await fn(), calls }
  } finally {
    bun.$ = original
  }
}

/** One `Bun.spawn` invocation captured by the in-memory spawn stand-in: the
 *  argv the tool built. The returned process's stdout/stderr are empty streams
 *  and it exits 0, so `apg_scan`'s execute argv is pinned without spawning a
 *  process. */
async function withCapturedSpawn<T>(fn: () => Promise<T>): Promise<{ result: T; argvs: string[][] }> {
  const argvs: string[][] = []
  const bun = Bun as unknown as { spawn: unknown }
  const original = bun.spawn
  bun.spawn = (argv: string[]) => {
    argvs.push([...argv])
    const stream = () =>
      new ReadableStream<Uint8Array>({
        start(controller) {
          controller.close()
        },
      })
    return { stdout: stream(), stderr: stream(), exited: Promise.resolve(0) }
  }
  try {
    return { result: await fn(), argvs }
  } finally {
    bun.spawn = original
  }
}

// `durable: true` reaches the command line only when true: `apg_node`/`apg_edge`
// append `--durable` to the CLI argv, `apg_query` passes it to `runCypher` which
// puts `--durable` before the Cypher text; absent/false leaves the argv plain.
test("the database tools forward durable: true and leave durable: false off the command line", async () => {
  const context = { agent: "implementer", sessionID: "s1", messageID: "m1", id: "c1" }

  const node = await registeredTool(apgNode)
  const nodeInput = { project: "demo", action: "add", layer: "requirements", type: "requirement", name: "r1" }
  const nodeDurable = await withCapturedShell(() => node.execute!({ ...nodeInput, durable: true }, context))
  expect(nodeDurable.calls).toHaveLength(2)
  expect(nodeDurable.calls[0].values).toEqual([expect.any(String), "demo"])
  expect(nodeDurable.calls[1].values[1]).toEqual([
    "node",
    "add",
    "requirements",
    "requirement",
    "r1",
    "--durable",
  ])
  const nodePlain = await withCapturedShell(() => node.execute!({ ...nodeInput, durable: false }, context))
  expect(nodePlain.calls[1].values[1]).toEqual(["node", "add", "requirements", "requirement", "r1"])

  const edge = await registeredTool(apgEdge)
  const edgeInput = {
    project: "demo",
    action: "add",
    kind: "requires",
    from: "requirements.requirement.r1",
    to: "requirements.requirement.r2",
  }
  const edgeDurable = await withCapturedShell(() => edge.execute!({ ...edgeInput, durable: true }, context))
  expect(edgeDurable.calls[1].values[1]).toEqual([
    "edge",
    "add",
    "requires",
    "requirements.requirement.r1",
    "requirements.requirement.r2",
    "--durable",
  ])
  const edgePlain = await withCapturedShell(() => edge.execute!({ ...edgeInput, durable: false }, context))
  expect(edgePlain.calls[1].values[1]).toEqual([
    "edge",
    "add",
    "requires",
    "requirements.requirement.r1",
    "requirements.requirement.r2",
  ])

  const query = await registeredTool(apgQuery)
  const queryInput = { project: "demo", query: "MATCH (n) RETURN n" }
  const queryDurable = await withCapturedShell(() =>
    query.execute!({ ...queryInput, durable: true }, context),
  )
  expect(queryDurable.calls[1].template[1]).toBe(" query ")
  expect(queryDurable.calls[1].values[1]).toEqual(["--durable", "MATCH (n) RETURN n"])
  const queryPlain = await withCapturedShell(() =>
    query.execute!({ ...queryInput, durable: false }, context),
  )
  expect(queryPlain.calls[1].values[1]).toEqual(["MATCH (n) RETURN n"])
})

// `durable: true` reaches the spawned scan argv only when true: `apg_scan`
// appends `--durable` at the END of the argv (after the worktree positional and
// any --force), and durable false/absent leaves the argv unchanged.
test("apg_scan forwards durable: true as a trailing --durable and leaves durable: false off the command line", async () => {
  const context = { agent: "implementer", sessionID: "s1", messageID: "m1", id: "c1" }
  const scan = await registeredTool(apgScan)

  const durable = await withCapturedShell(() =>
    withCapturedSpawn(() => scan.execute!({ project: "demo", durable: true }, context)),
  )
  expect(durable.result.result).toEqual({ content: "Scan completed successfully." })
  expect(durable.result.argvs).toHaveLength(1)
  expect(durable.result.argvs[0].slice(1)).toEqual(["scan", "/tmp/fake-worktree", "--durable"])

  const both = await withCapturedShell(() =>
    withCapturedSpawn(() => scan.execute!({ project: "demo", force: true, durable: true }, context)),
  )
  expect(both.result.argvs[0].slice(1)).toEqual(["scan", "/tmp/fake-worktree", "--force", "--durable"])

  const plain = await withCapturedShell(() =>
    withCapturedSpawn(() => scan.execute!({ project: "demo", durable: false }, context)),
  )
  expect(plain.result.argvs[0].slice(1)).toEqual(["scan", "/tmp/fake-worktree"])

  const absent = await withCapturedShell(() =>
    withCapturedSpawn(() => scan.execute!({ project: "demo" }, context)),
  )
  expect(absent.result.argvs[0].slice(1)).toEqual(["scan", "/tmp/fake-worktree"])
})
