// Unit/integration tests for the pure context-budget library
// (`opencode-suite/lib/context_budget.ts`) and the `apg_context` status action
// (`opencode-suite/tools/apg_context.ts`).
//
// Runner: `bun test`. Every seam is faked — the session surface
// (`session.context` / `session.get` / `session.compact` / `model.list`) and
// the actions' `ContextDeps` (`resolveWorktree` / `readConfig` /
// `writeHandover`) — so no live session, no filesystem, no subprocess and no
// network runs. Phases 1–4: the fill arithmetic, the threshold/hysteresis
// table, the policy parser, the handover validation and cap, the
// status/policy/handover actions, the resume text, the `context` and
// `compaction` hooks, and the `experimental.idle` watchdog.
import { describe, expect, test } from "bun:test"

import type { ToolContext } from "../lib/apg.ts"
import {
  CONTEXT_POLICY_DEFAULTS,
  DEFAULT_ENFORCEMENT,
  ENFORCEMENT_LEVELS,
  NUDGE_TEXT,
  WATCHDOG_WRITE_HANDOVER,
  belowRearm,
  clampMaxTokens,
  contextLimit,
  contextState,
  measureFill,
  measureHandover,
  nextBucket,
  parseContextPolicy,
  pendingHandover,
  resolveEnforcement,
  resumeText,
  shouldInterrupt,
  totalTokens,
  validateHandover,
  watchdogDecision,
  type ContextPolicy,
  type FillReading,
  type ModelLike,
  type SessionMessageLike,
  type TokenUsageLike,
} from "../lib/context_budget.ts"
import {
  applyCompactionHook,
  applyContextHook,
  applyIdleHook,
  contextHandover,
  contextPolicy,
  contextStatus,
  type CompactionHookEvent,
  type ContextDeps,
  type ContextHookEvent,
  type ContextSurface,
  type HandoverReply,
} from "../tools/apg_context.ts"

/** The five-bucket usage of one assistant step; each omitted bucket defaults to 100. */
function usage(buckets: { input?: number; output?: number; reasoning?: number; read?: number; write?: number } = {}): TokenUsageLike {
  return {
    input: buckets.input ?? 100,
    output: buckets.output ?? 100,
    reasoning: buckets.reasoning ?? 100,
    cache: { read: buckets.read ?? 100, write: buckets.write ?? 100 },
  }
}

function assistant(id: string, tokens: TokenUsageLike): SessionMessageLike {
  return { id, type: "assistant", tokens }
}

const MODEL_10K: ModelLike = { id: "big", providerID: "prov", limit: { context: 10000 } }

describe("fill arithmetic", () => {
  test("totalTokens sums the five token buckets", () => {
    expect(totalTokens(usage({ input: 1, output: 2, reasoning: 3, read: 4, write: 5 }))).toBe(15)
    expect(totalTokens(usage())).toBe(500)
    // A zero bucket is a number, not a missing one.
    expect(totalTokens(usage({ input: 0 }))).toBe(400)
  })

  test("totalTokens is unknown unless all five buckets are finite numbers", () => {
    expect(totalTokens({ input: 1, output: 2, reasoning: 3, cache: { read: 4 } })).toBeNull()
    expect(totalTokens({ input: 1, output: 2, reasoning: 3 })).toBeNull()
    expect(totalTokens({ input: 1, output: 2, reasoning: 3, cache: null })).toBeNull()
    expect(totalTokens({ ...usage(), reasoning: Number.NaN })).toBeNull()
    expect(totalTokens({ ...usage(), input: Number.POSITIVE_INFINITY })).toBeNull()
    expect(totalTokens(null)).toBeNull()
    expect(totalTokens(undefined)).toBeNull()
  })

  test("contextLimit reads a positive limit.context or null", () => {
    expect(contextLimit(MODEL_10K)).toBe(10000)
    expect(contextLimit({ limit: { context: 200000 } })).toBe(200000)
    expect(contextLimit({ limit: { context: 0 } })).toBeNull()
    expect(contextLimit({ limit: { context: -1 } })).toBeNull()
    expect(contextLimit({ limit: { context: Number.NaN } })).toBeNull()
    expect(contextLimit({ limit: null })).toBeNull()
    expect(contextLimit({})).toBeNull()
    expect(contextLimit(null)).toBeNull()
    expect(contextLimit(undefined)).toBeNull()
  })

  test("measureFill divides the newest assistant step by the context limit", () => {
    const messages = [assistant("a1", usage()), assistant("a2", usage({ input: 1000, output: 500, reasoning: 100, read: 200, write: 200 }))]
    expect(measureFill(messages, MODEL_10K)).toEqual({ used: 2000, limit: 10000, percent: 20 })
  })

  test("measureFill rounds the percentage", () => {
    expect(measureFill([assistant("a", usage({ input: 1, output: 0, reasoning: 0, read: 0, write: 0 }))], { limit: { context: 3 } }).percent).toBe(33)
    expect(measureFill([assistant("a", usage({ input: 2, output: 0, reasoning: 0, read: 0, write: 0 }))], { limit: { context: 3 } }).percent).toBe(67)
  })

  test("measureFill skips user messages and an in-progress compaction", () => {
    const messages: SessionMessageLike[] = [
      { id: "u1", type: "user" },
      assistant("a1", usage({ input: 1000, output: 500, reasoning: 100, read: 200, write: 200 })),
      { id: "c1", type: "compaction", status: "running" },
      { id: "u2", type: "user" },
    ]
    // Only `completed` ends the window: the in-progress compaction is skipped
    // and the newest assistant step still wins.
    expect(measureFill(messages, MODEL_10K)).toEqual({ used: 2000, limit: 10000, percent: 20 })
  })

  test("measureFill resets at the last completed compaction and counts only a newer step", () => {
    const messages: SessionMessageLike[] = [
      assistant("old", usage({ input: 9000 })),
      { id: "comp", type: "compaction", status: "completed" },
      { id: "u1", type: "user" },
      assistant("new", usage({ input: 400, output: 400, reasoning: 400, read: 400, write: 400 })),
    ]
    expect(measureFill(messages, MODEL_10K)).toEqual({ used: 2000, limit: 10000, percent: 20 })
  })

  test("measureFill reports unknown when a completed compaction ends the window", () => {
    const messages: SessionMessageLike[] = [assistant("old", usage({ input: 9000 })), { id: "comp", type: "compaction", status: "completed" }]
    const fill = measureFill(messages, MODEL_10K)
    expect(fill).toEqual({ used: null, limit: 10000, percent: null })
    expect(fill.percent).not.toBe(0)
  })

  test("measureFill counts an assistant step newer than the revert boundary", () => {
    const messages: SessionMessageLike[] = [
      assistant("old", usage({ input: 9000 })),
      { id: "rev", type: "user" },
      assistant("new", usage({ input: 500, output: 500, reasoning: 500, read: 500, write: 500 })),
    ]
    expect(measureFill(messages, MODEL_10K, "rev")).toEqual({ used: 2500, limit: 10000, percent: 25 })
  })

  test("measureFill treats the revert boundary as the window end, never an older step", () => {
    const messages: SessionMessageLike[] = [assistant("old", usage({ input: 9000 })), { id: "rev", type: "user" }]
    const fill = measureFill(messages, MODEL_10K, "rev")
    expect(fill.used).toBeNull()
    expect(fill.percent).toBeNull()
    expect(fill.percent).not.toBe(0)
  })

  test("measureFill reports an unknown percent — never 0 — without a model or limit", () => {
    const messages = [assistant("a", usage({ input: 500, output: 500, reasoning: 500, read: 500, write: 500 }))]
    for (const model of [null, undefined, { limit: { context: 0 } }, { limit: { context: -5 } }] as const) {
      const fill = measureFill(messages, model)
      expect(fill.percent).toBeNull()
      expect(fill.percent).not.toBe(0)
    }
  })

  test("measureFill reports unknown when no assistant step carries a full usage", () => {
    for (const messages of [undefined, [], [{ id: "u", type: "user" }], [{ id: "a", type: "assistant", tokens: { input: 100 } }]] as const) {
      const fill = measureFill(messages, MODEL_10K)
      expect(fill.used).toBeNull()
      expect(fill.percent).toBeNull()
      expect(fill.percent).not.toBe(0)
    }
  })
})

/** The default policy, parsed from a present empty section (all keys at their defaults). */
const DEFAULT_POLICY: ContextPolicy = parseContextPolicy({}, () => {})

/** An overridden threshold set: pause 50 / hard 70 / re-arm 20 / floor 1000. */
const OVERRIDDEN_POLICY: ContextPolicy = parseContextPolicy(
  { pauseAtPercent: 50, hardAtPercent: 70, rearmBelowPercent: 20, floorTokens: 1000 },
  () => {},
)

function fill(used: number | null, percent: number | null, limit: number | null = 10000): FillReading {
  return { used, limit, percent }
}

