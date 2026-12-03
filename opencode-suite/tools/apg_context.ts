import { Plugin } from "@opencode/plugin"
import { mkdir, readFile, writeFile } from "node:fs/promises"
import path from "node:path"

import { resolveProjectWorktree, type ToolContext } from "../lib/apg.ts"
import {
  clampMaxTokens,
  contextState,
  effectivePolicyReport,
  measureFill,
  nextBucket,
  NUDGE_TEXT,
  parseContextPolicy,
  pendingHandover,
  shouldInterrupt,
  validateHandover,
  watchdogDecision,
  type ContextPolicy,
  type ContextState,
  type FillBucket,
  type FillReading,
  type HandoverPosition,
  type ModelLike,
  type NudgeBand,
  type PendingHandover,
  type SessionMessageLike,
  type WatchdogState,
} from "../lib/context_budget.ts"

type ApgContextInput = { project: string; action: string; body?: string; nextTask?: string; nextAgent?: string }

/** The `status` reply: a measured fill against the parsed project policy. */
export interface ContextStatus {
  used: number | null
  limit: number | null
  percent: number | null
  state: ContextState
  /** The session model as `<providerID>/<id>`, or null when it is not resolved. */
  model: string | null
  /** The measurement window's start: the last completed compaction, else the first message. */
  since: string | null
}

/** The message slice the status action reads: the library's slice plus the step's model. */
type MessageLike = SessionMessageLike & { model?: ModelRefLike | null }

type ModelRefLike = { id?: string; providerID?: string }

/** The plugin surface the tool and the hook close over at `setup(ctx)`. */
export interface ContextSurface {
  session: {
    context(input: { sessionID: string }): Promise<readonly MessageLike[]>
    get(
      input: { sessionID: string },
    ): Promise<{
      model?: ModelRefLike | null
      parentID?: string | null
      agent?: string | null
      location?: { directory?: string } | null
    } | null | undefined>
    /** Queues a compaction; `delivery: "steer"` is promoted before the next prompt. */
    compact(input: { sessionID: string; delivery?: "steer" | "queue" }): Promise<unknown>
    /** Admits input into the running execution; used by the idle watchdog. */
    synthetic(input: { sessionID: string; text: string }): Promise<unknown>
    /** Interrupts the running execution; lands after the hook returns, never mid-tool. */
    interrupt(input: { sessionID: string; resume?: boolean }): Promise<unknown>
  }
  model: {
    list(input?: unknown): Promise<{ data?: readonly ModelLike[] }>
  }
}

/** The per-step `context` event the guard reads and edits (a structural slice of `SessionContext`). */
export interface ContextHookEvent {
  sessionID: string
  /** The step's model reference, the authoritative source for the catalogue lookup. */
  model: ModelRefLike
  /** The step's agent id, matched against the policy's `agents` scope. */
  agent: string
  /** The request's system parts; a band's fixed nudge is appended here. */
  system: Array<{ type: "text"; text: string } & Record<string, unknown>>
  /** The request options; `maxTokens` is clamped when a nudge is pushed. */
  options: { maxTokens?: number } & Record<string, unknown>
}

/** The `compaction` event the guard may answer with a pending handover (a structural slice of `SessionCompaction`). */
export interface CompactionHookEvent {
  sessionID: string
  /** The compaction result; when absent the engine summarizes the transcript. */
  result?: { summary: string; native?: unknown; metadata?: Record<string, unknown> }
}

/** The `experimental.idle` event the watchdog reads (a structural slice of `SessionIdle`). */
export interface IdleHookEvent {
  sessionID: string
  /** Work still running when the session reached idle; informational only. */
  background?: unknown
}

/** One measured fill cached per session, so `status` answers from the hook's same reading. */
interface CachedFill {
  used: number | null
  limit: number | null
  percent: number | null
  state: ContextState
}

/** The per-session caches: the last reading, the hysteresis latch and the band already nudged. */
const sessionFills = new Map<string, CachedFill>()
const sessionBuckets = new Map<string, FillBucket>()
const sessionNudgedBand = new Map<string, NudgeBand>()

/** This guard's pending handover per session, consumed by that session's next compaction. */
const sessionHandovers = new Map<string, PendingHandover>()

