// Unit/integration tests for the pure context-budget library
// (`opencode-suite/lib/context_budget.ts`) and the `apg_context` status action
// (`opencode-suite/tools/apg_context.ts`).
//
// Runner: `bun test`. Every seam is faked — the session surface
// (`session.context` / `session.get` / `session.compact` / `model.list`) and
// the actions' `ContextDeps` (`resolveWorktree` / `readConfig` /
// `writeHandover`) — so no live session, no filesystem, no subprocess and no
// network runs. The fill arithmetic, the threshold table, the policy parser,
// handover validation and its cap, the status/policy/handover actions, the
// resume text, and the three hooks — `context` (the fixed per-band advisory
// appended to the message tail), `compaction`, and `experimental.idle` (the
// hard stop).
import { describe, expect, test } from "bun:test"

import type { ToolContext } from "../lib/apg.ts"
import {
  ADVISORY_HARD_MARGIN_TEXT,
  ADVISORY_LOWER_TEXT,
  ADVISORY_PAUSE_TEXT,
  CONTEXT_POLICY_DEFAULTS,
  advisoryLine,
  clampMaxTokens,
  contextLimit,
  contextState,
  effectivePolicyReport,
  measureFill,
  measureHandover,
  parseContextPolicy,
  pendingHandover,
  resumeText,
  totalTokens,
  validateHandover,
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

/** An overridden threshold set: lower 20 / pause 45 / hard 55 / floor 1000. */
const OVERRIDDEN_POLICY: ContextPolicy = parseContextPolicy(
  { lowerAtPercent: 20, pauseAtPercent: 45, hardAtPercent: 55, floorTokens: 1000 },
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
    expect(contextState(fill(4400, 44), OVERRIDDEN_POLICY)).toBe("ok")
    expect(contextState(fill(4500, 45), OVERRIDDEN_POLICY)).toBe("over-pause")
    expect(contextState(fill(5400, 54), OVERRIDDEN_POLICY)).toBe("over-pause")
    expect(contextState(fill(5500, 55), OVERRIDDEN_POLICY)).toBe("over-hard")
    // The overridden floor (1000) gates the band here too.
    expect(contextState(fill(900, 90), OVERRIDDEN_POLICY)).toBe("ok")
  })

})