describe("threshold and hysteresis decision table", () => {
  test("contextState is ok below the pause threshold", () => {
    expect(contextState(fill(3900, 39), DEFAULT_POLICY)).toBe("ok")
    expect(contextState(fill(0, 0), DEFAULT_POLICY)).toBe("ok")
  })

  test("contextState is over-pause in the pause band", () => {
    expect(contextState(fill(4000, 40), DEFAULT_POLICY)).toBe("over-pause")
    expect(contextState(fill(5900, 59), DEFAULT_POLICY)).toBe("over-pause")
  })

  test("contextState is over-hard at and above the hard threshold", () => {
    expect(contextState(fill(6000, 60), DEFAULT_POLICY)).toBe("over-hard")
    expect(contextState(fill(10000, 100), DEFAULT_POLICY)).toBe("over-hard")
  })

  test("contextState is unknown for an unknown fill", () => {
    expect(contextState(fill(null, null), DEFAULT_POLICY)).toBe("unknown")
    expect(contextState(fill(5000, null), DEFAULT_POLICY)).toBe("unknown")
  })

  test("contextState respects the floorTokens gate", () => {
    // A high percentage below the floor is ok; at the floor the band applies.
    expect(contextState(fill(3999, 90), DEFAULT_POLICY)).toBe("ok")
    expect(contextState(fill(4000, 40), DEFAULT_POLICY)).toBe("over-pause")
  })

  test("contextState follows an overridden threshold set", () => {
    expect(contextState(fill(4500, 45), OVERRIDDEN_POLICY)).toBe("ok")
    expect(contextState(fill(5000, 50), OVERRIDDEN_POLICY)).toBe("over-pause")
    expect(contextState(fill(6900, 69), OVERRIDDEN_POLICY)).toBe("over-pause")
    expect(contextState(fill(7000, 70), OVERRIDDEN_POLICY)).toBe("over-hard")
    // The overridden floor (1000) gates the band here too.
    expect(contextState(fill(900, 90), OVERRIDDEN_POLICY)).toBe("ok")
  })

  test("belowRearm is true only strictly below the re-arm threshold", () => {
    expect(belowRearm(fill(900, 9), DEFAULT_POLICY)).toBe(true)
    expect(belowRearm(fill(0, 0), DEFAULT_POLICY)).toBe(true)
    expect(belowRearm(fill(1000, 10), DEFAULT_POLICY)).toBe(false)
    expect(belowRearm(fill(3900, 39), DEFAULT_POLICY)).toBe(false)
  })

  test("belowRearm is false on an unknown reading", () => {
    expect(belowRearm(fill(null, null), DEFAULT_POLICY)).toBe(false)
    expect(belowRearm(fill(5000, null), DEFAULT_POLICY)).toBe(false)
  })

  test("belowRearm follows an overridden re-arm threshold", () => {
    expect(belowRearm(fill(1900, 19), OVERRIDDEN_POLICY)).toBe(true)
    expect(belowRearm(fill(2000, 20), OVERRIDDEN_POLICY)).toBe(false)
  })
})

/** Parse a section with the loud-warning sink captured. */
function warningsOf(section: unknown): { policy: ContextPolicy; warnings: string[] } {
  const warnings: string[] = []
  const policy = parseContextPolicy(section, (message) => warnings.push(message))
  return { policy, warnings }
}

/** The default resolution every key takes when the section supplies no override. */
function expectDefaultPolicy(policy: ContextPolicy): void {
  const defaults = CONTEXT_POLICY_DEFAULTS
  expect(policy.pauseAtPercent).toBe(defaults.pauseAtPercent)
  expect(policy.hardAtPercent).toBe(defaults.hardAtPercent)
  expect(policy.rearmBelowPercent).toBe(defaults.rearmBelowPercent)
  expect(policy.floorTokens).toBe(defaults.floorTokens)
  expect(policy.basis).toBe("limit.context")
  expect(policy.enforce).toBe(defaults.enforce)
  expect(policy.agents).toEqual([...defaults.agents])
  expect(policy.replaceMode).toBe(defaults.replaceMode)
  expect(policy.handover).toEqual({ ...defaults.handover })
}

describe("context policy parsing", () => {
  test("an absent section is inert with defaults and one loud warning", () => {
    const { policy, warnings } = warningsOf(undefined)
    expect(policy.inert).toBe(true)
    expect(warnings).toHaveLength(1)
    expect(warnings[0]).toContain("no `context` section")
    expect(warnings[0]).toContain("inert")
    expect(policy.warnings).toEqual(warnings)
    expectDefaultPolicy(policy)
  })

  test("a null or non-object section is inert", () => {
    for (const section of [null, [], 42, "context"]) {
      const { policy, warnings } = warningsOf(section)
      expect(policy.inert).toBe(true)
      expect(warnings).toHaveLength(1)
      expect(warnings[0]).toContain("not an object")
      expect(warnings[0]).toContain("inert")
      expectDefaultPolicy(policy)
    }
  })

  test("a present empty section activates the defaults", () => {
    const { policy, warnings } = warningsOf({})
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    expect(policy.warnings).toEqual([])
    expectDefaultPolicy(policy)
  })

  test("an unknown key is tolerated and the known keys still apply", () => {
    const { policy, warnings } = warningsOf({ pauseAtPercent: 45, futureKnob: { nested: true } })
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    expect(policy.pauseAtPercent).toBe(45)
    expect(policy.hardAtPercent).toBe(60)
    expect(Object.keys(policy)).not.toContain("futureKnob")
  })

  test("an overridden key reports the override beside the defaults", () => {
    const { policy, warnings } = warningsOf({ pauseAtPercent: 35, enforce: "nudge" })
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    expect(policy.pauseAtPercent).toBe(35)
    expect(policy.enforce).toBe("nudge")
    expect(policy.hardAtPercent).toBe(60)
    expect(policy.rearmBelowPercent).toBe(10)
    expect(policy.floorTokens).toBe(4000)
    expect(policy.replaceMode).toBe("handover-plus-tail")
    expect(policy.handover).toEqual({ maxChars: 6000, scratch: true })
  })

  test("a wrong-typed key is inert with the default, never the bad value", () => {
    const { policy, warnings } = warningsOf({ pauseAtPercent: "40" })
    expect(policy.inert).toBe(true)
    expect(warnings[0]).toContain("pauseAtPercent")
    expect(warnings[0]).toContain("inert")
    expect(policy.pauseAtPercent).toBe(40)
  })

  test("an out-of-range percentage is inert with the default", () => {
    for (const bad of [140, -5]) {
      const { policy, warnings } = warningsOf({ hardAtPercent: bad })
      expect(policy.inert).toBe(true)
      expect(warnings[0]).toContain("hardAtPercent")
      expect(policy.hardAtPercent).toBe(60)
    }
  })

  test("an unknown enforce or replaceMode enum is inert", () => {
    const enforce = warningsOf({ enforce: "force" })
    expect(enforce.policy.inert).toBe(true)
    expect(enforce.warnings[0]).toContain("enforce")
    expect(enforce.policy.enforce).toBe("watchdog")

    const mode = warningsOf({ replaceMode: "summary" })
    expect(mode.policy.inert).toBe(true)
    expect(mode.warnings[0]).toContain("replaceMode")
    expect(mode.policy.replaceMode).toBe("handover-plus-tail")
  })

  test("a basis other than limit.context is inert", () => {
    const { policy, warnings } = warningsOf({ basis: "tokens" })
    expect(policy.inert).toBe(true)
    expect(warnings[0]).toContain("basis")
    expect(policy.basis).toBe("limit.context")
  })

  test("a pause/hard order violation is inert", () => {
    const { policy, warnings } = warningsOf({ hardAtPercent: 30 })
    expect(policy.inert).toBe(true)
    expect(warnings[0]).toContain("hardAtPercent")
    expect(policy.hardAtPercent).toBe(60)
    expect(policy.pauseAtPercent).toBe(40)
  })

  test("a re-arm at or above pause is inert", () => {
    for (const bad of [40, 45]) {
      const { policy, warnings } = warningsOf({ rearmBelowPercent: bad })
      expect(policy.inert).toBe(true)
      expect(warnings[0]).toContain("rearmBelowPercent")
      expect(policy.rearmBelowPercent).toBe(10)
    }
  })

  test("a malformed handover section is inert with the default cap", () => {
    const shape = warningsOf({ handover: "big" })
    expect(shape.policy.inert).toBe(true)
    expect(shape.warnings[0]).toContain("handover")

    const cap = warningsOf({ handover: { maxChars: 0 } })
    expect(cap.policy.inert).toBe(true)
    expect(cap.warnings[0]).toContain("handover.maxChars")
    expect(cap.policy.handover.maxChars).toBe(6000)
  })
})

describe("handover size cap", () => {
  test("measureHandover accepts a body at or under the default 6000-char cap", () => {
    expect(measureHandover("x".repeat(100), DEFAULT_POLICY)).toEqual({ chars: 100, cap: 6000, within: true })
    expect(measureHandover("x".repeat(6000), DEFAULT_POLICY).within).toBe(true)
  })

  test("measureHandover refuses an over-cap body and reports chars/cap", () => {
    expect(measureHandover("x".repeat(6001), DEFAULT_POLICY)).toEqual({ chars: 6001, cap: 6000, within: false })
  })

  test("measureHandover honours an overridden cap", () => {
    const { policy } = warningsOf({ handover: { maxChars: 50 } })
    expect(measureHandover("x".repeat(50), policy)).toEqual({ chars: 50, cap: 50, within: true })
    expect(measureHandover("x".repeat(51), policy)).toEqual({ chars: 51, cap: 50, within: false })
  })
})

// ---------------------------------------------------------------------------
// The `status` action, driven through the injectable seams only. The fake
// surface models opencode's `session.context` / `session.get` / `model.list`,
// and the fake deps replace the registered-project resolution and the
// `apg/config.json` read — so no subprocess, no filesystem and no live session
// is reachable from these cases.

type Message = SessionMessageLike & { model?: { id?: string; providerID?: string } | null }

const CONTEXT: ToolContext = { agent: "codebase-navigator", sessionID: "sess-1", messageID: "msg-call", id: "call-1" }

const KNOWN_MESSAGES: readonly Message[] = [
  { id: "msg-1", type: "user" },
  {
    id: "msg-2",
    type: "assistant",
    model: { id: "big", providerID: "prov" },
    tokens: usage({ input: 1000, output: 500, reasoning: 100, read: 200, write: 200 }),
  },
]