/** The idle watchdog's per-session two-visit state, bounded `initial` → `instructed` → `done`. */
const sessionWatchdog = new Map<string, WatchdogState>()

/** The per-session handover counter behind the durable copy's `-<n>` suffix, starting at 1. */
const sessionHandoverCount = new Map<string, number>()

/** The model catalogue is resolved once per provider/model; only hits are cached so a miss retries. */
const modelInfoCache = new Map<string, ModelLike>()

/** A rough characters-per-token ratio for estimating a pushed nudge's own output cost. */
const NUDGE_CHARS_PER_TOKEN = 4

/** The nudge's cost in tokens, reserved from the outgoing output budget. */
function nudgeTokenEstimate(text: string): number {
  return Math.ceil(text.length / NUDGE_CHARS_PER_TOKEN)
}

/** The seams the actions reach, injectable for the side-effect-free int tier. */
export interface ContextDeps {
  resolveWorktree(context: ToolContext, project: string): Promise<string>
  readConfig(worktree: string): Promise<unknown>
  /** Writes the durable handover copy; optional so every existing fake stays assignable. */
  writeHandover?(file: string, body: string): Promise<void>
}

/** The real seams: the suite's registered-project resolution and the worktree's `apg/config.json`. */
export const CONTEXT_DEPS: ContextDeps = {
  resolveWorktree: resolveProjectWorktree,
  readConfig: readContextSection,
  writeHandover: writeHandoverFile,
}

/**
 * The `status` action: resolve the named project, parse its `context` policy and
 * measure the caller session's fill. An absent model or usage is `unknown` with
 * every number null, never zero.
 */
export async function contextStatus(
  surface: ContextSurface,
  context: ToolContext,
  project: string,
  deps: ContextDeps = CONTEXT_DEPS,
): Promise<ContextStatus> {
  const worktree = await deps.resolveWorktree(context, project)
  const policy = parseContextPolicy(await deps.readConfig(worktree))
  const messages = await surface.session.context({ sessionID: context.sessionID })
  const model = await resolveModel(surface, context.sessionID, messages)
  const cached = sessionFills.get(context.sessionID)
  if (cached) return { ...cached, model: model.label, since: measurementStart(messages) }
  const measured = measureFill(messages, model.info)
  const fill: FillReading = measured.percent === null ? { used: null, limit: null, percent: null } : measured
  return {
    used: fill.used,
    limit: fill.limit,
    percent: fill.percent,
    state: contextState(fill, policy),
    model: model.label,
    since: measurementStart(messages),
  }
}

/**
 * The `policy` action: resolve the named project, parse its `context` policy
 * and return the effective-policy report (every key resolved, inert flag and
 * warnings included). Reuses the status action's seams.
 */
export async function contextPolicy(context: ToolContext, project: string, deps: ContextDeps = CONTEXT_DEPS) {
  const worktree = await deps.resolveWorktree(context, project)
  return effectivePolicyReport(parseContextPolicy(await deps.readConfig(worktree)))
}

/** The `handover` reply: the durable scratch path, the new-context note and the body's measurement. */
export interface HandoverReply {
  /** The absolute path of the durable copy under the worktree's `apg/.scratch/`. */
  path: string
  /** The note the agent resumes from; the checkpoint lands before the next prompt. */
  note: string
  chars: number
  cap: number
}

/**
 * The `handover` action: resolve the named project, validate the body against
 * its policy's cap, write the durable copy under `apg/.scratch/`, record the
 * pending handover for the caller's session, then queue one steer compaction.
 * A refused body returns its reason before anything is written or queued.
 */
