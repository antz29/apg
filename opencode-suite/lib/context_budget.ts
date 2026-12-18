// Pure context-budget policy, measurement and decision library for the
// opencode-suite `apg_context` plugin: the live fill arithmetic, the threshold
// table, the policy parser, handover validation, and the helpers behind the
// status/policy/handover actions and the three hooks (`context`, `compaction`,
// `experimental.idle`).
//
// This module never imports `@opencode/plugin`: the plugin events and session
// messages are described structurally below, so the bun runner exercises the
// library with no live session. It performs no I/O — the caller supplies the
// parsed `apg/config.json` section, the session's messages and the model info.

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
}

/** A parsed context policy with every key resolved to its effective value. */
export interface ContextPolicy {
  lowerAtPercent: number
  pauseAtPercent: number
  hardAtPercent: number
  hardMarginPercent: number
  floorTokens: number
  basis: "limit.context"
  agents: readonly string[]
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

/** The JSON-serialisable effective policy a `policy` read returns. */
export interface EffectivePolicyReport {
  lowerAtPercent: number
  pauseAtPercent: number
  hardAtPercent: number
  hardMarginPercent: number
  floorTokens: number
  basis: "limit.context"
  agents: string[]
  handover: Pick<HandoverPolicy, "maxChars">
  /** True when the section was absent or malformed, so the defaults are inert. */
  inert: boolean
  /** The loud warning(s) an inert parse emitted; empty for a valid section. */
  warnings: string[]
}

/** The next task / next dispatch a handover resumes from (design §6.4). */
export interface HandoverPosition {
  /** The agent FQN the next dispatch goes to, e.g. `agent.implementer`. */
  agent?: string
  /** The next task id, e.g. `navigator-context-budget/plan.phase-03.task-2`. */
  task?: string
  /** One descriptive line of what the next dispatch does. */
  intent?: string
}

/** A handover body validated against the policy's character cap. */
export interface HandoverValidation {
  /** True only for a non-empty body at or under the cap. */
  valid: boolean
  chars: number
  cap: number
  /** True when the measured length is at or under the cap. */
  within: boolean
  /** The refusal reason when invalid; null when valid. */
  reason: string | null
}

/** The per-session pending handover: the formatted body plus the position it resumes from. */
export interface PendingHandover {
  body: string
  position: HandoverPosition
}

/** Every default a missing `context` key takes. */
export const CONTEXT_POLICY_DEFAULTS = {
  lowerAtPercent: 30,
  pauseAtPercent: 40,
  hardAtPercent: 60,
  hardMarginPercent: 5,
  floorTokens: 4000,
  basis: "limit.context",
  agents: ["codebase-navigator"],
  handover: { maxChars: 6000 },
} as const

/** A fill with no known component. */
export const UNKNOWN_FILL: FillReading = { used: null, limit: null, percent: null }

/**
 * The fixed per-band advisory lines. Each is a constant string — no live
 * percentage and no band ordinal — so the appended bytes are identical across
 * steps within one band.
 */
export const ADVISORY_LOWER_TEXT =
  "Context budget advisory: write the handover at a green phase review or the project merge, whichever is sooner."
export const ADVISORY_PAUSE_TEXT =
  "Context budget advisory: begin task-end handover — finish the current task, then write the handover before dispatching the next task."
export const ADVISORY_HARD_MARGIN_TEXT =
  "Context budget warning: forced compaction at the hard threshold — write the handover after the next task."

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

  const lowerAtPercent = readPercent(section, "lowerAtPercent", defaults.lowerAtPercent, problems)
  const pauseAtPercent = readPercent(section, "pauseAtPercent", defaults.pauseAtPercent, problems)
  const hardAtPercent = readPercent(section, "hardAtPercent", defaults.hardAtPercent, problems)
  const hardMarginPercent = readPercent(section, "hardMarginPercent", defaults.hardMarginPercent, problems)
  const floorTokens = readNumber(section, "floorTokens", defaults.floorTokens, "zero or more", (value) => value >= 0, problems)