const KNOWN_MODELS: readonly ModelLike[] = [{ id: "big", providerID: "prov", limit: { context: 10000 } }]

interface FakeSurfaceOptions {
  messages?: readonly Message[]
  sessionModel?: { id?: string; providerID?: string } | null
  models?: readonly ModelLike[]
  /** The session's location directory the `context` hook reads the config through. */
  location?: { directory?: string } | null
  /** A set parentID marks a subagent session the hook must skip. */
  parentID?: string | null
  /** The session's agent id the idle watchdog checks against the policy scope. */
  agent?: string | null
  /** Make `session.context` reject, proving the hook swallows the fault. */
  contextFails?: boolean
  /** Make `model.list` reject, proving the hook swallows the fault. */
  listFails?: boolean
  /** Make `session.get` reject, proving the hook swallows the fault. */
  getFails?: boolean
}

function fakeSurface(options: FakeSurfaceOptions = {}): {
  surface: ContextSurface
  calls: {
    context: string[]
    get: string[]
    list: number
    compact: Array<{ sessionID: string; delivery?: string }>
    synthetic: Array<{ sessionID: string; text: string }>
    interrupt: Array<{ sessionID: string; resume?: boolean }>
    /** The interleaved order of compact/synthetic/interrupt, for the checkpoint pair. */
    sequence: string[]
  }
  /** Seams the hook must never touch; non-zero means a safety violation. */
  safety: { wait: number; permission: number }
} {
  const {
    messages = [],
    sessionModel = null,
    models = [],
    location = { directory: "/fake/worktree" },
    parentID = null,
    agent = "codebase-navigator",
    contextFails = false,
    listFails = false,
    getFails = false,
  } = options
  const calls = {
    context: [] as string[],
    get: [] as string[],
    list: 0,
    compact: [] as Array<{ sessionID: string; delivery?: string }>,
    synthetic: [] as Array<{ sessionID: string; text: string }>,
    interrupt: [] as Array<{ sessionID: string; resume?: boolean }>,
    sequence: [] as string[],
  }
  const safety = { wait: 0, permission: 0 }
  const surface = {
    session: {
      async context(input: { sessionID: string }) {
        calls.context.push(input.sessionID)
        if (contextFails) throw new Error("session.context failed")
        return messages
      },
      async get(input: { sessionID: string }) {
        calls.get.push(input.sessionID)
        if (getFails) throw new Error("session.get failed")
        return { model: sessionModel, parentID, agent, location }
      },
      async compact(input: { sessionID: string; delivery?: "steer" | "queue" }) {
        calls.compact.push({ ...input })
        calls.sequence.push("compact")
        return {}
      },
      async synthetic(input: { sessionID: string; text: string }) {
        calls.synthetic.push({ ...input })
        calls.sequence.push("synthetic")
        return {}
      },
      async interrupt(input: { sessionID: string; resume?: boolean }) {
        calls.interrupt.push({ ...input })
        calls.sequence.push("interrupt")
        return {}
      },
      async wait() {
        safety.wait += 1
      },
    },
    model: {
      async list() {
        calls.list += 1
        if (listFails) throw new Error("model.list failed")
        return { data: models }
      },
    },
    permission: {
      async assert() {
        safety.permission += 1
      },
    },
  } as unknown as ContextSurface
  return { surface, calls, safety }
}

function fakeDeps(section: unknown, worktree = "/fake/worktree"): {
  deps: ContextDeps
  calls: { resolve: string[]; config: string[]; handover: Array<{ file: string; body: string }> }
} {
  const calls = { resolve: [] as string[], config: [] as string[], handover: [] as Array<{ file: string; body: string }> }
  const deps: ContextDeps = {
    async resolveWorktree(_context, project) {
      calls.resolve.push(project)
      return worktree
    },
    async readConfig(directory) {
      calls.config.push(directory)
      return section
    },
    async writeHandover(file, body) {
      calls.handover.push({ file, body })
    },
  }
  return { deps, calls }
}

async function statusWith(section: unknown, options: FakeSurfaceOptions = {}) {
  const { surface, calls } = fakeSurface(options)
  const { deps, calls: depCalls } = fakeDeps(section)
  const status = await contextStatus(surface, CONTEXT, "proj-x", deps)
  return { status, calls, depCalls }
}

describe("status action (fake session, model and config deps)", () => {
  test("status reads used/limit/percent/state/model/since through the injected seams", async () => {
    const { status, calls, depCalls } = await statusWith({}, {
      messages: KNOWN_MESSAGES,
      sessionModel: { id: "big", providerID: "prov" },
      models: KNOWN_MODELS,
    })

    expect(status).toEqual({
      used: 2000,
      limit: 10000,
      percent: 20,
      state: "ok",
      model: "prov/big",
      since: "msg-1",
    })
    // The fakes are what ran — project resolution, the config read and the
    // session surface — never a real CLI or session.
    expect(depCalls.resolve).toEqual(["proj-x"])
    expect(depCalls.config).toEqual(["/fake/worktree"])
    expect(calls.context).toEqual(["sess-1"])
    expect(calls.get).toEqual(["sess-1"])
    expect(calls.list).toBe(1)
  })

  test("status derives the state from the fake config's thresholds and floor", async () => {
    const options = {
      messages: KNOWN_MESSAGES,
      sessionModel: { id: "big", providerID: "prov" },
      models: KNOWN_MODELS,
    }
    // 20% and 2000 tokens: under both the pause threshold and the default
    // 4000-token floor.
    expect((await statusWith({}, options)).status.state).toBe("ok")
    // With the floor lowered, the same fill crosses an overridden pause threshold...
    expect((await statusWith({ pauseAtPercent: 15, hardAtPercent: 80, floorTokens: 1000 }, options)).status.state).toBe("over-pause")
    // ...and an overridden hard threshold (re-arm must stay strictly below pause).
    expect((await statusWith({ pauseAtPercent: 12, hardAtPercent: 15, rearmBelowPercent: 5, floorTokens: 1000 }, options)).status.state).toBe("over-hard")
    // ...but an overridden token floor still gates the band.
    expect((await statusWith({ pauseAtPercent: 10, hardAtPercent: 15, rearmBelowPercent: 5, floorTokens: 5000 }, options)).status.state).toBe("ok")
  })

  test("status is unknown with null numbers when the model or usage is absent", async () => {
    // Neither the session nor the step names a model: the limit is unknown
    // and the label is null too.
    const NO_REF_MESSAGES: readonly Message[] = [
      { id: "msg-1", type: "user" },
      { id: "msg-2", type: "assistant", tokens: usage({ input: 1000, output: 500, reasoning: 100, read: 200, write: 200 }) },
    ]
    const noModel = await statusWith({}, { messages: NO_REF_MESSAGES })
    expect(noModel.status).toEqual({ used: null, limit: null, percent: null, state: "unknown", model: null, since: "msg-1" })
    expect(noModel.status.percent).not.toBe(0)
    expect(noModel.calls.list).toBe(0)

    // A step model ref whose catalogue entry is missing: the label resolves
    // from the ref, but the reading is still unknown — never zero.
    const noInfo = await statusWith({}, { messages: KNOWN_MESSAGES })
    expect(noInfo.status.model).toBe("prov/big")
    expect(noInfo.status.used).toBeNull()
    expect(noInfo.status.percent).toBeNull()
    expect(noInfo.status.state).toBe("unknown")
    expect(noInfo.calls.list).toBe(1)

    // A resolved model but a partial usage: the step total is unknown, so the
    // whole reading is unknown — never the partial buckets and never zero.
    const partial: readonly Message[] = [
      { id: "msg-1", type: "user" },
      { id: "msg-2", type: "assistant", model: { id: "big", providerID: "prov" }, tokens: { input: 100 } },
    ]
    const noUsage = await statusWith({}, { messages: partial, sessionModel: { id: "big", providerID: "prov" }, models: KNOWN_MODELS })
    expect(noUsage.status.used).toBeNull()
    expect(noUsage.status.limit).toBeNull()
    expect(noUsage.status.percent).toBeNull()
    expect(noUsage.status.state).toBe("unknown")
    expect(noUsage.status.model).toBe("prov/big")

    // No messages at all: unknown and no window start.
    const empty = await statusWith({})
    expect(empty.status).toEqual({ used: null, limit: null, percent: null, state: "unknown", model: null, since: null })
  })

  test("status's since is the last completed compaction id", async () => {
    const messages: readonly Message[] = [
      { id: "m1", type: "user" },
      { id: "comp-1", type: "compaction", status: "completed" },
      { id: "m2", type: "user" },
      { id: "comp-running", type: "compaction", status: "running" },
    ]
    const { status } = await statusWith({}, { messages })
    expect(status.since).toBe("comp-1")
  })

  test("status's since falls back to the first message id, else null", async () => {
    expect((await statusWith({}, { messages: [{ id: "first" }, { id: "second" }] })).status.since).toBe("first")
    expect((await statusWith({}, { messages: [] })).status.since).toBeNull()
  })
})

// ---------------------------------------------------------------------------
// Phase 2: the per-step `context` hook and the `policy` action. The hook's
// per-session caches (fill, hysteresis bucket) are module-level Maps, so every
// case uses a fresh unique session id — no case ever inherits another's latch. The model catalogue is cached per
// provider/model, so a fresh model id per case keeps the measurements honest.

let sessionSeq = 0
let modelSeq = 0

/** A unique session id, so the hook's per-session state never leaks between cases. */
function uniqueSession(prefix: string): string {
  sessionSeq += 1
  return `${prefix}-${sessionSeq}`
}