export async function contextHandover(
  surface: ContextSurface,
  context: ToolContext,
  project: string,
  input: { body?: string; nextTask?: string; nextAgent?: string } = {},
  deps: ContextDeps = CONTEXT_DEPS,
): Promise<HandoverReply | { error: string }> {
  const worktree = await deps.resolveWorktree(context, project)
  const policy = parseContextPolicy(await deps.readConfig(worktree))
  const body = input.body
  const validation = validateHandover(body, policy)
  if (!validation.valid || typeof body !== "string") return { error: validation.reason ?? "the handover body is invalid" }

  const index = (sessionHandoverCount.get(context.sessionID) ?? 0) + 1
  sessionHandoverCount.set(context.sessionID, index)
  const file = path.join(worktree, "apg", ".scratch", `handover-${project}-${index}.md`)
  await (deps.writeHandover ?? writeHandoverFile)(file, body)

  const position: HandoverPosition = {}
  if (input.nextTask) position.task = input.nextTask
  if (input.nextAgent) position.agent = input.nextAgent
  sessionHandovers.set(context.sessionID, pendingHandover(body, position))

  // Exactly one steer compaction per handover: this is the only queue site in
  // the file, on the success path after the write and the pending record.
  await surface.session.compact({ sessionID: context.sessionID, delivery: "steer" })

  return {
    path: file,
    note: "Handover recorded. The checkpoint is applied before the next prompt; continue from the handover document and re-derive detail from the plan graph.",
    chars: validation.chars,
    cap: validation.cap,
  }
}

/**
 * The per-step `context` hook: for the primary session only, measures the fill,
 * caches it for `status`, appends one band-fixed nudge when the band arms, and
 * reserves the nudge's cost from the output budget. Swallows every fault so a
 * guard error never blocks the step.
 */
export async function applyContextHook(
  surface: ContextSurface,
  event: ContextHookEvent,
  deps: ContextDeps = CONTEXT_DEPS,
): Promise<void> {
  try {
    const session = await surface.session.get({ sessionID: event.sessionID })
    if (!session || session.parentID) return
    const directory = session.location?.directory
    if (!directory) return
    const policy = parseContextPolicy(await deps.readConfig(directory))
    if (policy.agents.length > 0 && event.agent && !policy.agents.includes(event.agent)) return
    const fill = await measureSessionFill(surface, event.sessionID, policy, event.model)
    if (policy.inert) return
    const previous = sessionBuckets.get(event.sessionID) ?? "fresh"
    const decision = nextBucket(previous, fill, policy)
    sessionBuckets.set(event.sessionID, decision.bucket)
    if (decision.bucket === "fresh") sessionNudgedBand.delete(event.sessionID)
    if (decision.nudge !== null && sessionNudgedBand.get(event.sessionID) !== decision.nudge) {
      const text = NUDGE_TEXT[decision.nudge]
      event.system.push({ type: "text", text })
      sessionNudgedBand.set(event.sessionID, decision.nudge)
      if (event.options && typeof event.options.maxTokens === "number") {
        event.options.maxTokens = clampMaxTokens(event.options.maxTokens, policy.floorTokens, nudgeTokenEstimate(text))
      }
    }
    // `interrupt` lands after the hook returns, never mid-tool; only that level acts.
    if (shouldInterrupt(fill, policy)) await surface.session.interrupt({ sessionID: event.sessionID })
  } catch {
    // Never throw: a guard fault leaves the session running unguarded.
  }
}

/**
 * The `compaction` hook: answers a compaction with this guard's pending handover
 * for that session, then clears it. Any other compaction is left untouched so
 * the engine's own summary stands. Sets no `native` and never throws.
 */
export async function applyCompactionHook(event: CompactionHookEvent): Promise<void> {
  try {
    const pending = sessionHandovers.get(event.sessionID)
    if (!pending) return
    event.result = { summary: pending.body, metadata: { apg: "handover" } }
    sessionHandovers.delete(event.sessionID)
  } catch {
    // Never throw: a fault leaves the engine's own compaction in force.
  }
}

/**
 * The `experimental.idle` watchdog: for the primary, in-scope session it admits
 * the fixed write-handover instruction once, then queues the checkpoint and
 * admits the resume once, and admits nothing after. A `nudge` policy or an
 * unknown fill leaves the idle session alone, and no checkpoint is queued
 * without a pending handover. Swallows every fault.
 */
