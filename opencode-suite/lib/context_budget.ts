// Pure context-budget policy, measurement and decision library for the
// opencode-suite `apg_context` plugin.
//
// This module never imports `@opencode/plugin`: the plugin events and session
// messages are described structurally below, so the bun runner exercises the
// library with no live session. It performs no I/O — the caller supplies the
// parsed `apg/config.json` section, the session's messages and the model info.

/** The enforcement level a parsed policy resolves to. */
export type Enforcement = "nudge" | "watchdog" | "interrupt"

/** The replacement shape a parsed policy declares for a checkpoint. */
export type ReplaceMode = "handover-plus-tail" | "handover-only"

/** The guard's reading of a measured fill against the policy thresholds. */
export type ContextState = "unknown" | "ok" | "over-pause" | "over-hard"

/** The five token buckets of one assistant step. */
export interface TokenUsageLike {
  input?: number | null
  output?: number | null
  reasoning?: number | null
  cache?: { read?: number | null; write?: number | null } | null
}

/** The structural slice of a session message the fill calculation reads. */
export interface SessionMessageLike {
  id?: string
  /** The message discriminator, e.g. `assistant`, `compaction`, `user`. */
  type?: string
  /** A compaction message's status, e.g. `running`, `completed`, `failed`. */
  status?: string
  tokens?: TokenUsageLike | null
}

/** The structural slice of a model's info the fill calculation reads. */
export interface ModelLike {
  id?: string
  providerID?: string
  limit?: { context?: number | null } | null
}

/** A measured context fill; `null` marks an unknown reading, never zero. */
export interface FillReading {
  used: number | null
  limit: number | null
  percent: number | null
}

/** The handover configuration a policy resolves to. */
export interface HandoverPolicy {
  maxChars: number
  scratch: boolean
}

/** A parsed context policy with every key resolved to its effective value. */
export interface ContextPolicy {
  pauseAtPercent: number
  hardAtPercent: number
  rearmBelowPercent: number
  floorTokens: number
  basis: "limit.context"
  enforce: Enforcement
  agents: readonly string[]
  replaceMode: ReplaceMode
  handover: HandoverPolicy
  /** True when the section is absent or malformed, so the guard must not act. */
  inert: boolean
  /** The loud warning(s) this parse emitted; empty for a valid section. */
  warnings: readonly string[]
}

/** A handover body measured against the policy's character cap. */
export interface HandoverSize {
  chars: number
  cap: number
  within: boolean
}

/** Every default a missing `context` key takes. */
export const CONTEXT_POLICY_DEFAULTS = {
  pauseAtPercent: 40,
  hardAtPercent: 60,
  rearmBelowPercent: 10,
  floorTokens: 4000,
  basis: "limit.context",
  enforce: "watchdog",
  agents: ["codebase-navigator"],
  replaceMode: "handover-plus-tail",
  handover: { maxChars: 6000, scratch: true },
} as const

/** A fill with no known component. */
export const UNKNOWN_FILL: FillReading = { used: null, limit: null, percent: null }

/** Sums the five token buckets, or `null` when any bucket is not a finite number. */
export function totalTokens(tokens: TokenUsageLike | null | undefined): number | null {
  if (!tokens) return null
  const buckets = [tokens.input, tokens.output, tokens.reasoning, tokens.cache?.read, tokens.cache?.write]
  if (!buckets.every((bucket) => typeof bucket === "number" && Number.isFinite(bucket))) return null
  return buckets.reduce<number>((sum, bucket) => sum + (bucket as number), 0)
}

/** Reads a model's context-window size, or `null` when absent or not positive. */
export function contextLimit(model: ModelLike | null | undefined): number | null {
  const limit = model?.limit?.context
  return typeof limit === "number" && Number.isFinite(limit) && limit > 0 ? limit : null
}

/**
 * Measures the fill from the newest assistant step with token usage, after the
 * last completed compaction and before the revert boundary. `percent` is
 * rounded from `used / limit.context`; an absent model, limit, messages or step
 * yields `null`, never zero.
 */
export function measureFill(
  messages: readonly SessionMessageLike[] | null | undefined,
  model: ModelLike | null | undefined,
  revertMessageID?: string | null,
): FillReading {
  const limit = contextLimit(model)
  const used = newestStepTokens(messages, revertMessageID ?? null)
  if (used === null || limit === null) return { used, limit, percent: null }
  return { used, limit, percent: Math.round((used / limit) * 100) }
}

/** The newest assistant step's token total within the fill boundaries. */
function newestStepTokens(messages: readonly SessionMessageLike[] | null | undefined, revertMessageID: string | null): number | null {
  if (!messages) return null
  for (let index = messages.length - 1; index >= 0; index--) {
    const message = messages[index]
    if (!message) continue
    if (revertMessageID !== null && message.id === revertMessageID) return null
    if (message.type === "compaction") {
      if (message.status === "completed") return null
      continue
    }
    if (message.type === "assistant") {
      const total = totalTokens(message.tokens)
      if (total !== null) return total
    }
  }
  return null
}

/**
 * Parses the `apg/config.json` `context` section. Missing keys take their
 * default; unknown keys are tolerated; an absent or malformed section yields an
 * inert policy with the defaults in force and emits one loud warning through
 * `warn`.
 */