/** A unique model (10 000-token window) and its catalogue entry. */
function uniqueModel(): { ref: { id: string; providerID: string }; info: ModelLike } {
  modelSeq += 1
  const id = `model-${modelSeq}`
  return { ref: { id, providerID: "prov" }, info: { id, providerID: "prov", limit: { context: 10000 } } }
}

/** One assistant step whose five-bucket total is `total` (so `total / 10000` percent). */
function stepAt(total: number, id = "step"): Message {
  return assistant(id, usage({ input: total - 400, output: 100, reasoning: 100, read: 100, write: 100 }))
}

/** A `ContextHookEvent` plus its observable `system` parts and `options`. */
function hookEvent(
  sessionID: string,
  ref: { id?: string; providerID?: string },
  agent = "codebase-navigator",
  maxTokens?: number,
): { event: ContextHookEvent; system: ContextHookEvent["system"]; options: ContextHookEvent["options"] } {
  const system: ContextHookEvent["system"] = []
  const options: ContextHookEvent["options"] = maxTokens === undefined ? {} : { maxTokens }
  return { event: { sessionID, model: ref, agent, system, options }, system, options }
}

describe("per-step context hook: stable nudge wording", () => {
  test("the pause nudge is one fixed text across steps and carries no percentage", async () => {
    const texts: string[] = []
    for (const total of [4500, 4700]) {
      const model = uniqueModel()
      const messages: Message[] = [stepAt(total)]
      const { surface } = fakeSurface({ messages, models: [model.info] })
      const { deps } = fakeDeps({})
      const { event, system } = hookEvent(uniqueSession("stable"), model.ref)
      await applyContextHook(surface, event, deps)
      expect(system).toHaveLength(1)
      texts.push(system[0].text)
    }
    // Byte-identical across the two steps of the same band...
    expect(texts[0]).toBe(NUDGE_TEXT.pause)
    expect(texts[1]).toBe(texts[0])
    // ...and never interpolating the live percentage.
    expect(texts[0]).not.toContain("%")
    expect(texts[0]).not.toContain("45")
    expect(texts[0]).not.toContain("47")
  })

  test("every in-band step pushes one fixed part, and the wording changes only when the band changes", async () => {
    const model = uniqueModel()
    const messages: Message[] = [stepAt(4500)]
    const { surface } = fakeSurface({ messages, models: [model.info] })
    const { deps } = fakeDeps({})
    const sessionID = uniqueSession("band")

    const first = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, first.event, deps)
    expect(first.system.map((part) => part.text)).toEqual([NUDGE_TEXT.pause])

    messages[0] = stepAt(4700) // same pause band
    const second = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, second.event, deps)
    // The next in-band step re-pushes one identical fixed part, so the request
    // prefix stays the same across the steps of the band.
    expect(second.system.map((part) => part.text)).toEqual([NUDGE_TEXT.pause])

    messages[0] = stepAt(6500) // hard band
    const third = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, third.event, deps)
    expect(third.system.map((part) => part.text)).toEqual([NUDGE_TEXT.hard])
    expect(third.system[0].text).not.toBe(NUDGE_TEXT.pause)

    messages[0] = stepAt(3000) // below the band: no push
    const calm = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, calm.event, deps)
    expect(calm.system).toHaveLength(0)
  })
})

describe("hysteresis decision (nextBucket)", () => {
  test("arms at the pause threshold and holds the latch through the band", () => {
    expect(nextBucket("fresh", fill(4000, 40), DEFAULT_POLICY)).toEqual({ bucket: "armed", nudge: "pause" })
    expect(nextBucket("armed", fill(4500, 45), DEFAULT_POLICY)).toEqual({ bucket: "armed", nudge: "pause" })
    expect(nextBucket("armed", fill(6500, 65), DEFAULT_POLICY)).toEqual({ bucket: "paused", nudge: "hard" })
    expect(nextBucket("paused", fill(4500, 45), DEFAULT_POLICY)).toEqual({ bucket: "paused", nudge: "pause" })
    expect(nextBucket("fresh", fill(3000, 30), DEFAULT_POLICY)).toEqual({ bucket: "fresh", nudge: null })
  })

  test("re-arms only strictly below 10, and a transient dip above re-arm holds", () => {
    expect(nextBucket("paused", fill(900, 9), DEFAULT_POLICY)).toEqual({ bucket: "fresh", nudge: null })
    expect(nextBucket("armed", fill(2000, 20), DEFAULT_POLICY)).toEqual({ bucket: "armed", nudge: null })
    expect(nextBucket("armed", fill(4200, 42), DEFAULT_POLICY)).toEqual({ bucket: "armed", nudge: "pause" })
    expect(nextBucket("armed", fill(null, null), DEFAULT_POLICY)).toEqual({ bucket: "armed", nudge: null })
  })
})

describe("per-step context hook: hysteresis", () => {
  test("pushes the band's fixed part on every in-band step and nothing below the band", async () => {
    const model = uniqueModel()
    const messages: Message[] = [stepAt(4200)]
    const { surface } = fakeSurface({ messages, models: [model.info] })
    const { deps } = fakeDeps({})
    const sessionID = uniqueSession("hyst")

    const armed = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, armed.event, deps)
    expect(armed.system.map((part) => part.text)).toEqual([NUDGE_TEXT.pause]) // armed at 42%

    messages[0] = stepAt(4500) // still in the pause band
    const held = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, held.event, deps)
    // Every in-band step re-pushes the same fixed part, one part this step.
    expect(held.system.map((part) => part.text)).toEqual([NUDGE_TEXT.pause])

    // A dip above the re-arm threshold is below the band: no push.
    messages[0] = stepAt(2000) // 20%
    const dip = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, dip.event, deps)
    expect(dip.system).toHaveLength(0)

    // The return to the band pushes the pause text again (one part this step).
    messages[0] = stepAt(4200)
    const back = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, back.event, deps)
    expect(back.system.map((part) => part.text)).toEqual([NUDGE_TEXT.pause])

    // Below the band it pushes nothing either.
    messages[0] = stepAt(500) // 5%
    const low = hookEvent(sessionID, model.ref)
    await applyContextHook(surface, low.event, deps)
    expect(low.system).toHaveLength(0)
  })
})

describe("maxTokens clamp", () => {
  test("clampMaxTokens reserves the nudge cost, bounded by the floor and the caller's budget", () => {
    expect(clampMaxTokens(8000, 4000, 100)).toBe(7900)
    expect(clampMaxTokens(8000, 4000, 5000)).toBe(4000) // never below the floor
    expect(clampMaxTokens(4500, 4000, 1000)).toBe(4000)
    expect(clampMaxTokens(8000, 4000, 0)).toBe(8000) // no nudge
    expect(clampMaxTokens(8000, 4000, -5)).toBe(8000)
    expect(clampMaxTokens(3000, 4000, 100)).toBe(3000) // a caller below the floor keeps its own value
    expect(clampMaxTokens(8000, 4000, 100)).toBeLessThanOrEqual(8000) // never above the caller's maxTokens
  })

  test("the hook clamps the outgoing budget by the pushed nudge's cost", async () => {
    const model = uniqueModel()
    const messages: Message[] = [stepAt(4500)]
    const { surface } = fakeSurface({ messages, models: [model.info] })
    const { deps } = fakeDeps({})
    const { event, system } = hookEvent(uniqueSession("clamp"), model.ref, "codebase-navigator", 8000)

    await applyContextHook(surface, event, deps)
    expect(system).toHaveLength(1)
    const cost = Math.ceil(NUDGE_TEXT.pause.length / 4)
    expect(event.options.maxTokens).toBe(clampMaxTokens(8000, 4000, cost))
    expect(event.options.maxTokens).toBe(8000 - cost)
    expect(event.options.maxTokens).toBeGreaterThanOrEqual(4000)
    expect(event.options.maxTokens).toBeLessThanOrEqual(8000)

    // A caller already below the floor keeps its own budget.
    const low = uniqueModel()
    const lowEvent = hookEvent(uniqueSession("clamp-low"), low.ref, "codebase-navigator", 3000)
    await applyContextHook(fakeSurface({ messages: [stepAt(4500)], models: [low.info] }).surface, lowEvent.event, deps)
    expect(lowEvent.system).toHaveLength(1)
    expect(lowEvent.options.maxTokens).toBe(3000)
  })

  test("the hook leaves maxTokens untouched when no nudge is pushed", async () => {
    // A fill below the pause threshold pushes nothing.
    const calm = uniqueModel()
    const calmEvent = hookEvent(uniqueSession("calm"), calm.ref, "codebase-navigator", 8000)
    await applyContextHook(fakeSurface({ messages: [stepAt(3000)], models: [calm.info] }).surface, calmEvent.event, fakeDeps({}).deps)
    expect(calmEvent.system).toHaveLength(0)
    expect(calmEvent.options.maxTokens).toBe(8000)

    // A second in-band step re-pushes the same fixed part and clamps again.
    const model = uniqueModel()
    const messages: Message[] = [stepAt(4500)]
    const { surface } = fakeSurface({ messages, models: [model.info] })
    const { deps } = fakeDeps({})
    const first = hookEvent(uniqueSession("calm-band"), model.ref, "codebase-navigator", 8000)
    await applyContextHook(surface, first.event, deps)
    expect(first.system).toHaveLength(1)
    const cost = Math.ceil(NUDGE_TEXT.pause.length / 4)
    expect(first.options.maxTokens).toBe(8000 - cost)
    messages[0] = stepAt(4700)
    const second = hookEvent(first.event.sessionID, model.ref, "codebase-navigator", 8000)
    await applyContextHook(surface, second.event, deps)
    expect(second.system).toHaveLength(1)
    expect(second.system[0].text).toBe(NUDGE_TEXT.pause)
    expect(second.options.maxTokens).toBe(8000 - cost)
  })
})