export async function applyIdleHook(
  surface: ContextSurface,
  event: IdleHookEvent,
  deps: ContextDeps = CONTEXT_DEPS,
): Promise<void> {
  try {
    const session = await surface.session.get({ sessionID: event.sessionID })
    if (!session || session.parentID) return
    const directory = session.location?.directory
    if (!directory) return
    const policy = parseContextPolicy(await deps.readConfig(directory))
    const agent = session.agent
    if (agent && policy.agents.length > 0 && !policy.agents.includes(agent)) return
    const fill = sessionFills.get(event.sessionID) ?? (await measureSessionFill(surface, event.sessionID, policy, session.model))
    const state = sessionWatchdog.get(event.sessionID) ?? "initial"
    const decision = watchdogDecision(state, fill, sessionHandovers.get(event.sessionID), policy)
    // Persist first: a rejecting admit must never repeat the pair.
    sessionWatchdog.set(event.sessionID, decision.state)
    if (decision.action === "admit-write-handover" && decision.admit !== null) {
      await surface.session.synthetic({ sessionID: event.sessionID, text: decision.admit })
    } else if (decision.action === "queue-checkpoint-and-resume" && decision.admit !== null) {
      // Compact first: the engine promotes the steered checkpoint ahead of the
      // resume prompt admitted in this same visit.
      await surface.session.compact({ sessionID: event.sessionID, delivery: "steer" })
      await surface.session.synthetic({ sessionID: event.sessionID, text: decision.admit })
    }
  } catch {
    // Never throw: a watchdog fault leaves the session running unguarded.
  }
}

export default Plugin.define({
  id: "apg_context",
  async setup(ctx) {
    const surface = { session: ctx.session, model: ctx.model } as unknown as ContextSurface
    await ctx.session.hook("context", (event) => applyContextHook(surface, event as unknown as ContextHookEvent))
    await ctx.session.hook("compaction", (event) => applyCompactionHook(event as unknown as CompactionHookEvent))
    await ctx.session.hook("experimental.idle", (event) => applyIdleHook(surface, event as unknown as IdleHookEvent))
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_context",
        options: { codemode: false },
        description:
          "Context-budget guard. `action=status` resolves the registered `project`, parses its `apg/config.json` `context` policy, measures the caller session's fill (used tokens, the model's context limit and the derived percentage) from opencode's own session messages, and returns `{ used, limit, percent, state, model, since }` as JSON — `state` is `ok`, `over-pause`, `over-hard` or `unknown`, and an unknown reading has null numbers, never zero. `since` is the measurement window's start: the last completed compaction, else the session start. `action=policy` returns the effective context policy as JSON — every resolved pause/hard/re-arm/floor threshold, enforcement, scope, replacement mode and handover cap, plus the inert flag and warnings. `action=handover` validates the `body` markdown against the policy's handover cap, writes the durable copy to `<worktree>/apg/.scratch/handover-<project>-<n>.md`, records the pending handover for the caller session, queues one steer compaction (the next compaction uses the body as its summary, tagged `apg: handover`) and returns the path plus the new-context note; optional `nextTask`/`nextAgent` record the resume position. `status` and `policy` are pure reads; no graph write, no session wait.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            action: { type: "string", description: '"status" measures the fill; "policy" reports the effective context policy; "handover" persists a handover and queues the checkpoint.' },
            body: { type: "string", description: 'The handover markdown for action="handover": descriptive state in the design shape, at or under the policy\'s handover cap.' },
            nextTask: { type: "string", description: 'The next task id to resume from, e.g. "<plan>/plan.phase-03.task-2".' },
            nextAgent: { type: "string", description: 'The agent FQN the next dispatch goes to, e.g. "agent.implementer".' },
          },
          required: ["project", "action"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          try {
            const input = raw as ApgContextInput
            const { project, action } = input
            if (!project) return { content: "Error: project is required" }
            if (!action) return { content: "Error: action is required" }
            const merged: ToolContext = {
              agent: context.agent,
              sessionID: context.sessionID,
              messageID: context.messageID,
              id: context.id,
              location: ctx.location,
            }
            if (action === "policy") {
              return { content: JSON.stringify(await contextPolicy(merged, project), null, 2) }
            }
            if (action === "handover") {
              const result = await contextHandover(surface, merged, project, {
                body: input.body,
                nextTask: input.nextTask,
                nextAgent: input.nextAgent,
              })
              if ("error" in result) return { content: `Error: ${result.error}` }
              return { content: JSON.stringify(result, null, 2) }
            }
            if (action !== "status") {
              return { content: `Error: apg_context action "${action}" is not implemented yet; only "status", "policy" and "handover" are available.` }
            }
            const status = await contextStatus(surface, merged, project)
            return { content: JSON.stringify(status, null, 2) }
          } catch (err) {
            return { content: `Error: ${err instanceof Error ? err.message : String(err)}` }
          }
        },
      })
    })
  },
})

