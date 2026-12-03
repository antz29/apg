// Pure context-budget policy, measurement and decision library for the
// opencode-suite `apg_context` plugin.
//
// This module never imports `@opencode/plugin`: the plugin events and session
// messages are described structurally below, so the bun runner exercises the
// library with no live session. It performs no I/O — the caller supplies the
// parsed `apg/config.json` section, the session's messages and the model info.

/** The enforcement level a parsed policy resolves to. */
export type Enforcement = "nudge" | "watchdog" | "interrupt"

/**
 * The enforcement levels, in escalation order. The design's `force` level is
 * deliberately absent: it is never parsed, resolved or switched on.
 */
export const ENFORCEMENT_LEVELS = ["nudge", "watchdog", "interrupt"] as const satisfies readonly Enforcement[]

/** The default enforcement: the stable nudge plus the idle watchdog. */
export const DEFAULT_ENFORCEMENT: Enforcement = "watchdog"

/** The replacement shape a parsed policy declares for a checkpoint. */
export type ReplaceMode = "handover-plus-tail" | "handover-only"

/** The guard's reading of a measured fill against the policy thresholds. */
export type ContextState = "unknown" | "ok" | "over-pause" | "over-hard"

/** The threshold band a nudge belongs to; each band has one fixed wording. */
export type NudgeBand = "pause" | "hard"

/** The guard's latch across steps: `armed` and `paused` hold until re-arm. */
export type FillBucket = "fresh" | "armed" | "paused"

/** One step's hysteresis outcome: the latch and the band to nudge this step. */
export interface BucketDecision {
  bucket: FillBucket
  /** The band whose fixed wording to push this step, or null for none. */
  nudge: NudgeBand | null
}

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