describe("policy action (fake resolution and config deps)", () => {
  test("every key resolves to its default", async () => {
    const { deps, calls } = fakeDeps({})
    const report = await contextPolicy(CONTEXT, "proj-x", deps)
    expect(report).toEqual({
      ...CONTEXT_POLICY_DEFAULTS,
      agents: [...CONTEXT_POLICY_DEFAULTS.agents],
      handover: { ...CONTEXT_POLICY_DEFAULTS.handover },
      inert: false,
      warnings: [],
    })
    expect(calls.resolve).toEqual(["proj-x"])
    expect(calls.config).toEqual(["/fake/worktree"])
  })

  test("an overridden key reports the override beside the defaults", async () => {
    const { deps } = fakeDeps({ pauseAtPercent: 35, enforce: "nudge" })
    const report = await contextPolicy(CONTEXT, "proj-x", deps)
    expect(report.pauseAtPercent).toBe(35)
    expect(report.enforce).toBe("nudge")
    expect(report.hardAtPercent).toBe(60)
    expect(report.rearmBelowPercent).toBe(10)
    expect(report.floorTokens).toBe(4000)
    expect(report.agents).toEqual(["codebase-navigator"])
    expect(report.replaceMode).toBe("handover-plus-tail")
    expect(report.inert).toBe(false)
  })

  test("the replacement mode is handover-plus-tail by default and handover-only when declared", async () => {
    expect((await contextPolicy(CONTEXT, "proj-x", fakeDeps({}).deps)).replaceMode).toBe("handover-plus-tail")
    expect((await contextPolicy(CONTEXT, "proj-x", fakeDeps({ replaceMode: "handover-only" }).deps)).replaceMode).toBe("handover-only")
  })

  test("an inert policy surfaces its warnings and defaults", async () => {
    const malformed = await contextPolicy(CONTEXT, "proj-x", fakeDeps({ pauseAtPercent: "40" }).deps)
    expect(malformed.inert).toBe(true)
    expect(malformed.warnings).toHaveLength(1)
    expect(malformed.warnings[0]).toContain("pauseAtPercent")
    expect(malformed.pauseAtPercent).toBe(40)

    const absent = await contextPolicy(CONTEXT, "proj-x", fakeDeps(undefined).deps)
    expect(absent.inert).toBe(true)
    expect(absent.warnings[0]).toContain("no `context` section")
    expect(absent.pauseAtPercent).toBe(40)
  })
})

describe("per-step context hook: safety", () => {
  test("no model or an unknown fill pushes nothing", async () => {
    // No model reference anywhere: the fill is unknown.
    const messages: Message[] = [stepAt(4500)]
    const { surface, safety } = fakeSurface({ messages })
    const { deps } = fakeDeps({})
    const { event, system } = hookEvent(uniqueSession("nomodel"), {})
    await applyContextHook(surface, event, deps)
    expect(system).toHaveLength(0)
    expect(safety.wait).toBe(0)
    expect(safety.permission).toBe(0)

    // A resolved model but a partial usage: the fill is unknown, never zero.
    const model = uniqueModel()
    const partial: Message[] = [{ id: "u", type: "user" }, { id: "a", type: "assistant", model: model.ref, tokens: { input: 4500 } }]
    const second = fakeSurface({ messages: partial, models: [model.info] })
    const secondEvent = hookEvent(uniqueSession("unknown"), model.ref)
    await applyContextHook(second.surface, secondEvent.event, deps)
    expect(secondEvent.system).toHaveLength(0)
    expect(second.safety.wait).toBe(0)
    expect(second.safety.permission).toBe(0)
  })

  test("a malformed or absent context section is inert, pushes nothing, but caches the fill", async () => {
    for (const section of [undefined, { pauseAtPercent: "40" }]) {
      const model = uniqueModel()
      const messages: Message[] = [stepAt(4500)]
      const { surface } = fakeSurface({ messages, models: [model.info] })
      const { deps } = fakeDeps(section)
      const sessionID = uniqueSession("inert")
      const { event, system } = hookEvent(sessionID, model.ref)
      await applyContextHook(surface, event, deps)
      expect(system).toHaveLength(0) // inert: no nudge

      // The fill was cached before the inert return, so `status` answers from it
      // even through a fresh surface with no messages of its own.
      const empty = fakeSurface({})
      const status = await contextStatus(empty.surface, { ...CONTEXT, sessionID }, "proj-x", fakeDeps({}).deps)
      expect(status.used).toBe(4500)
      expect(status.limit).toBe(10000)
      expect(status.percent).toBe(45)
      expect(status.state).toBe("over-pause")
    }
  })

  test("a rejecting session.context or model.list never throws", async () => {
    const { deps } = fakeDeps({})
    const model = uniqueModel()
    const failingContext = fakeSurface({ messages: [stepAt(4500)], models: [model.info], contextFails: true })
    const contextEvent = hookEvent(uniqueSession("reject-context"), model.ref)
    await expect(applyContextHook(failingContext.surface, contextEvent.event, deps)).resolves.toBeUndefined()
    expect(contextEvent.system).toHaveLength(0)

    const failingList = fakeSurface({ messages: [stepAt(4500)], models: [model.info], listFails: true })
    const listEvent = hookEvent(uniqueSession("reject-list"), model.ref)
    await expect(applyContextHook(failingList.surface, listEvent.event, deps)).resolves.toBeUndefined()
    expect(listEvent.system).toHaveLength(0)
    expect(failingList.safety.wait).toBe(0)
    expect(failingList.safety.permission).toBe(0)
  })

  test("a subagent session or an out-of-scope agent pushes nothing", async () => {
    const { deps } = fakeDeps({})
    const model = uniqueModel()
    const subagent = fakeSurface({ messages: [stepAt(4500)], models: [model.info], parentID: "parent-1" })
    const subagentEvent = hookEvent(uniqueSession("subagent"), model.ref)
    await applyContextHook(subagent.surface, subagentEvent.event, deps)
    expect(subagentEvent.system).toHaveLength(0)
    expect(subagent.calls.context).toHaveLength(0) // returned before reading the session

    const scoped = fakeSurface({ messages: [stepAt(4500)], models: [model.info] })
    const scopedEvent = hookEvent(uniqueSession("scope"), model.ref, "some-other-agent")
    await applyContextHook(scoped.surface, scopedEvent.event, deps)
    expect(scopedEvent.system).toHaveLength(0)
    expect(scoped.safety.wait).toBe(0)
    expect(scoped.safety.permission).toBe(0)
  })
})

// ---------------------------------------------------------------------------
// Phase 3: handover validation and its configured cap, the pending
// record-then-clear lifecycle, the `compaction` hook, the `handover` action and
// the resume text. The pending handover and handover-counter maps are
// module-level, so every case uses a fresh unique session id; the durable write
// (`writeHandover`) and the steer compaction (`session.compact`) are injected
// spies, so nothing touches the filesystem or a live session.

/** A state-descriptive body in the design §6.4 shape, well under the default cap. */
const HANDOVER_BODY = [
  "## Where we are",
  "- project: proj-x",
  "- branch: navigator-context-budget",
  "- worktree: /fake/worktree",
  "## Staged flow position",
  "- stage: 8",
  "- plan: navigator-context-budget",
  "- phase: 3",
  "## Next dispatch",
  "- next task is navigator-context-budget/plan.phase-03.task-4.",
].join("\n")

/** The default policy (6000-char handover cap) parsed from an empty section. */
const DEFAULT_HANDOVER_POLICY = parseContextPolicy({})

/** Narrows a handover reply to its success shape, failing the case on a refusal. */
function expectReply(reply: HandoverReply | { error: string }): HandoverReply {
  if ("error" in reply) throw new Error(`unexpected handover refusal: ${reply.error}`)
  return reply
}

describe("handover validation and the configured cap", () => {
  test("a state-descriptive body under the cap is accepted with its measurement", () => {
    expect(validateHandover(HANDOVER_BODY, DEFAULT_HANDOVER_POLICY)).toEqual({
      valid: true,
      chars: HANDOVER_BODY.length,
      cap: 6000,
      within: true,
      reason: null,
    })
  })

  test("an over-cap body is refused with a reason naming the cap", () => {
    const validation = validateHandover("x".repeat(6001), DEFAULT_HANDOVER_POLICY)
    expect(validation.valid).toBe(false)
    expect(validation.within).toBe(false)
    expect(validation.chars).toBe(6001)
    expect(validation.cap).toBe(6000)
    expect(validation.reason).toContain("6001")
    expect(validation.reason).toContain("6000-char cap")
  })

  test("the configured cap replaces the default for both the measurement and the refusal", () => {
    const policy = parseContextPolicy({ handover: { maxChars: 200 } })
    expect(validateHandover("y".repeat(200), policy)).toEqual({
      valid: true,
      chars: 200,
      cap: 200,
      within: true,
      reason: null,
    })
    const overCap = validateHandover("y".repeat(201), policy)
    expect(overCap.valid).toBe(false)
    expect(overCap.cap).toBe(200)
    expect(overCap.within).toBe(false)
    expect(overCap.reason).toContain("200-char cap")
  })

  test("an absent, empty, whitespace-only or malformed body is refused", () => {
    expect(validateHandover(undefined, DEFAULT_HANDOVER_POLICY)).toEqual({
      valid: false,
      chars: 0,
      cap: 6000,
      within: true,
      reason: "the handover body is absent",
    })
    expect(validateHandover(null, DEFAULT_HANDOVER_POLICY).reason).toBe("the handover body is absent")
    // A non-string value is as absent as an omitted one.
    expect(validateHandover(42 as unknown as string, DEFAULT_HANDOVER_POLICY).reason).toBe("the handover body is absent")
    for (const body of ["", "  \n\t "]) {
      const validation = validateHandover(body, DEFAULT_HANDOVER_POLICY)
      expect(validation.valid).toBe(false)
      expect(validation.reason).toBe("the handover body is empty")
      expect(validation.chars).toBe(body.length)
    }
  })
})

