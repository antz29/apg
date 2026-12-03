// Unit/integration tests for the pure context-budget library
// (`opencode-suite/lib/context_budget.ts`) and the `apg_context` status action
// (`opencode-suite/tools/apg_context.ts`).
//
// Runner: `bun test`. Every seam is faked — the session surface
// (`session.context` / `session.get` / `model.list`) and the status action's
// `ContextDeps` (`resolveWorktree` / `readConfig`) — so no live session, no
// filesystem, no subprocess and no network runs. Phase 1 only: the fill
// arithmetic, the threshold/hysteresis table, the policy parser, the handover
// cap and `status`; the `handover`/`policy` actions and every hook arrive in
// later phases.
import { describe, expect, test } from "bun:test"

import type { ToolContext } from "../lib/apg.ts"
import {
  CONTEXT_POLICY_DEFAULTS,
  belowRearm,
  contextLimit,
  contextState,
  measureFill,
  measureHandover,
  parseContextPolicy,
  totalTokens,
  type ContextPolicy,
  type FillReading,
  type ModelLike,
  type SessionMessageLike,
  type TokenUsageLike,
} from "../lib/context_budget.ts"
import { contextStatus, type ContextDeps, type ContextSurface } from "../tools/apg_context.ts"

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
}

function fakeSurface(options: FakeSurfaceOptions = {}): {
  surface: ContextSurface
  calls: { context: string[]; get: string[]; list: number }
} {
  const { messages = [], sessionModel = null, models = [] } = options
  const calls = { context: [] as string[], get: [] as string[], list: 0 }
  const surface: ContextSurface = {
    session: {
      async context(input) {
        calls.context.push(input.sessionID)
        return messages
      },
      async get(input) {
        calls.get.push(input.sessionID)
        return { model: sessionModel }
      },
    },
    model: {
      async list() {
        calls.list += 1
        return { data: models }
      },
    },
  }
  return { surface, calls }
}

function fakeDeps(section: unknown, worktree = "/fake/worktree"): {
  deps: ContextDeps
  calls: { resolve: string[]; config: string[] }
} {
  const calls = { resolve: [] as string[], config: [] as string[] }
  const deps: ContextDeps = {
    async resolveWorktree(_context, project) {
      calls.resolve.push(project)
      return worktree
    },
    async readConfig(directory) {
      calls.config.push(directory)
      return section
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