/** The JSON-serialisable effective policy a `policy` read returns. */
export interface EffectivePolicyReport {
  pauseAtPercent: number
  hardAtPercent: number
  rearmBelowPercent: number
  floorTokens: number
  basis: "limit.context"
  enforce: Enforcement
  agents: string[]
  replaceMode: ReplaceMode
  handover: HandoverPolicy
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

/** Where the handover pins the repository. */
export interface HandoverWhere {
  project: string
  branch: string
  worktree: string
  head: string
  treeClean: boolean
}

/** The staged-flow position the handover records. */
export interface HandoverFlow {
  /** The staged-flow stage number, 1–9. */
  stage: number
  /** The plan project name. */
  plan: string
  /** The current plan phase number. */
  phase: number
  tasksDone: number
  tasksTotal: number
  /** The last completed task id, if any. */
  lastTask?: string
}

/** The structured state a handover document records (design §6.4). */
export interface HandoverState {
  where: HandoverWhere
  flow: HandoverFlow
  /** 1–5 bullets of what happened since the last handover; commit shas and paths only. */
  since?: readonly string[]
  /** Pending Feedback FQNs, unresolved judgments and pending research. */
  open?: readonly string[]
  /** The next dispatch: agent + task + one descriptive line. */
  next?: HandoverPosition
  /** Query tools and scratch paths to re-derive detail from. */
  rederive?: readonly string[]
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

/** A formatted handover document and its validation/measurement. */
export interface HandoverDocument {
  body: string
  validation: HandoverValidation
}

/** The per-session pending handover: the formatted body plus the position it resumes from. */
export interface PendingHandover {
  body: string
  position: HandoverPosition
}

/** The two-visit watchdog's per-session state: one instruction, then one checkpoint, then done. */
export type WatchdogState = "initial" | "instructed" | "done"

/** One idle-visit outcome: nothing, the handover instruction, or the checkpoint-plus-resume pair. */
export type WatchdogAction = "none" | "admit-write-handover" | "queue-checkpoint-and-resume"

/** The idle watchdog's decision for one visit, with the text to admit and the next state. */
export interface WatchdogDecision {
  action: WatchdogAction
  /** The synthetic input to admit, or null when the visit admits nothing. */
  admit: string | null
  /** The state the next visit starts from. */
  state: WatchdogState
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

/**
 * The stable nudge wording, one constant per band. Neither string carries the
 * live percentage or any per-step number: `system` is the request prefix, so a
 * changing nudge would invalidate provider prompt-cache reuse. The text is
 * byte-identical across the steps of one band and differs across bands.
 */
export const NUDGE_TEXT: Readonly<Record<NudgeBand, string>> = {
  pause:
    "Context budget: past the pause threshold — finish the current task at its next boundary, then write the handover before dispatching the next task.",
  hard: "Context budget: past the hard threshold — write the handover now and continue only after the checkpoint.",
}

/**
 * The fixed instruction the idle watchdog admits on visit 1 (fill over threshold,
 * no pending handover). Stable wording, like the nudge, and it names the tool
 * action rather than carrying the percentage.
 */
export const WATCHDOG_WRITE_HANDOVER =
  "Context budget: the session is stopping over the pause threshold without a handover — write the handover now with the apg_context handover action, then continue."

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
    enforce: resolveEnforcement(enforce),
    agents: agents === undefined ? [...defaults.agents] : [...(agents as string[])],
    replaceMode: replaceMode === undefined ? defaults.replaceMode : (replaceMode as ReplaceMode),
    handover,
    inert: false,
    warnings: [],
  }
}

/** Resolves a raw or parsed value to one of the three levels; anything else takes the watchdog default. */
export function resolveEnforcement(value: unknown): Enforcement {
  return value === "nudge" || value === "watchdog" || value === "interrupt" ? value : DEFAULT_ENFORCEMENT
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

/**
 * Advances the guard's hysteresis latch one step. A fill at/over the pause
 * threshold arms a fresh latch (`armed`), the hard threshold escalates it
 * (`paused`), and a paused latch stays paused across the band; only a fill
 * below the re-arm threshold returns to `fresh`. A transient dip above re-arm
 * holds the latch, and an unknown reading (or one under the token floor) never
 * arms. The returned `nudge` is the band whose fixed text to push this step
 * (null for none), keyed to the current fill so a band's prefix is stable.
 */
export function nextBucket(previous: FillBucket, fill: FillReading, policy: ContextPolicy): BucketDecision {
  const state = contextState(fill, policy)
  if (state === "unknown") return { bucket: previous, nudge: null }
  if (belowRearm(fill, policy)) return { bucket: "fresh", nudge: null }
  if (state === "ok") return { bucket: previous, nudge: null }
  const bucket: FillBucket = state === "over-hard" || previous === "paused" ? "paused" : "armed"
  return { bucket, nudge: state === "over-hard" ? "hard" : "pause" }
}

/**
 * Reserves a pushed nudge's own token cost from the outgoing output budget.
 * With no nudge (`nudgeTokens <= 0`) the caller's `maxTokens` is returned
 * unchanged. With a nudge the cost is subtracted but the result never drops
 * below `floorTokens` and never exceeds `maxTokens`; a caller already below the
 * floor therefore keeps its own value, never raised.
 */
export function clampMaxTokens(maxTokens: number, floorTokens: number, nudgeTokens: number): number {
  if (nudgeTokens <= 0) return maxTokens
  return Math.min(maxTokens, Math.max(floorTokens, maxTokens - nudgeTokens))
}

/** The effective-policy report a `policy` read returns: every key resolved, inert flag and warnings included. */
export function effectivePolicyReport(policy: ContextPolicy): EffectivePolicyReport {
  return {
    pauseAtPercent: policy.pauseAtPercent,
    hardAtPercent: policy.hardAtPercent,
    rearmBelowPercent: policy.rearmBelowPercent,
    floorTokens: policy.floorTokens,
    basis: policy.basis,
    enforce: policy.enforce,
    agents: [...policy.agents],
    replaceMode: policy.replaceMode,
    handover: { ...policy.handover },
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
 * Formats the durable handover document in the design §6.4 shape from structured
 * state: pointers, not prose, and descriptive state rather than imperative
 * procedure. Empty optional sections are skipped and the body is validated
 * against the policy cap by `validateHandover`.
 */
export function formatHandover(state: HandoverState, policy: ContextPolicy): HandoverDocument {
  const { where, flow } = state
  const sections = [
    [
      "## Where we are",
      `- project: ${where.project}`,
      `- branch: ${where.branch}`,
      `- worktree: ${where.worktree}`,
      `- HEAD: ${where.head}`,
      `- tree: ${where.treeClean ? "clean" : "dirty"}`,
    ].join("\n"),
    [
      "## Staged flow position",
      `- stage: ${flow.stage}`,
      `- plan: ${flow.plan}`,
      `- phase: ${flow.phase}`,
      `- tasks: ${flow.tasksDone}/${flow.tasksTotal} done`,
      ...(flow.lastTask ? [`- last completed task: ${flow.lastTask}`] : []),
    ].join("\n"),
  ]

  const since = bulletLines(state.since, 5)
  if (since.length > 0) sections.push(["## Since the last handover", ...since].join("\n"))
  const open = bulletLines(state.open)
  if (open.length > 0) sections.push(["## Open items", ...open].join("\n"))
  const next = nextDispatchLine(state.next)
  if (next !== null) sections.push(["## Next dispatch", next].join("\n"))
  const rederive = state.rederive && state.rederive.length > 0 ? state.rederive : HANDOVER_REDERIVE_DEFAULTS
  sections.push(["## Re-derive from", ...bulletLines(rederive)].join("\n"))

  const body = `${sections.join("\n\n")}\n`
  return { body, validation: validateHandover(body, policy) }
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

/**
 * The idle watchdog's two-visit decision. Visit 1 (`initial`, fill at/over the
 * pause threshold, no pending handover) admits the fixed write-handover
 * instruction and moves to `instructed`. Visit 2 (`instructed`, a pending
 * handover now present) admits the resume text and moves to `done`; the hook
 * queues the checkpoint itself. Every other visit admits nothing: a fill under
 * the threshold, an unknown fill, an inert policy, `enforce: "nudge"`, a
 * completed loop, or an `instructed` visit whose handover never arrived. The
 * state can therefore advance only initial → instructed → done, which bounds
 * the loop to exactly one instruction admission then one checkpoint admission.
 */
export function watchdogDecision(
  state: WatchdogState,
  fill: FillReading,
  handover: PendingHandover | null | undefined,
  policy: ContextPolicy,
): WatchdogDecision {
  if (state === "done" || policy.inert || policy.enforce === "nudge") return { action: "none", admit: null, state }
  if (!knownFill(fill)) return { action: "none", admit: null, state }
  const level = contextState(fill, policy)
  if (level !== "over-pause" && level !== "over-hard") return { action: "none", admit: null, state }
  if (state === "initial") {
    if (handover) return { action: "none", admit: null, state }
    return { action: "admit-write-handover", admit: WATCHDOG_WRITE_HANDOVER, state: "instructed" }
  }
  if (!handover) return { action: "none", admit: null, state }
  return { action: "queue-checkpoint-and-resume", admit: resumeText(handover.position), state: "done" }
}

/**
 * True only when enforcement is `interrupt` and the known fill is at/over the
 * hard threshold. Unknown fills and inert policies never trigger; an interrupt
 * at another level is left to the nudge/watchdog path.
 */
export function shouldInterrupt(fill: FillReading, policy: ContextPolicy): boolean {
  if (policy.inert || policy.enforce !== "interrupt") return false
  if (!knownFill(fill)) return false
  return contextState(fill, policy) === "over-hard"
}

/** The default re-derive pointers: the plan/review queries every handover starts from. */
const HANDOVER_REDERIVE_DEFAULTS: readonly string[] = ["apg_plan_tasks", "apg_review", "apg_plan_phases"]

/** Renders a trimmed bullet list, dropping blanks and keeping at most `limit`. */
function bulletLines(values: readonly string[] | undefined, limit = Number.POSITIVE_INFINITY): string[] {
  if (!values) return []
  const lines: string[] = []
  for (const value of values) {
    const line = value.trim()
    if (line.length === 0) continue
    lines.push(`- ${line}`)
    if (lines.length >= limit) break
  }
  return lines
}

/** Renders the next-dispatch section as descriptive state, or null when no dispatch is recorded. */
function nextDispatchLine(position: HandoverPosition | undefined): string | null {
  if (!position) return null
  const task = position.task?.trim()
  const agent = position.agent?.trim()
  const intent = position.intent?.trim()
  let line: string
  if (task && agent) line = `next dispatch is ${agent} against ${task}.`
  else if (task) line = `next task is ${task}.`
  else if (agent) line = `next dispatch is to ${agent}.`
  else return null
  return intent ? `${line} ${intent}` : line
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

/** Reads a boolean, recording a problem for a present bad value. */
function readBoolean(section: Record<string, unknown>, key: string, fallback: boolean, problems: string[]): boolean {
  const value = section[key]
  if (value === undefined) return fallback
  if (typeof value === "boolean") return value
  problems.push(`\`handover.${key}\` must be a boolean`)
  return fallback
}