describe("handover action (fake surface, write spy and compact spy)", () => {
  test("a valid body writes the scratch copy, records the pending handover and queues one steer compaction", async () => {
    const { surface, calls } = fakeSurface({})
    const { deps, calls: depCalls } = fakeDeps({})
    const sessionID = uniqueSession("handover")
    const reply = expectReply(
      await contextHandover(
        surface,
        { ...CONTEXT, sessionID },
        "proj-x",
        { body: HANDOVER_BODY, nextTask: "proj-x/plan.phase-03.task-4", nextAgent: "agent.implementer" },
        deps,
      ),
    )

    expect(reply.path).toBe("/fake/worktree/apg/.scratch/handover-proj-x-1.md")
    expect(reply.chars).toBe(HANDOVER_BODY.length)
    expect(reply.cap).toBe(6000)
    expect(reply.note.length).toBeGreaterThan(0)
    expect(reply.note).toContain("handover")
    // The durable copy saw the same path and body the reply names.
    expect(depCalls.handover).toEqual([{ file: reply.path, body: HANDOVER_BODY }])
    // Exactly one steer compaction, for this session.
    expect(calls.compact).toEqual([{ sessionID, delivery: "steer" }])
  })

  test("a refused body writes nothing, queues nothing and reports the reason", async () => {
    const refusals: Array<{ input: { body?: string }; reason: string }> = [
      { input: {}, reason: "the handover body is absent" },
      { input: { body: "   " }, reason: "the handover body is empty" },
      { input: { body: "x".repeat(6001) }, reason: "6000-char cap" },
    ]
    for (const { input, reason } of refusals) {
      const { surface, calls } = fakeSurface({})
      const { deps, calls: depCalls } = fakeDeps({})
      const reply = await contextHandover(surface, { ...CONTEXT, sessionID: uniqueSession("refused") }, "proj-x", input, deps)
      if (!("error" in reply)) throw new Error("expected a refusal")
      expect(reply.error).toContain(reason)
      expect(depCalls.handover).toHaveLength(0)
      expect(calls.compact).toHaveLength(0)
    }
  })
})

describe("pending handover lifecycle and the compaction hook", () => {
  test("the hook answers the session's pending handover, then clears it", async () => {
    const sessionID = uniqueSession("pending")
    const { surface } = fakeSurface({})
    const { deps } = fakeDeps({})
    expectReply(await contextHandover(surface, { ...CONTEXT, sessionID }, "proj-x", { body: HANDOVER_BODY }, deps))

    const event: CompactionHookEvent = { sessionID }
    await applyCompactionHook(event)
    expect(event.result).toEqual({ summary: HANDOVER_BODY, metadata: { apg: "handover" } })
    // No `native` summary: the guard supplies only the handover text.
    expect(event.result?.native).toBeUndefined()

    // The pending value was consumed: a second compaction leaves the engine's
    // own summary in force.
    const second: CompactionHookEvent = { sessionID }
    await applyCompactionHook(second)
    expect(second.result).toBeUndefined()
  })

  test("a compaction with no pending handover is left untouched and does not throw", async () => {
    const event: CompactionHookEvent = { sessionID: uniqueSession("no-pending") }
    await expect(applyCompactionHook(event)).resolves.toBeUndefined()
    expect(event.result).toBeUndefined()

    // Another session's pending handover is not answered either, and stays
    // recorded for its own session's compaction.
    const pendingSession = uniqueSession("other-pending")
    const { surface } = fakeSurface({})
    const { deps } = fakeDeps({})
    expectReply(await contextHandover(surface, { ...CONTEXT, sessionID: pendingSession }, "proj-x", { body: HANDOVER_BODY }, deps))
    const unrelated: CompactionHookEvent = { sessionID: uniqueSession("unrelated") }
    await applyCompactionHook(unrelated)
    expect(unrelated.result).toBeUndefined()
    const own: CompactionHookEvent = { sessionID: pendingSession }
    await applyCompactionHook(own)
    expect(own.result?.summary).toBe(HANDOVER_BODY)
  })
})

describe("resume text from the recorded position", () => {
  const TASK = "proj-x/plan.phase-03.task-4"
  const AGENT = "agent.implementer"

  test("a task and agent position names both", () => {
    expect(resumeText({ task: TASK, agent: AGENT })).toBe(`Resume: the next dispatch is ${AGENT} against ${TASK}.`)
  })

  test("a task-only or agent-only position names the present one", () => {
    expect(resumeText({ task: TASK })).toBe(`Resume: the next task is ${TASK}.`)
    expect(resumeText({ task: TASK })).not.toContain(AGENT)
    expect(resumeText({ agent: AGENT })).toBe(`Resume: the next dispatch is to ${AGENT}.`)
    expect(resumeText({ agent: AGENT })).not.toContain(TASK)
  })

  test("an empty position yields the generic resume sentence", () => {
    expect(resumeText({})).toBe("Resume from the handover document.")
    expect(resumeText(null)).toBe("Resume from the handover document.")
    expect(resumeText(undefined)).toBe("Resume from the handover document.")
  })

  test("the recorded pending position resumes the next dispatch", () => {
    const pending = pendingHandover(HANDOVER_BODY, { task: TASK, agent: AGENT })
    expect(pending.body).toBe(HANDOVER_BODY)
    expect(resumeText(pending.position)).toBe(resumeText({ task: TASK, agent: AGENT }))
    expect(resumeText(pending.position)).toContain(TASK)
    expect(resumeText(pending.position)).toContain(AGENT)
  })
})

// ---------------------------------------------------------------------------
// Phase 4: the per-band idle watchdog, interrupt enforcement and the phase-4
// safety floor. The watchdog, fill, bucket and pending maps are module-level, so
// every case uses a fresh unique session id; the synthetic and interrupt calls
// are fake-surface spies, so no live session runs.

const INTERRUPT_POLICY = parseContextPolicy({ enforce: "interrupt" })
const NUDGE_POLICY = parseContextPolicy({ enforce: "nudge" })
const INERT_POLICY = parseContextPolicy(undefined, () => {})