describe("fresh-fill advisory mapping", () => {
  test("unknown or non-finite readings return no advisory line", () => {
    expect(advisoryLine(fill(null, null), DEFAULT_POLICY)).toBeNull()
    expect(advisoryLine(fill(5000, null), DEFAULT_POLICY)).toBeNull()
    expect(advisoryLine(fill(null, 90), DEFAULT_POLICY)).toBeNull()
    expect(advisoryLine({ used: Number.NaN, limit: 10000, percent: 50 }, DEFAULT_POLICY)).toBeNull()
    expect(advisoryLine({ used: 5000, limit: Number.NaN, percent: 50 }, DEFAULT_POLICY)).toBeNull()
    expect(advisoryLine({ used: 5000, limit: 10000, percent: Number.POSITIVE_INFINITY }, DEFAULT_POLICY)).toBeNull()
  })

  test("a below-floor fill returns no line, and the floor gate outranks the bands", () => {
    // A high percentage below the 4000-token floor still maps to no line.
    expect(advisoryLine(fill(3999, 90), DEFAULT_POLICY)).toBeNull()
    expect(advisoryLine(fill(4000, 90), DEFAULT_POLICY)).toBe(ADVISORY_HARD_MARGIN_TEXT)
  })

  test("the default band boundaries each have a pinned just-below and at-threshold reading", () => {
    // lowerAtPercent = 30: 29 -> null, 30 -> lower line.
    expect(advisoryLine(fill(5000, 29), DEFAULT_POLICY)).toBeNull()
    expect(advisoryLine(fill(5000, 30), DEFAULT_POLICY)).toBe(ADVISORY_LOWER_TEXT)
    // pauseAtPercent = 40: 39 -> lower line, 40 -> pause line.
    expect(advisoryLine(fill(5000, 39), DEFAULT_POLICY)).toBe(ADVISORY_LOWER_TEXT)
    expect(advisoryLine(fill(5000, 40), DEFAULT_POLICY)).toBe(ADVISORY_PAUSE_TEXT)
    // hardAtPercent - hardMarginPercent = 55: 54 -> pause line, 55 -> hard-margin line.
    expect(advisoryLine(fill(5000, 54), DEFAULT_POLICY)).toBe(ADVISORY_PAUSE_TEXT)
    expect(advisoryLine(fill(5000, 55), DEFAULT_POLICY)).toBe(ADVISORY_HARD_MARGIN_TEXT)
    // At the hard threshold itself the hard-margin line stays in force.
    expect(advisoryLine(fill(5000, 60), DEFAULT_POLICY)).toBe(ADVISORY_HARD_MARGIN_TEXT)
  })

  test("the lower line names a green phase review or the project merge, whichever is sooner", () => {
    const line = advisoryLine(fill(5000, 30), DEFAULT_POLICY)
    expect(line).toBe(ADVISORY_LOWER_TEXT)
    expect(line).toContain("green phase review")
    expect(line).toContain("project merge")
    expect(line).toContain("sooner")
  })

  test("the pause line calls for task-end handover", () => {
    const line = advisoryLine(fill(5000, 40), DEFAULT_POLICY)
    expect(line).toBe(ADVISORY_PAUSE_TEXT)
    expect(line).toContain("task-end handover")
  })

  test("the hard-margin line warns of forced compaction at hard with handover after the next task", () => {
    const line = advisoryLine(fill(5000, 55), DEFAULT_POLICY)
    expect(line).toBe(ADVISORY_HARD_MARGIN_TEXT)
    expect(line).toContain("forced compaction")
    expect(line).toContain("hard threshold")
    expect(line).toContain("handover")
    expect(line).toContain("after the next task")
  })

  test("no advisory line carries a digit, a percent sign or the substring mid", () => {
    const lines = [
      ADVISORY_LOWER_TEXT,
      ADVISORY_PAUSE_TEXT,
      ADVISORY_HARD_MARGIN_TEXT,
      advisoryLine(fill(5000, 30), DEFAULT_POLICY),
      advisoryLine(fill(5000, 40), DEFAULT_POLICY),
      advisoryLine(fill(5000, 55), DEFAULT_POLICY),
      advisoryLine(fill(5000, 20), OVERRIDDEN_POLICY),
      advisoryLine(fill(5000, 45), OVERRIDDEN_POLICY),
      advisoryLine(fill(5000, 50), OVERRIDDEN_POLICY),
    ]
    for (const line of lines) {
      expect(typeof line).toBe("string")
      expect(line).not.toMatch(/[0-9]/)
      expect(line).not.toContain("%")
      expect(line).not.toContain("mid")
    }
  })

  test("overridden thresholds move the lower boundary", () => {
    // lowerAtPercent 20 (override) vs 30 (default): at 20 the override maps to
    // the lower line while the default policy returns no line.
    expect(advisoryLine(fill(5000, 19), OVERRIDDEN_POLICY)).toBeNull()
    expect(advisoryLine(fill(5000, 20), OVERRIDDEN_POLICY)).toBe(ADVISORY_LOWER_TEXT)
    expect(advisoryLine(fill(5000, 20), DEFAULT_POLICY)).toBeNull()
  })

  test("overridden thresholds move the pause boundary", () => {
    // pauseAtPercent 45 (override) vs 40 (default): at 44 the override maps to
    // the lower line while the default policy is already in the pause band.
    expect(advisoryLine(fill(5000, 44), OVERRIDDEN_POLICY)).toBe(ADVISORY_LOWER_TEXT)
    expect(advisoryLine(fill(5000, 45), OVERRIDDEN_POLICY)).toBe(ADVISORY_PAUSE_TEXT)
    expect(advisoryLine(fill(5000, 44), DEFAULT_POLICY)).toBe(ADVISORY_PAUSE_TEXT)
  })

  test("overridden thresholds move the hard-margin boundary", () => {
    // hardAtPercent 55 with hardMarginPercent 5 moves the hard-margin boundary
    // from 55 to 50: at 50 the override lands on the hard-margin line while
    // the default policy is still in the pause band.
    expect(advisoryLine(fill(5000, 49), OVERRIDDEN_POLICY)).toBe(ADVISORY_PAUSE_TEXT)
    expect(advisoryLine(fill(5000, 50), OVERRIDDEN_POLICY)).toBe(ADVISORY_HARD_MARGIN_TEXT)
    expect(advisoryLine(fill(5000, 50), DEFAULT_POLICY)).toBe(ADVISORY_PAUSE_TEXT)
  })

  test("an overridden hardMarginPercent moves the forced-compaction boundary", () => {
    // Default hard 60 minus overridden margin 10 = 50, above the default pause
    // 40, so the policy is legal and non-inert; at 50 the default policy is
    // still in the pause band.
    const marginPolicy = parseContextPolicy({ hardMarginPercent: 10 }, () => {})
    expect(marginPolicy.inert).toBe(false)
    expect(advisoryLine(fill(5000, 49), marginPolicy)).toBe(ADVISORY_PAUSE_TEXT)
    expect(advisoryLine(fill(5000, 50), marginPolicy)).toBe(ADVISORY_HARD_MARGIN_TEXT)
    expect(advisoryLine(fill(5000, 50), DEFAULT_POLICY)).toBe(ADVISORY_PAUSE_TEXT)
  })

  test("an overridden floorTokens moves the token floor boundary", () => {
    // OVERRIDDEN_POLICY's floor 1000 vs the default 4000: a 1000-token fill at
    // 50% maps to the hard-margin line under the override and no line under
    // the defaults.
    expect(advisoryLine(fill(999, 50), OVERRIDDEN_POLICY)).toBeNull()
    expect(advisoryLine(fill(1000, 50), OVERRIDDEN_POLICY)).toBe(ADVISORY_HARD_MARGIN_TEXT)
    expect(advisoryLine(fill(1000, 50), DEFAULT_POLICY)).toBeNull()
  })
})