  const basis = section.basis
  if (basis !== undefined && basis !== "limit.context") {
    problems.push('`basis` must be "limit.context"')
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
      }
    }
  }

  if (lowerAtPercent >= pauseAtPercent) problems.push("`lowerAtPercent` must be below `pauseAtPercent`")
  if (hardAtPercent < pauseAtPercent) problems.push("`hardAtPercent` must be at least `pauseAtPercent`")
  if (hardAtPercent > 60) problems.push("`hardAtPercent` must be at most 60")
  if (hardAtPercent - hardMarginPercent <= pauseAtPercent) problems.push("`hardAtPercent` minus `hardMarginPercent` must be above `pauseAtPercent`")

  if (problems.length > 0) {
    return inertPolicy(`malformed \`context\` section (${problems.join("; ")})`, warn)
  }

  return {
    lowerAtPercent,
    pauseAtPercent,
    hardAtPercent,
    hardMarginPercent,
    floorTokens,
    basis: "limit.context",
    agents: agents === undefined ? [...defaults.agents] : [...(agents as string[])],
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

/** Measures a handover body against the policy's character cap. */
export function measureHandover(body: string, policy: ContextPolicy): HandoverSize {
  const chars = body.length
  const cap = policy.handover.maxChars
  return { chars, cap, within: chars <= cap }
}

/**
 * Maps a fresh fill reading to the fixed advisory line for its band, reading
 * every boundary from the passed policy and holding no band state.
 */
export function advisoryLine(fill: FillReading, policy: ContextPolicy): string | null {
  if (!knownFill(fill)) return null
  const { used, percent } = fill
  if (used < policy.floorTokens) return null
  if (percent < policy.lowerAtPercent) return null
  if (percent < policy.pauseAtPercent) return ADVISORY_LOWER_TEXT
  if (percent < policy.hardAtPercent - policy.hardMarginPercent) return ADVISORY_PAUSE_TEXT
  return ADVISORY_HARD_MARGIN_TEXT
}

/**
 * Clamps an outgoing output budget by deducting a reserved token cost: with no
 * cost (`<= 0`) the caller's `maxTokens` is returned unchanged, and otherwise
 * the result never drops below `floorTokens` and never exceeds `maxTokens`; a
 * caller already below the floor therefore keeps its own value, never raised.
 */
export function clampMaxTokens(maxTokens: number, floorTokens: number, nudgeTokens: number): number {
  if (nudgeTokens <= 0) return maxTokens
  return Math.min(maxTokens, Math.max(floorTokens, maxTokens - nudgeTokens))
}

/** The effective-policy report a `policy` read returns: every key resolved, inert flag and warnings included. */
export function effectivePolicyReport(policy: ContextPolicy): EffectivePolicyReport {
  return {
    lowerAtPercent: policy.lowerAtPercent,
    pauseAtPercent: policy.pauseAtPercent,
    hardAtPercent: policy.hardAtPercent,
    hardMarginPercent: policy.hardMarginPercent,
    floorTokens: policy.floorTokens,
    basis: policy.basis,
    agents: [...policy.agents],
    handover: { maxChars: policy.handover.maxChars },
    inert: policy.inert,
    warnings: [...policy.warnings],
  }
}

/**
 * Validates a state-descriptive handover body against the policy's cap. Accepted
 * only when present, non-empty and within `handover.maxChars`; a refusal carries
 * a clear reason instead of throwing, so the tool can map it to an error string.
 */
export function validateHandover(body: string | null | undefined, policy: ContextPolicy): HandoverValidation {
  const cap = policy.handover.maxChars
  if (typeof body !== "string") {
    return { valid: false, chars: 0, cap, within: true, reason: "the handover body is absent" }
  }
  const { chars, within } = measureHandover(body, policy)
  if (body.trim().length === 0) {
    return { valid: false, chars, cap, within, reason: "the handover body is empty" }
  }
  if (!within) {
    return { valid: false, chars, cap, within, reason: `the handover body is ${chars} chars, over the ${cap}-char cap` }
  }
  return { valid: true, chars, cap, within, reason: null }
}

/**
 * Derives the resume instruction from a recorded next task / next dispatch
 * position, naming the task id and agent so the post-checkpoint session resumes
 * without re-reading the transcript. A pure function with no I/O.
 */
export function resumeText(position: HandoverPosition | null | undefined): string {
  const task = position?.task?.trim()
  const agent = position?.agent?.trim()
  if (task && agent) return `Resume: the next dispatch is ${agent} against ${task}.`
  if (task) return `Resume: the next task is ${task}.`
  if (agent) return `Resume: the next dispatch is to ${agent}.`
  return "Resume from the handover document."
}

/** Records a validated handover body and its resume position as the per-session pending value. */
export function pendingHandover(body: string, position?: HandoverPosition): PendingHandover {
  return { body, position: { ...position } }
}

/** True for a plain JSON object, never an array or null. */
function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

/** True only when every fill component is a finite number, never on a null or `NaN` component. */
function knownFill(fill: FillReading): fill is FillReading & { used: number; limit: number; percent: number } {
  return (
    fill.used !== null &&
    fill.limit !== null &&
    fill.percent !== null &&
    Number.isFinite(fill.used) &&
    Number.isFinite(fill.limit) &&
    Number.isFinite(fill.percent)
  )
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