describe("watchdog per-band re-admission (library)", () => {
  const POSITION = { task: "proj-x/plan.phase-04.task-3", agent: "agent.implementer" }
  const PENDING = pendingHandover(HANDOVER_BODY, POSITION)
  const FRESH = { band: null, done: false }

  test("admission at the pause threshold records the gauge band", () => {
    // Exactly the pause threshold (40%) at the token floor admits once.
    expect(watchdogDecision(FRESH, fill(4000, 40), null, DEFAULT_POLICY)).toEqual({
      action: "admit-write-handover",
      admit: WATCHDOG_WRITE_HANDOVER,
      state: { band: 40, done: false },
    })
    // The hard band admits the same fixed instruction, never a percentage.
    expect(watchdogDecision(FRESH, fill(6500, 65), undefined, DEFAULT_POLICY)).toEqual({
      action: "admit-write-handover",
      admit: WATCHDOG_WRITE_HANDOVER,
      state: { band: 65, done: false },
    })
  })

  test("no second admission within the same band", () => {
    expect(watchdogDecision({ band: 45, done: false }, fill(4500, 45), null, DEFAULT_POLICY)).toEqual({
      action: "none",
      admit: null,
      state: { band: 45, done: false },
    })
  })

  test("re-admission at the next one-percent band", () => {
    expect(watchdogDecision({ band: 45, done: false }, fill(4600, 46), null, DEFAULT_POLICY)).toEqual({
      action: "admit-write-handover",
      admit: WATCHDOG_WRITE_HANDOVER,
      state: { band: 46, done: false },
    })
  })

  test("a multi-percent jump admits once, then the next band on a later visit", () => {
    const jumped = watchdogDecision({ band: 45, done: false }, fill(5200, 52), null, DEFAULT_POLICY)
    expect(jumped).toEqual({
      action: "admit-write-handover",
      admit: WATCHDOG_WRITE_HANDOVER,
      state: { band: 52, done: false },
    })
    // The same visit's recorded band admits nothing again...
    expect(watchdogDecision(jumped.state, fill(5200, 52), null, DEFAULT_POLICY)).toEqual({
      action: "none",
      admit: null,
      state: { band: 52, done: false },
    })
    // ...and the next band re-admits.
    expect(watchdogDecision(jumped.state, fill(5300, 53), null, DEFAULT_POLICY)).toEqual({
      action: "admit-write-handover",
      admit: WATCHDOG_WRITE_HANDOVER,
      state: { band: 53, done: false },
    })
  })

  test("a pending handover queues the checkpoint and resume once, marking it done", () => {
    expect(watchdogDecision({ band: 45, done: false }, fill(4500, 45), PENDING, DEFAULT_POLICY)).toEqual({
      action: "queue-checkpoint-and-resume",
      admit: resumeText(POSITION),
      state: { band: 45, done: true },
    })
    // A pending handover is honoured even before the band advances.
    expect(watchdogDecision(FRESH, fill(4500, 45), PENDING, DEFAULT_POLICY)).toEqual({
      action: "queue-checkpoint-and-resume",
      admit: resumeText(POSITION),
      state: { band: null, done: true },
    })
    // A completed state never acts again, with or without the handover.
    expect(watchdogDecision({ band: 45, done: true }, fill(4500, 45), PENDING, DEFAULT_POLICY)).toEqual({
      action: "none",
      admit: null,
      state: { band: 45, done: true },
    })
    expect(watchdogDecision({ band: 45, done: true }, fill(6500, 65), null, DEFAULT_POLICY)).toEqual({
      action: "none",
      admit: null,
      state: { band: 45, done: true },
    })
  })

  test("a below-pause fill resets the band, so re-crossing the threshold admits again", () => {
    const reset = watchdogDecision({ band: 45, done: false }, fill(3000, 30), null, DEFAULT_POLICY)
    expect(reset).toEqual({ action: "none", admit: null, state: { band: null, done: false } })
    // Re-crossing at the same band it last admitted is admitted again after the reset.
    expect(watchdogDecision(reset.state, fill(4500, 45), null, DEFAULT_POLICY)).toEqual({
      action: "admit-write-handover",
      admit: WATCHDOG_WRITE_HANDOVER,
      state: { band: 45, done: false },
    })
  })

  test("the floor gate: a known fill under floorTokens resets the band and admits nothing over pause", () => {
    // 3900 used is under the default 4000 floor while its raw 45% is over the 40% pause.
    const floored = watchdogDecision({ band: 45, done: false }, fill(3900, 45), null, DEFAULT_POLICY)
    expect(floored).toEqual({ action: "none", admit: null, state: { band: null, done: false } })
    // The ladder re-arms from the reset, not from a raw-percent gate.
    expect(watchdogDecision(floored.state, fill(4100, 41), null, DEFAULT_POLICY)).toEqual({
      action: "admit-write-handover",
      admit: WATCHDOG_WRITE_HANDOVER,
      state: { band: 41, done: false },
    })
  })

  test("an unknown fill admits nothing and preserves the recorded band", () => {
    for (const band of [null, 45]) {
      expect(watchdogDecision({ band, done: false }, fill(null, null), null, DEFAULT_POLICY)).toEqual({
        action: "none",
        admit: null,
        state: { band, done: false },
      })
    }
  })

  test("an inert policy or the nudge level admits nothing", () => {
    expect(watchdogDecision(FRESH, fill(4500, 45), null, INERT_POLICY)).toEqual({ action: "none", admit: null, state: FRESH })
    // `nudge` adds nothing beyond the phase-2 per-step nudge.
    expect(watchdogDecision(FRESH, fill(4500, 45), null, NUDGE_POLICY)).toEqual({ action: "none", admit: null, state: FRESH })
    expect(watchdogDecision({ band: 45, done: false }, fill(4500, 45), PENDING, NUDGE_POLICY)).toEqual({
      action: "none",
      admit: null,
      state: { band: 45, done: false },
    })
  })

  test("interrupt enforcement still re-instructs at the pause band", () => {
    expect(watchdogDecision(FRESH, fill(4500, 45), null, INTERRUPT_POLICY)).toEqual({
      action: "admit-write-handover",
      admit: WATCHDOG_WRITE_HANDOVER,
      state: { band: 45, done: false },
    })
  })

  test("the fixed instruction carries no percentage", () => {
    const admitted = watchdogDecision(FRESH, fill(4500, 45), null, DEFAULT_POLICY)
    expect(admitted.admit).toBe(WATCHDOG_WRITE_HANDOVER)
    expect(admitted.admit).not.toContain("%")
    expect(admitted.admit).not.toContain("45")
  })
})

describe("interrupt decision (library)", () => {
  test("ENFORCEMENT_LEVELS is exactly nudge, watchdog, interrupt", () => {
    expect([...ENFORCEMENT_LEVELS]).toEqual(["nudge", "watchdog", "interrupt"])
    expect(ENFORCEMENT_LEVELS).toHaveLength(3)
    expect(ENFORCEMENT_LEVELS).not.toContain("force")
    expect(DEFAULT_ENFORCEMENT).toBe("watchdog")
  })

  test("resolveEnforcement maps each level and falls back to watchdog, never force", () => {
    expect(resolveEnforcement("nudge")).toBe("nudge")
    expect(resolveEnforcement("watchdog")).toBe("watchdog")
    expect(resolveEnforcement("interrupt")).toBe("interrupt")
    expect(resolveEnforcement("force")).toBe("watchdog")
    expect(resolveEnforcement("INTERRUPT")).toBe("watchdog")
    expect(resolveEnforcement(undefined)).toBe("watchdog")
    expect(resolveEnforcement(null)).toBe("watchdog")
    expect(resolveEnforcement(42)).toBe("watchdog")
  })

  test("shouldInterrupt is true only at/over hard under enforce interrupt", () => {
    expect(shouldInterrupt(fill(6500, 65), INTERRUPT_POLICY)).toBe(true)
    expect(shouldInterrupt(fill(6000, 60), INTERRUPT_POLICY)).toBe(true)
    expect(shouldInterrupt(fill(10000, 100), INTERRUPT_POLICY)).toBe(true)
    // Below the hard threshold, even when over pause.
    expect(shouldInterrupt(fill(5900, 59), INTERRUPT_POLICY)).toBe(false)
    expect(shouldInterrupt(fill(4500, 45), INTERRUPT_POLICY)).toBe(false)
    // Any other enforcement level never interrupts.
    expect(shouldInterrupt(fill(6500, 65), DEFAULT_POLICY)).toBe(false)
    expect(shouldInterrupt(fill(6500, 65), NUDGE_POLICY)).toBe(false)
    // An inert policy or an unknown fill never triggers.
    expect(shouldInterrupt(fill(6500, 65), INERT_POLICY)).toBe(false)
    expect(shouldInterrupt(fill(null, null), INTERRUPT_POLICY)).toBe(false)
    expect(shouldInterrupt({ used: 6500, limit: null, percent: null }, INTERRUPT_POLICY)).toBe(false)
  })
})

describe("experimental.idle watchdog hook (fake surface)", () => {
  test("a first over-pause visit admits the write-handover instruction and never compacts", async () => {
    const model = uniqueModel()
    const { surface, calls, safety } = fakeSurface({ messages: [stepAt(4500)], sessionModel: model.ref, models: [model.info] })
    const { deps } = fakeDeps({})
    const sessionID = uniqueSession("idle-first")

    await applyIdleHook(surface, { sessionID }, deps)
    expect(calls.synthetic).toEqual([{ sessionID, text: WATCHDOG_WRITE_HANDOVER }])
    expect(calls.compact).toHaveLength(0)
    expect(calls.interrupt).toHaveLength(0)
    expect(safety.wait).toBe(0)
    expect(safety.permission).toBe(0)
  })

  test("a later visit with a pending handover compacts, then admits the resume once", async () => {
    const model = uniqueModel()
    const { surface, calls } = fakeSurface({ messages: [stepAt(4500)], sessionModel: model.ref, models: [model.info] })
    const { deps } = fakeDeps({})
    const sessionID = uniqueSession("idle-second")
    const position = { task: "proj-x/plan.phase-04.task-3", agent: "agent.implementer" }

    await applyIdleHook(surface, { sessionID }, deps)
    expect(calls.synthetic).toEqual([{ sessionID, text: WATCHDOG_WRITE_HANDOVER }])
    expect(calls.compact).toHaveLength(0)

    // The handover action records the pending value (and queues its own phase-3
    // steer compaction); clear the spies so the idle visit is measured alone.
    expectReply(
      await contextHandover(
        surface,
        { ...CONTEXT, sessionID },
        "proj-x",
        { body: HANDOVER_BODY, nextTask: position.task, nextAgent: position.agent },
        deps,
      ),
    )
    calls.compact.length = 0
    calls.synthetic.length = 0
    calls.sequence.length = 0

    await applyIdleHook(surface, { sessionID }, deps)
    expect(calls.compact).toEqual([{ sessionID, delivery: "steer" }])
    expect(calls.synthetic).toEqual([{ sessionID, text: resumeText(position) }])
    // Compact first: the checkpoint is promoted ahead of the resume prompt.
    expect(calls.sequence).toEqual(["compact", "synthetic"])

    // A third visit admits nothing and never compacts: the loop is bounded.
    await applyIdleHook(surface, { sessionID }, deps)
    expect(calls.compact).toHaveLength(1)
    expect(calls.synthetic).toHaveLength(1)
  })

  test("a repeat visit in the same band admits no second instruction and never compacts", async () => {
    const model = uniqueModel()
    const { surface, calls } = fakeSurface({ messages: [stepAt(4500)], sessionModel: model.ref, models: [model.info] })
    const { deps } = fakeDeps({})
    const sessionID = uniqueSession("idle-no-handover")

    await applyIdleHook(surface, { sessionID }, deps)
    await applyIdleHook(surface, { sessionID }, deps)
    expect(calls.synthetic).toHaveLength(1)
    expect(calls.compact).toHaveLength(0)
  })

  test("a nudge policy, an unknown fill or a fill under pause admits nothing", async () => {
    const nudgeModel = uniqueModel()
    const nudge = fakeSurface({ messages: [stepAt(4500)], sessionModel: nudgeModel.ref, models: [nudgeModel.info] })
    await applyIdleHook(nudge.surface, { sessionID: uniqueSession("idle-nudge") }, fakeDeps({ enforce: "nudge" }).deps)
    expect(nudge.calls.synthetic).toHaveLength(0)
    expect(nudge.calls.compact).toHaveLength(0)

    const unknown = fakeSurface({})
    await applyIdleHook(unknown.surface, { sessionID: uniqueSession("idle-unknown") }, fakeDeps({}).deps)
    expect(unknown.calls.synthetic).toHaveLength(0)
    expect(unknown.calls.compact).toHaveLength(0)

    const calmModel = uniqueModel()
    const calm = fakeSurface({ messages: [stepAt(3000)], sessionModel: calmModel.ref, models: [calmModel.info] })
    await applyIdleHook(calm.surface, { sessionID: uniqueSession("idle-calm") }, fakeDeps({}).deps)
    expect(calm.calls.synthetic).toHaveLength(0)
    expect(calm.calls.compact).toHaveLength(0)
  })

  test("the floor gate: a below-floor fill with a raw percent over pause admits nothing", async () => {
    // 3900 tokens is under the 4000 floor but 43% of a 9000-token window, over the 40% pause.
    const model = { id: "floor-9000", providerID: "prov", limit: { context: 9000 } }
    const floored = fakeSurface({ messages: [stepAt(3900)], sessionModel: { id: model.id, providerID: "prov" }, models: [model] })
    await applyIdleHook(floored.surface, { sessionID: uniqueSession("idle-floor") }, fakeDeps({}).deps)
    expect(floored.calls.synthetic).toHaveLength(0)
    expect(floored.calls.compact).toHaveLength(0)
  })

  test("the idle hook skips a subagent and an out-of-scope agent", async () => {
    const model = uniqueModel()
    const subagent = fakeSurface({ messages: [stepAt(4500)], sessionModel: model.ref, models: [model.info], parentID: "parent-1" })
    await applyIdleHook(subagent.surface, { sessionID: uniqueSession("idle-subagent") }, fakeDeps({}).deps)
    expect(subagent.calls.context).toHaveLength(0) // returned before measuring
    expect(subagent.calls.synthetic).toHaveLength(0)

    const scopedModel = uniqueModel()
    const scoped = fakeSurface({ messages: [stepAt(4500)], sessionModel: scopedModel.ref, models: [scopedModel.info], agent: "some-other-agent" })
    await applyIdleHook(scoped.surface, { sessionID: uniqueSession("idle-scope") }, fakeDeps({}).deps)
    expect(scoped.calls.synthetic).toHaveLength(0)
    expect(scoped.safety.wait).toBe(0)
    expect(scoped.safety.permission).toBe(0)
  })

  test("the idle hook never throws on a rejecting seam or an unknown reading", async () => {
    const model = uniqueModel()
    const contextFails = fakeSurface({ messages: [stepAt(4500)], sessionModel: model.ref, models: [model.info], contextFails: true })
    await expect(applyIdleHook(contextFails.surface, { sessionID: uniqueSession("idle-reject-context") }, fakeDeps({}).deps)).resolves.toBeUndefined()
    expect(contextFails.calls.synthetic).toHaveLength(0)

    const listFails = fakeSurface({ messages: [stepAt(4500)], sessionModel: model.ref, models: [model.info], listFails: true })
    await expect(applyIdleHook(listFails.surface, { sessionID: uniqueSession("idle-reject-list") }, fakeDeps({}).deps)).resolves.toBeUndefined()
    expect(listFails.calls.synthetic).toHaveLength(0)

    const getFails = fakeSurface({ messages: [stepAt(4500)], sessionModel: model.ref, models: [model.info], getFails: true })
    await expect(applyIdleHook(getFails.surface, { sessionID: uniqueSession("idle-reject-get") }, fakeDeps({}).deps)).resolves.toBeUndefined()
    expect(getFails.calls.synthetic).toHaveLength(0)
    expect(getFails.safety.wait).toBe(0)
    expect(getFails.safety.permission).toBe(0)
  })
})