/**
 * A realistic pre-change `context` section: the four retired keys carry the
 * values an old `apg/config.json` would have written, beside a valid handover
 * cap. A config written before the retirement must keep working untouched.
 */
const RETIRED_CONFIG_SECTION = {
  rearmBelowPercent: 10,
  enforce: "watchdog",
  replaceMode: "handover-plus-tail",
  handover: { maxChars: 6000, scratch: true },
} as const

/** The sorted key set of a resolved `ContextPolicy`. */
const POLICY_KEYS = [
  "agents",
  "basis",
  "floorTokens",
  "handover",
  "hardAtPercent",
  "hardMarginPercent",
  "inert",
  "lowerAtPercent",
  "pauseAtPercent",
  "warnings",
]

/** Parse a section with the loud-warning sink captured. */
function warningsOf(section: unknown): { policy: ContextPolicy; warnings: string[] } {
  const warnings: string[] = []
  const policy = parseContextPolicy(section, (message) => warnings.push(message))
  return { policy, warnings }
}

/** The default resolution every key takes when the section supplies no override. */
function expectDefaultPolicy(policy: ContextPolicy): void {
  const defaults = CONTEXT_POLICY_DEFAULTS
  expect(policy.lowerAtPercent).toBe(defaults.lowerAtPercent)
  expect(policy.pauseAtPercent).toBe(defaults.pauseAtPercent)
  expect(policy.hardAtPercent).toBe(defaults.hardAtPercent)
  expect(policy.hardMarginPercent).toBe(defaults.hardMarginPercent)
  expect(policy.floorTokens).toBe(defaults.floorTokens)
  expect(policy.basis).toBe("limit.context")
  expect(policy.agents).toEqual([...defaults.agents])
  expect(policy.handover.maxChars).toBe(defaults.handover.maxChars)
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
    const { policy, warnings } = warningsOf({ pauseAtPercent: 35 })
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    expect(policy.pauseAtPercent).toBe(35)
    expect(policy.hardAtPercent).toBe(60)
    expect(policy.floorTokens).toBe(4000)
    expect(policy.handover.maxChars).toBe(6000)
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

  test("a hardAtPercent above 60 is inert with the default", () => {
    for (const bad of [61, 80]) {
      const { policy, warnings } = warningsOf({ hardAtPercent: bad })
      expect(policy.inert).toBe(true)
      expect(warnings).toHaveLength(1)
      expect(warnings[0]).toContain("hardAtPercent")
      expect(warnings[0]).toContain("at most 60")
      expect(policy.hardAtPercent).toBe(60)
      expect(policy.pauseAtPercent).toBe(40)
      expect(policy.lowerAtPercent).toBe(30)
    }
  })

  test("a lowerAtPercent at or above pauseAtPercent is inert with the default", () => {
    for (const bad of [40, 55]) {
      const { policy, warnings } = warningsOf({ lowerAtPercent: bad })
      expect(policy.inert).toBe(true)
      expect(warnings).toHaveLength(1)
      expect(warnings[0]).toContain("lowerAtPercent")
      expect(warnings[0]).toContain("below `pauseAtPercent`")
      expect(policy.lowerAtPercent).toBe(30)
      expect(policy.pauseAtPercent).toBe(40)
      expect(policy.hardAtPercent).toBe(60)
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

  test("the empty-section defaults pin the new keys beside every existing default field", () => {
    const { policy, warnings } = warningsOf({})
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    expect(policy.lowerAtPercent).toBe(30)
    expect(policy.pauseAtPercent).toBe(40)
    expect(policy.hardAtPercent).toBe(60)
    expect(policy.hardMarginPercent).toBe(5)
    expect(policy.floorTokens).toBe(4000)
    expect(policy.agents).toEqual(["codebase-navigator"])
    expect(policy.handover.maxChars).toBe(6000)
    // Every pre-existing default field is still present.
    expectDefaultPolicy(policy)
  })

  test("per-key overrides of the new keys are reflected in the parsed policy", () => {
    const lower = warningsOf({ lowerAtPercent: 25 })
    expect(lower.policy.inert).toBe(false)
    expect(lower.warnings).toEqual([])
    expect(lower.policy.lowerAtPercent).toBe(25)
    expect(lower.policy.hardMarginPercent).toBe(5)

    const margin = warningsOf({ hardMarginPercent: 10 })
    expect(margin.policy.inert).toBe(false)
    expect(margin.warnings).toEqual([])
    expect(margin.policy.hardMarginPercent).toBe(10)
    expect(margin.policy.lowerAtPercent).toBe(30)
  })

  test("a section carrying every retired key parses non-inert with no warnings and exposes none of them", () => {
    const { policy, warnings } = warningsOf(RETIRED_CONFIG_SECTION)
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    expect(policy.warnings).toEqual([])
    const keys = Object.keys(policy).sort()
    expect(keys).toEqual(POLICY_KEYS)
    expect(keys).not.toContain("rearmBelowPercent")
    expect(keys).not.toContain("enforce")
    expect(keys).not.toContain("replaceMode")
    // `handover` carries `maxChars` alone: `scratch` is dropped, `maxChars` parsed.
    expect(Object.keys(policy.handover)).toEqual(["maxChars"])
    expect(policy.handover.maxChars).toBe(6000)
    expectDefaultPolicy(policy)
  })
})

describe("hard-margin band boundary", () => {
  test("an inverted hard margin (60 - 30 = 30 <= pause 40) is inert with defaults and one warning naming hardMarginPercent", () => {
    const { policy, warnings } = warningsOf({ hardMarginPercent: 30 })
    expect(policy.inert).toBe(true)
    expect(warnings).toHaveLength(1)
    expect(warnings[0]).toContain("hardMarginPercent")
    expect(warnings[0]).toContain("inert")
    expect(policy.warnings).toEqual(warnings)
    expectDefaultPolicy(policy)
    // The inert policy keeps the default thresholds, never the bad margin.
    expect(policy.hardAtPercent).toBe(60)
    expect(policy.hardMarginPercent).toBe(5)
    expect(advisoryLine(fill(5000, 54), policy)).toBe(ADVISORY_PAUSE_TEXT)
    expect(advisoryLine(fill(5000, 55), policy)).toBe(ADVISORY_HARD_MARGIN_TEXT)
  })

  test("the exact boundary hardAtPercent - hardMarginPercent = pauseAtPercent is inert with defaults", () => {
    // 60 - 20 = 40 = pauseAtPercent: not above pause, so inert with defaults.
    const { policy, warnings } = warningsOf({ hardMarginPercent: 20 })
    expect(policy.inert).toBe(true)
    expect(warnings).toHaveLength(1)
    expect(warnings[0]).toContain("hardMarginPercent")
    expect(policy.warnings).toEqual(warnings)
    expectDefaultPolicy(policy)
  })

  test("a policy just inside the boundary (60 - 19 = 41 > 40) is valid; pause advisory runs to 41 and hard-margin starts at 41", () => {
    const { policy, warnings } = warningsOf({ hardMarginPercent: 19 })
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    expect(policy.pauseAtPercent).toBe(40)
    expect(policy.hardAtPercent).toBe(60)
    expect(policy.hardMarginPercent).toBe(19)
    // Below pauseAtPercent is still the lower band.
    expect(advisoryLine(fill(5000, 39), policy)).toBe(ADVISORY_LOWER_TEXT)
    // Pause band: pauseAtPercent (40) up to hardAtPercent - hardMarginPercent (41).
    expect(advisoryLine(fill(5000, 40), policy)).toBe(ADVISORY_PAUSE_TEXT)
    // The hard-margin warning starts at 60 - 19 = 41.
    expect(advisoryLine(fill(5000, 41), policy)).toBe(ADVISORY_HARD_MARGIN_TEXT)
    expect(advisoryLine(fill(5000, 59), policy)).toBe(ADVISORY_HARD_MARGIN_TEXT)
  })

  test("hardMarginPercent 0 is valid when hardAtPercent > pauseAtPercent; pause advisory to hardAtPercent, hard-margin from hardAtPercent", () => {
    const { policy, warnings } = warningsOf({ hardMarginPercent: 0 })
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    expect(policy.pauseAtPercent).toBe(40)
    expect(policy.hardAtPercent).toBe(60)
    expect(policy.hardMarginPercent).toBe(0)
    // Pause advisory up to (not including) hardAtPercent.
    expect(advisoryLine(fill(5000, 40), policy)).toBe(ADVISORY_PAUSE_TEXT)
    expect(advisoryLine(fill(5000, 50), policy)).toBe(ADVISORY_PAUSE_TEXT)
    expect(advisoryLine(fill(5000, 59), policy)).toBe(ADVISORY_PAUSE_TEXT)
    // Hard-margin warning from hardAtPercent (60 - 0 = 60).
    expect(advisoryLine(fill(5000, 60), policy)).toBe(ADVISORY_HARD_MARGIN_TEXT)
    expect(advisoryLine(fill(5000, 99), policy)).toBe(ADVISORY_HARD_MARGIN_TEXT)
  })
})

describe("effective policy report", () => {
  test("the default policy reports every resolved field", () => {
    const report = effectivePolicyReport(DEFAULT_POLICY)
    expect(report.lowerAtPercent).toBe(30)
    expect(report.pauseAtPercent).toBe(40)
    expect(report.hardAtPercent).toBe(60)
    expect(report.hardMarginPercent).toBe(5)
    expect(report.floorTokens).toBe(4000)
    expect(report.basis).toBe("limit.context")
    expect(report.agents).toEqual(["codebase-navigator"])
    expect(report.handover.maxChars).toBe(6000)
    expect(report.inert).toBe(false)
    expect(report.warnings).toEqual([])
  })

  test("an overridden policy reports the resolved overrides", () => {
    const { policy } = warningsOf({
      lowerAtPercent: 15,
      pauseAtPercent: 35,
      hardAtPercent: 50,
      hardMarginPercent: 7,
      floorTokens: 1234,
      agents: ["implementer"],
      handover: { maxChars: 1500 },
    })
    expect(policy.inert).toBe(false)
    const report = effectivePolicyReport(policy)
    expect(report.lowerAtPercent).toBe(15)
    expect(report.pauseAtPercent).toBe(35)
    expect(report.hardAtPercent).toBe(50)
    expect(report.hardMarginPercent).toBe(7)
    expect(report.floorTokens).toBe(1234)
    expect(report.basis).toBe("limit.context")
    expect(report.agents).toEqual(["implementer"])
    expect(report.handover.maxChars).toBe(1500)
    expect(report.inert).toBe(false)
    expect(report.warnings).toEqual([])
  })

  test("an inert policy reports the defaults, inert true and its warning verbatim", () => {
    const { policy, warnings } = warningsOf(undefined)
    expect(warnings).toEqual([
      "apg_context: no `context` section in apg/config.json; the context-budget guard is inert with default thresholds.",
    ])
    const report = effectivePolicyReport(policy)
    expect(report.lowerAtPercent).toBe(30)
    expect(report.pauseAtPercent).toBe(40)
    expect(report.hardAtPercent).toBe(60)
    expect(report.hardMarginPercent).toBe(5)
    expect(report.floorTokens).toBe(4000)
    expect(report.basis).toBe("limit.context")
    expect(report.agents).toEqual(["codebase-navigator"])
    expect(report.handover.maxChars).toBe(6000)
    expect(report.inert).toBe(true)
    expect(report.warnings).toEqual([
      "apg_context: no `context` section in apg/config.json; the context-budget guard is inert with default thresholds.",
    ])
  })

  test("a policy parsed from a pre-change section reports no retired field and handover.maxChars alone", () => {
    const { policy, warnings } = warningsOf(RETIRED_CONFIG_SECTION)
    expect(policy.inert).toBe(false)
    expect(warnings).toEqual([])
    const report = effectivePolicyReport(policy)
    const keys = Object.keys(report).sort()
    expect(keys).toEqual(POLICY_KEYS)
    expect(keys).not.toContain("rearmBelowPercent")
    expect(keys).not.toContain("enforce")
    expect(keys).not.toContain("replaceMode")
    expect(Object.keys(report.handover)).toEqual(["maxChars"])
    expect(report.lowerAtPercent).toBe(30)
    expect(report.pauseAtPercent).toBe(40)
    expect(report.hardAtPercent).toBe(60)
    expect(report.hardMarginPercent).toBe(5)
    expect(report.floorTokens).toBe(4000)
    expect(report.basis).toBe("limit.context")
    expect(report.agents).toEqual(["codebase-navigator"])
    expect(report.handover).toEqual({ maxChars: 6000 })
    expect(report.inert).toBe(false)
    expect(report.warnings).toEqual([])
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
  /** The session's agent id the `experimental.idle` hook checks against the policy scope. */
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
    expect((await statusWith({ lowerAtPercent: 5, pauseAtPercent: 15, hardAtPercent: 40, floorTokens: 1000 }, options)).status.state).toBe("over-pause")
    // ...and an overridden hard threshold (pause 12 / hard 18; with the default
    // margin 5 the hard-margin line sits at 13 > 12, still over-hard at 20%).
    expect((await statusWith({ lowerAtPercent: 5, pauseAtPercent: 12, hardAtPercent: 18, floorTokens: 1000 }, options)).status.state).toBe("over-hard")
    // ...but an overridden token floor still gates the band (5000 tokens against a 2000-token fill).
    expect((await statusWith({ lowerAtPercent: 5, pauseAtPercent: 12, hardAtPercent: 18, floorTokens: 5000 }, options)).status.state).toBe("ok")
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
// per-session fill cache is a module-level Map, so every case uses a fresh
// unique session id — no case ever inherits another's fill. The model catalogue
// is cached per provider/model, so a fresh model id per case keeps the
// measurements honest.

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

/** A `ContextHookEvent` plus its observable `system` parts, `options` and optional message tail. */
function hookEvent(
  sessionID: string,
  ref: { id?: string; providerID?: string },
  agent = "codebase-navigator",
  maxTokens?: number,
  messages?: ContextHookEvent["messages"],
): {
  event: ContextHookEvent
  system: ContextHookEvent["system"]
  options: ContextHookEvent["options"]
  messages: ContextHookEvent["messages"]
} {
  const system: ContextHookEvent["system"] = []
  const options: ContextHookEvent["options"] = maxTokens === undefined ? {} : { maxTokens }
  const event: ContextHookEvent = { sessionID, model: ref, agent, system, options }
  // Only a supplied tail is attached, so the absent-tail path stays testable.
  if (messages !== undefined) event.messages = messages
  return { event, system, options, messages }
}

describe("maxTokens clamp", () => {
  test("clampMaxTokens reserves the nudge cost, bounded by the floor and the caller's budget", () => {
    expect(clampMaxTokens(8000, 4000, 100)).toBe(7900)
    expect(clampMaxTokens(8000, 4000, 5000)).toBe(4000) // never below the floor
    expect(clampMaxTokens(4500, 4000, 1000)).toBe(4000)
    expect(clampMaxTokens(8000, 4000, 0)).toBe(8000) // zero reserved cost
    expect(clampMaxTokens(8000, 4000, -5)).toBe(8000)
    expect(clampMaxTokens(3000, 4000, 100)).toBe(3000) // a caller below the floor keeps its own value
    expect(clampMaxTokens(8000, 4000, 100)).toBeLessThanOrEqual(8000) // never above the caller's maxTokens
  })
})

describe("policy action (fake resolution and config deps)", () => {
  test("every key resolves to its default", async () => {
    const { deps, calls } = fakeDeps({})
    const report = await contextPolicy(CONTEXT, "proj-x", deps)
    const defaults = CONTEXT_POLICY_DEFAULTS
    expect(report.lowerAtPercent).toBe(defaults.lowerAtPercent)
    expect(report.pauseAtPercent).toBe(defaults.pauseAtPercent)
    expect(report.hardAtPercent).toBe(defaults.hardAtPercent)
    expect(report.hardMarginPercent).toBe(defaults.hardMarginPercent)
    expect(report.floorTokens).toBe(defaults.floorTokens)
    expect(report.basis).toBe("limit.context")
    expect(report.agents).toEqual([...defaults.agents])
    expect(report.handover.maxChars).toBe(defaults.handover.maxChars)
    expect(report.inert).toBe(false)
    expect(report.warnings).toEqual([])
    expect(calls.resolve).toEqual(["proj-x"])
    expect(calls.config).toEqual(["/fake/worktree"])
  })

  test("an overridden key reports the override beside the defaults", async () => {
    const { deps } = fakeDeps({ pauseAtPercent: 35 })
    const report = await contextPolicy(CONTEXT, "proj-x", deps)
    expect(report.pauseAtPercent).toBe(35)
    expect(report.hardAtPercent).toBe(60)
    expect(report.floorTokens).toBe(4000)
    expect(report.agents).toEqual(["codebase-navigator"])
    expect(report.inert).toBe(false)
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
      expect(system).toHaveLength(0) // inert: no advisory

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

// ---------------------------------------------------------------------------
// Rewritten hooks: the `context` hook appends the fresh-fill advisory line to
// the request's message tail on every request and enforces nothing; the
// `experimental.idle` hook queues one steered compaction at or over hard only.

describe("rewritten context hook: message-tail advisory", () => {
  test("appends the band advisory to event.messages on every request, for each band, never touching event.system", async () => {
    const cases: Array<{ total: number; section: unknown; line: string }> = [
      // Overridden thresholds (lower 20 / pause 45 / hard 55 / floor 1000) put
      // 44% in the lower band; the default policy's 30–39% band needs a fill
      // above the 4000-token floor at a larger context window.
      { total: 4400, section: { lowerAtPercent: 20, pauseAtPercent: 45, hardAtPercent: 55, floorTokens: 1000 }, line: ADVISORY_LOWER_TEXT },
      { total: 5000, section: {}, line: ADVISORY_PAUSE_TEXT },
      { total: 5500, section: {}, line: ADVISORY_HARD_MARGIN_TEXT },
    ]
    for (const { total, section, line } of cases) {
      const model = uniqueModel()
      const { surface } = fakeSurface({ messages: [stepAt(total)], models: [model.info] })
      const { deps } = fakeDeps(section)
      const { event, system } = hookEvent(uniqueSession("tail"), model.ref, "codebase-navigator", undefined, [])
      const hostPart = { type: "text" as const, text: "host system prefix" }
      system.push(hostPart)
      const systemBefore = system.map((part) => ({ ...part }))

      await applyContextHook(surface, event, deps)

      expect(event.messages).toEqual([{ role: "system", content: [{ type: "text", text: line }] }])
      expect(system).toHaveLength(1)
      expect(system).toEqual(systemBefore)
    }
  })

  test("two consecutive requests in the same band append byte-identical content with no stored band state", async () => {
    const model = uniqueModel()
    const sessionID = uniqueSession("same-band")
    const { deps } = fakeDeps({})

    const first = hookEvent(sessionID, model.ref, "codebase-navigator", undefined, [])
    await applyContextHook(fakeSurface({ messages: [stepAt(4500)], models: [model.info] }).surface, first.event, deps)
    const second = hookEvent(sessionID, model.ref, "codebase-navigator", undefined, [])
    await applyContextHook(fakeSurface({ messages: [stepAt(4500)], models: [model.info] }).surface, second.event, deps)

    expect(first.event.messages).toHaveLength(1)
    expect(second.event.messages).toHaveLength(1)
    const firstText = first.event.messages?.[0]?.content[0]?.text
    const secondText = second.event.messages?.[0]?.content[0]?.text
    expect(firstText).toBe(ADVISORY_PAUSE_TEXT)
    expect(secondText).toBe(firstText)
    expect(JSON.stringify(second.event.messages?.[0])).toBe(JSON.stringify(first.event.messages?.[0]))

    // No stored band state: the next request in the same session maps its own
    // fresh fill straight to the hard-margin line.
    const third = hookEvent(sessionID, model.ref, "codebase-navigator", undefined, [])
    await applyContextHook(fakeSurface({ messages: [stepAt(5500)], models: [model.info] }).surface, third.event, deps)
    expect(third.event.messages?.[0]?.content[0]?.text).toBe(ADVISORY_HARD_MARGIN_TEXT)
  })

  test("appends nothing below lowerAtPercent, below floorTokens, on an unknown reading, on an inert policy or without a message tail", async () => {
    // Below the lower threshold: override lower 20, fill 19%.
    {
      const model = uniqueModel()
      const { surface } = fakeSurface({ messages: [stepAt(1900)], models: [model.info] })
      const { deps } = fakeDeps({ lowerAtPercent: 20, pauseAtPercent: 45, hardAtPercent: 55, floorTokens: 1000 })
      const { event } = hookEvent(uniqueSession("below-lower"), model.ref, "codebase-navigator", undefined, [])
      await applyContextHook(surface, event, deps)
      expect(event.messages).toEqual([])
    }
    // Below the token floor: default floor 4000, 3999 tokens at 40%.
    {
      const model = uniqueModel()
      const { surface } = fakeSurface({ messages: [stepAt(3999)], models: [model.info] })
      const { deps } = fakeDeps({})
      const { event } = hookEvent(uniqueSession("below-floor"), model.ref, "codebase-navigator", undefined, [])
      await applyContextHook(surface, event, deps)
      expect(event.messages).toEqual([])
    }
    // Unknown reading: no model, and a resolved model with partial usage.
    {
      const { surface } = fakeSurface({ messages: [stepAt(4500)] })
      const { deps } = fakeDeps({})
      const { event } = hookEvent(uniqueSession("unknown-tail"), {}, "codebase-navigator", undefined, [])
      await applyContextHook(surface, event, deps)
      expect(event.messages).toEqual([])

      const model = uniqueModel()
      const partial: Message[] = [{ id: "u", type: "user" }, { id: "a", type: "assistant", model: model.ref, tokens: { input: 4500 } }]
      const partialSurface = fakeSurface({ messages: partial, models: [model.info] })
      const partialEvent = hookEvent(uniqueSession("unknown-partial"), model.ref, "codebase-navigator", undefined, [])
      await applyContextHook(partialSurface.surface, partialEvent.event, deps)
      expect(partialEvent.event.messages).toEqual([])
    }
    // Inert policy: absent and malformed sections.
    for (const section of [undefined, { pauseAtPercent: "40" }]) {
      const model = uniqueModel()
      const { surface } = fakeSurface({ messages: [stepAt(5500)], models: [model.info] })
      const { deps } = fakeDeps(section)
      const { event } = hookEvent(uniqueSession("inert-tail"), model.ref, "codebase-navigator", undefined, [])
      await applyContextHook(surface, event, deps)
      expect(event.messages).toEqual([])
    }
    // Absent message tail: a legal pause-band fill appends nothing and resolves.
    {
      const model = uniqueModel()
      const { surface } = fakeSurface({ messages: [stepAt(5000)], models: [model.info] })
      const { deps } = fakeDeps({})
      const { event, system } = hookEvent(uniqueSession("no-tail"), model.ref)
      await expect(applyContextHook(surface, event, deps)).resolves.toBeUndefined()
      expect("messages" in event).toBe(false)
      expect(system).toEqual([])
    }
  })

  test("never compacts, interrupts or injects synthetic input at any fill, including above hard", async () => {
    for (const total of [4500, 5000, 5500, 6000, 6500, 10000]) {
      const model = uniqueModel()
      const { surface, calls, safety } = fakeSurface({ messages: [stepAt(total)], models: [model.info] })
      const { deps } = fakeDeps({})
      const { event, system } = hookEvent(uniqueSession("no-enforce"), model.ref, "codebase-navigator", undefined, [])
      await applyContextHook(surface, event, deps)
      expect(event.messages).toHaveLength(1)
      expect(calls.compact).toEqual([])
      expect(calls.interrupt).toEqual([])
      expect(calls.synthetic).toEqual([])
      expect(safety.wait).toBe(0)
      expect(safety.permission).toBe(0)
      expect(system).toEqual([])
    }
  })
})

describe("rewritten idle hook: steered compaction hard stop", () => {
  test("queues a steered compaction at or over hardAtPercent", async () => {
    for (const total of [6000, 6500, 10000]) {
      const model = uniqueModel()
      const sessionID = uniqueSession("idle-hard")
      const { surface, calls } = fakeSurface({ messages: [stepAt(total)], models: [model.info], sessionModel: model.ref })
      const { deps } = fakeDeps({})
      await applyIdleHook(surface, { sessionID }, deps)
      expect(calls.compact).toEqual([{ sessionID, delivery: "steer" }])
      expect(calls.interrupt).toEqual([])
      expect(calls.synthetic).toEqual([])
    }
  })

  test("queues no compaction below hardAtPercent", async () => {
    for (const total of [4500, 5000, 5500, 5900]) {
      const model = uniqueModel()
      const sessionID = uniqueSession("idle-below-hard")
      const { surface, calls } = fakeSurface({ messages: [stepAt(total)], models: [model.info], sessionModel: model.ref })
      const { deps } = fakeDeps({})
      await applyIdleHook(surface, { sessionID }, deps)
      expect(calls.compact).toEqual([])
    }
  })

  test("queues no compaction on an unknown fill", async () => {
    // No model anywhere: the reading is unknown.
    const sessionID = uniqueSession("idle-unknown")
    const { surface, calls } = fakeSurface({ messages: [stepAt(4500)] })
    await applyIdleHook(surface, { sessionID }, fakeDeps({}).deps)
    expect(calls.compact).toEqual([])

    // A resolved model with partial usage is unknown, never zero.
    const model = uniqueModel()
    const partial: Message[] = [{ id: "u", type: "user" }, { id: "a", type: "assistant", model: model.ref, tokens: { input: 4500 } }]
    const partialSurface = fakeSurface({ messages: partial, models: [model.info], sessionModel: model.ref })
    await applyIdleHook(partialSurface.surface, { sessionID: uniqueSession("idle-partial") }, fakeDeps({}).deps)
    expect(partialSurface.calls.compact).toEqual([])
  })

  test("queues no compaction on an inert policy", async () => {
    for (const section of [undefined, { pauseAtPercent: "40" }]) {
      const model = uniqueModel()
      const sessionID = uniqueSession("idle-inert")
      const { surface, calls } = fakeSurface({ messages: [stepAt(6500)], models: [model.info], sessionModel: model.ref })
      const { deps } = fakeDeps(section)
      await applyIdleHook(surface, { sessionID }, deps)
      expect(calls.compact).toEqual([])
    }
  })

  test("queues no compaction for a subagent session or an out-of-scope agent", async () => {
    const subagentModel = uniqueModel()
    const subagentSession = uniqueSession("idle-subagent")
    const subagent = fakeSurface({
      messages: [stepAt(6500)],
      models: [subagentModel.info],
      sessionModel: subagentModel.ref,
      parentID: "parent-1",
    })
    await applyIdleHook(subagent.surface, { sessionID: subagentSession }, fakeDeps({}).deps)
    expect(subagent.calls.compact).toEqual([])
    expect(subagent.calls.context).toEqual([])

    const scopedModel = uniqueModel()
    const scopedSession = uniqueSession("idle-scope")
    const scoped = fakeSurface({
      messages: [stepAt(6500)],
      models: [scopedModel.info],
      sessionModel: scopedModel.ref,
      agent: "some-other-agent",
    })
    await applyIdleHook(scoped.surface, { sessionID: scopedSession }, fakeDeps({}).deps)
    expect(scoped.calls.compact).toEqual([])
    expect(scoped.calls.context).toEqual([])
  })

  test("a faulty seam never throws out of the idle hook", async () => {
    const faultOptions: FakeSurfaceOptions[] = [{ getFails: true }, { contextFails: true }, { listFails: true }]
    for (const options of faultOptions) {
      const model = uniqueModel()
      const sessionID = uniqueSession("idle-fault")
      const { surface, calls } = fakeSurface({
        messages: [stepAt(6500)],
        models: [model.info],
        sessionModel: model.ref,
        ...options,
      })
      const { deps } = fakeDeps({})
      await expect(applyIdleHook(surface, { sessionID }, deps)).resolves.toBeUndefined()
      expect(calls.compact).toEqual([])
    }

    // The config seam rejects.
    {
      const model = uniqueModel()
      const sessionID = uniqueSession("idle-config-fault")
      const { surface, calls } = fakeSurface({ messages: [stepAt(6500)], models: [model.info], sessionModel: model.ref })
      const { deps } = fakeDeps({})
      const failingDeps: ContextDeps = {
        ...deps,
        async readConfig() {
          throw new Error("readConfig failed")
        },
      }
      await expect(applyIdleHook(surface, { sessionID }, failingDeps)).resolves.toBeUndefined()
      expect(calls.compact).toEqual([])
    }

    // The compaction seam itself rejects: swallowed at the final await.
    {
      const model = uniqueModel()
      const sessionID = uniqueSession("idle-compact-fault")
      const { surface } = fakeSurface({ messages: [stepAt(6500)], models: [model.info], sessionModel: model.ref })
      surface.session.compact = async () => {
        throw new Error("compact failed")
      }
      const { deps } = fakeDeps({})
      await expect(applyIdleHook(surface, { sessionID }, deps)).resolves.toBeUndefined()
    }
  })
})