/**
 * Measures a session's fill through the normal `session.context`/model path and
 * caches it, so `status` and the idle watchdog answer from the same reading. An
 * unknown component stays `unknown`, never zero.
 */
async function measureSessionFill(
  surface: ContextSurface,
  sessionID: string,
  policy: ContextPolicy,
  preferred?: ModelRefLike | null,
): Promise<FillReading> {
  const messages = await surface.session.context({ sessionID })
  const model = await resolveModel(surface, sessionID, messages, preferred, true)
  const measured = measureFill(messages, model.info)
  const fill: FillReading = measured.percent === null ? { used: null, limit: null, percent: null } : measured
  sessionFills.set(sessionID, { used: fill.used, limit: fill.limit, percent: fill.percent, state: contextState(fill, policy) })
  return fill
}

/**
 * The session's model info: the step's model reference first, else the
 * session's selection or the newest assistant step's. The catalogue lookup is
 * cached per provider/model; a missing reference or an unavailable model leaves
 * `info` null so the fill is `unknown`, never zero.
 */
async function resolveModel(
  surface: ContextSurface,
  sessionID: string,
  messages: readonly MessageLike[],
  preferred?: ModelRefLike | null,
  cache = false,
): Promise<{ info: ModelLike | null; label: string | null }> {
  const ref = preferred?.id && preferred.providerID ? preferred : await sessionModelRef(surface, sessionID, messages)
  if (!ref?.id || !ref.providerID) return { info: null, label: null }
  const key = `${ref.providerID}/${ref.id}`
  let info: ModelLike | null = cache ? (modelInfoCache.get(key) ?? null) : null
  if (!info) {
    try {
      const listed = await surface.model.list()
      info = (listed.data ?? []).find((model) => model.id === ref.id && model.providerID === ref.providerID) ?? null
      if (info && cache) modelInfoCache.set(key, info)
    } catch {
      info = null
    }
  }
  return { info, label: key }
}

/** The session's model reference, falling back to the newest assistant step's. */
async function sessionModelRef(
  surface: ContextSurface,
  sessionID: string,
  messages: readonly MessageLike[],
): Promise<ModelRefLike | null> {
  try {
    const session = await surface.session.get({ sessionID })
    const ref = session?.model
    if (ref?.id && ref.providerID) return ref
  } catch {
    // Fall back to the message's reference; an unavailable session is not fatal.
  }
  for (let index = messages.length - 1; index >= 0; index--) {
    const ref = messages[index]?.model
    if (ref?.id && ref.providerID) return ref
  }
  return null
}

/** The measurement window's start: the last completed compaction, else the first message. */
function measurementStart(messages: readonly MessageLike[] | null | undefined): string | null {
  if (!messages || messages.length === 0) return null
  for (let index = messages.length - 1; index >= 0; index--) {
    const message = messages[index]
    if (message?.type === "compaction" && message.status === "completed" && message.id) return message.id
  }
  return messages[0]?.id ?? null
}

/**
 * Writes the durable handover copy, creating the gitignored `.scratch` directory
 * when absent. The default `ContextDeps.writeHandover` seam.
 */
async function writeHandoverFile(file: string, body: string): Promise<void> {
  await mkdir(path.dirname(file), { recursive: true })
  await writeFile(file, body, "utf8")
}

/**
 * Reads the `context` section from `<worktree>/apg/config.json`. A read fault
 * yields `undefined`; a parse fault yields the raw text, so `parseContextPolicy`
 * reports the fault and stays inert rather than adopting a wrong threshold.
 */
async function readContextSection(worktree: string): Promise<unknown> {
  let raw: string
  try {
    raw = await readFile(path.join(worktree, "apg", "config.json"), "utf8")
  } catch {
    return undefined
  }
  try {
    const parsed: unknown = JSON.parse(raw)
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? (parsed as Record<string, unknown>).context : undefined
  } catch {
    return raw
  }
}