export function parseContextPolicy(section: unknown, warn: (message: string) => void = (message) => console.warn(message)): ContextPolicy {
  if (section === undefined) {
    return inertPolicy("no `context` section in apg/config.json", warn)
  }
  if (!isRecord(section)) {
    return inertPolicy("the `context` section is not an object", warn)
  }

  const problems: string[] = []
  const defaults = CONTEXT_POLICY_DEFAULTS

  const pauseAtPercent = readPercent(section, "pauseAtPercent", defaults.pauseAtPercent, problems)
  const hardAtPercent = readPercent(section, "hardAtPercent", defaults.hardAtPercent, problems)
  const rearmBelowPercent = readPercent(section, "rearmBelowPercent", defaults.rearmBelowPercent, problems)
  const floorTokens = readNumber(section, "floorTokens", defaults.floorTokens, "zero or more", (value) => value >= 0, problems)

  const basis = section.basis
  if (basis !== undefined && basis !== "limit.context") {
    problems.push('`basis` must be "limit.context"')
  }

  const enforce = section.enforce
  if (enforce !== undefined && enforce !== "nudge" && enforce !== "watchdog" && enforce !== "interrupt") {
    problems.push('`enforce` must be "nudge", "watchdog" or "interrupt"')
  }

  const replaceMode = section.replaceMode
  if (replaceMode !== undefined && replaceMode !== "handover-plus-tail" && replaceMode !== "handover-only") {
    problems.push('`replaceMode` must be "handover-plus-tail" or "handover-only"')
  }

  const agents = section.agents
  if (agents !== undefined && !(Array.isArray(agents) && agents.every((agent) => typeof agent === "string" && agent.length > 0))) {
    problems.push("`agents` must be a list of non-empty agent ids")
  }

  let handover: HandoverPolicy = { ...defaults.handover }
  const handoverValue = section.handover
  if (handoverValue !== undefined) {
    if (!isRecord(handoverValue)) {
      problems.push("`handover` must be an object")
    } else {
      handover = {
        maxChars: readNumber(handoverValue, "maxChars", defaults.handover.maxChars, "positive", (value) => value > 0, problems, "handover.maxChars"),
        scratch: readBoolean(handoverValue, "scratch", defaults.handover.scratch, problems),
      }
    }
  }

  if (hardAtPercent < pauseAtPercent) problems.push("`hardAtPercent` must be at least `pauseAtPercent`")
  if (rearmBelowPercent >= pauseAtPercent) problems.push("`rearmBelowPercent` must be below `pauseAtPercent`")

  if (problems.length > 0) {
    return inertPolicy(`malformed \`context\` section (${problems.join("; ")})`, warn)
  }

  return {
    pauseAtPercent,
    hardAtPercent,
    rearmBelowPercent,
    floorTokens,
    basis: "limit.context",
    enforce: enforce === undefined ? defaults.enforce : (enforce as Enforcement),
    agents: agents === undefined ? [...defaults.agents] : [...(agents as string[])],
    replaceMode: replaceMode === undefined ? defaults.replaceMode : (replaceMode as ReplaceMode),
    handover,
    inert: false,
    warnings: [],
  }
}

/** Builds the inert policy: defaults in force, one loud warning emitted. */
function inertPolicy(reason: string, warn: (message: string) => void): ContextPolicy {
  const message = `apg_context: ${reason}; the context-budget guard is inert with default thresholds.`
  warn(message)
  return { ...CONTEXT_POLICY_DEFAULTS, handover: { ...CONTEXT_POLICY_DEFAULTS.handover }, agents: [...CONTEXT_POLICY_DEFAULTS.agents], inert: true, warnings: [message] }
}

/**
 * Classifies a measured fill against the pause and hard thresholds, gated by
 * the token floor. An unknown reading is `unknown`; a fill below the floor or
 * both thresholds is `ok`. The policy's `inert` flag does not suppress the
 * reading.
 */
export function contextState(fill: FillReading, policy: ContextPolicy): ContextState {
  const { used, percent } = fill
  if (used === null || percent === null) return "unknown"
  if (used < policy.floorTokens) return "ok"
  if (percent >= policy.hardAtPercent) return "over-hard"
  if (percent >= policy.pauseAtPercent) return "over-pause"
  return "ok"
}

/** True only when the fill re-arms: below the re-arm threshold, never on unknown. */
export function belowRearm(fill: FillReading, policy: ContextPolicy): boolean {
  return fill.percent !== null && fill.percent < policy.rearmBelowPercent
}

/** Measures a handover body against the policy's character cap. */
export function measureHandover(body: string, policy: ContextPolicy): HandoverSize {
  const chars = body.length
  const cap = policy.handover.maxChars
  return { chars, cap, within: chars <= cap }
}

/** True for a plain JSON object, never an array or null. */
function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

/** Reads a bounded percentage, recording a problem for a present bad value. */
function readPercent(section: Record<string, unknown>, key: string, fallback: number, problems: string[]): number {
  return readNumber(section, key, fallback, "a percentage between 0 and 100", (value) => value >= 0 && value <= 100, problems)
}

/** Reads a finite number passing `valid`, recording a problem for a present bad value. */
function readNumber(
  section: Record<string, unknown>,
  key: string,
  fallback: number,
  expectation: string,
  valid: (value: number) => boolean,
  problems: string[],
  label = key,
): number {
  const value = section[key]
  if (value === undefined) return fallback
  if (typeof value === "number" && Number.isFinite(value) && valid(value)) return value
  problems.push(`\`${label}\` must be ${expectation}`)
  return fallback
}

/** Reads a boolean, recording a problem for a present bad value. */
function readBoolean(section: Record<string, unknown>, key: string, fallback: boolean, problems: string[]): boolean {
  const value = section[key]
  if (value === undefined) return fallback
  if (typeof value === "boolean") return value
  problems.push(`\`handover.${key}\` must be a boolean`)
  return fallback
}