describe("context hook interrupt enforcement (fake surface)", () => {
  test("at/over hard under enforce interrupt interrupts exactly once and still nudges", async () => {
    const model = uniqueModel()
    const { surface, calls, safety } = fakeSurface({ messages: [stepAt(6500)], models: [model.info] })
    const sessionID = uniqueSession("interrupt-hard")
    const { event, system } = hookEvent(sessionID, model.ref)

    await applyContextHook(surface, event, fakeDeps({ enforce: "interrupt" }).deps)
    expect(system.map((part) => part.text)).toEqual([NUDGE_TEXT.hard])
    expect(calls.interrupt).toEqual([{ sessionID }])
    expect(safety.wait).toBe(0)
    expect(safety.permission).toBe(0)

    // Exactly at the hard threshold, a fresh session also interrupts.
    const atHardModel = uniqueModel()
    const atHard = fakeSurface({ messages: [stepAt(6000)], models: [atHardModel.info] })
    const atHardSession = uniqueSession("interrupt-at-hard")
    await applyContextHook(atHard.surface, hookEvent(atHardSession, atHardModel.ref).event, fakeDeps({ enforce: "interrupt" }).deps)
    expect(atHard.calls.interrupt).toEqual([{ sessionID: atHardSession }])
  })

  test("nudge and watchdog levels, a below-hard fill, an unknown fill or an inert policy never interrupt", async () => {
    // `nudge`: the phase-2 per-step nudge still fires, but nothing interrupts.
    const nudgeModel = uniqueModel()
    const nudge = fakeSurface({ messages: [stepAt(6500)], models: [nudgeModel.info] })
    const nudgeEvent = hookEvent(uniqueSession("interrupt-nudge"), nudgeModel.ref)
    await applyContextHook(nudge.surface, nudgeEvent.event, fakeDeps({ enforce: "nudge" }).deps)
    expect(nudge.calls.interrupt).toHaveLength(0)
    expect(nudgeEvent.system.map((part) => part.text)).toEqual([NUDGE_TEXT.hard])

    // The default watchdog level.
    const watchdogModel = uniqueModel()
    const watchdog = fakeSurface({ messages: [stepAt(6500)], models: [watchdogModel.info] })
    await applyContextHook(watchdog.surface, hookEvent(uniqueSession("interrupt-watchdog"), watchdogModel.ref).event, fakeDeps({}).deps)
    expect(watchdog.calls.interrupt).toHaveLength(0)

    // Interrupt policy but only over pause, below hard.
    const pauseModel = uniqueModel()
    const pause = fakeSurface({ messages: [stepAt(4500)], models: [pauseModel.info] })
    const pauseEvent = hookEvent(uniqueSession("interrupt-pause"), pauseModel.ref)
    await applyContextHook(pause.surface, pauseEvent.event, fakeDeps({ enforce: "interrupt" }).deps)
    expect(pause.calls.interrupt).toHaveLength(0)
    expect(pauseEvent.system.map((part) => part.text)).toEqual([NUDGE_TEXT.pause])

    // An unknown fill (no model) under interrupt.
    const unknown = fakeSurface({ messages: [stepAt(6500)] })
    await applyContextHook(unknown.surface, hookEvent(uniqueSession("interrupt-unknown"), {}).event, fakeDeps({ enforce: "interrupt" }).deps)
    expect(unknown.calls.interrupt).toHaveLength(0)

    // An inert policy: the malformed section leaves the watchdog defaults inert.
    const inertModel = uniqueModel()
    const inert = fakeSurface({ messages: [stepAt(6500)], models: [inertModel.info] })
    const inertEvent = hookEvent(uniqueSession("interrupt-inert"), inertModel.ref)
    await applyContextHook(inert.surface, inertEvent.event, fakeDeps({ enforce: "interrupt", pauseAtPercent: "40" }).deps)
    expect(inert.calls.interrupt).toHaveLength(0)
    expect(inertEvent.system).toHaveLength(0)
  })

  test("a rejecting session.context or model.list never throws and never interrupts", async () => {
    const model = uniqueModel()
    const contextFails = fakeSurface({ messages: [stepAt(6500)], models: [model.info], contextFails: true })
    const contextEvent = hookEvent(uniqueSession("interrupt-reject-context"), model.ref)
    await expect(
      applyContextHook(contextFails.surface, contextEvent.event, fakeDeps({ enforce: "interrupt" }).deps),
    ).resolves.toBeUndefined()
    expect(contextEvent.system).toHaveLength(0)
    expect(contextFails.calls.interrupt).toHaveLength(0)

    const listFails = fakeSurface({ messages: [stepAt(6500)], models: [model.info], listFails: true })
    const listEvent = hookEvent(uniqueSession("interrupt-reject-list"), model.ref)
    await expect(applyContextHook(listFails.surface, listEvent.event, fakeDeps({ enforce: "interrupt" }).deps)).resolves.toBeUndefined()
    expect(listFails.calls.interrupt).toHaveLength(0)
    expect(listFails.safety.wait).toBe(0)
    expect(listFails.safety.permission).toBe(0)
  })
})

describe("phase-4 hook safety floor", () => {
  test("every hook swallows a fault and no hook awaits wait or calls permission.assert", async () => {
    const { surface, calls, safety } = fakeSurface({ messages: [stepAt(6500)], contextFails: true })
    await expect(
      applyContextHook(surface, hookEvent(uniqueSession("fault-context"), {}).event, fakeDeps({ enforce: "interrupt" }).deps),
    ).resolves.toBeUndefined()
    await expect(applyIdleHook(surface, { sessionID: uniqueSession("fault-idle") }, fakeDeps({}).deps)).resolves.toBeUndefined()

    const compaction: CompactionHookEvent = { sessionID: uniqueSession("fault-compaction") }
    await expect(applyCompactionHook(compaction)).resolves.toBeUndefined()
    expect(compaction.result).toBeUndefined()

    expect(calls.interrupt).toHaveLength(0)
    expect(calls.synthetic).toHaveLength(0)
    expect(safety.wait).toBe(0)
    expect(safety.permission).toBe(0)
  })
})
