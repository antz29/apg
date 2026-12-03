import { Plugin } from "@opencode/plugin"
import { readFile } from "node:fs/promises"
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
  type ContextState,
  type FillBucket,
  type FillReading,
  type ModelLike,
  type NudgeBand,
  type SessionMessageLike,
} from "../lib/context_budget.ts"

type ApgContextInput = { project: string; action: string }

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
    ): Promise<{ model?: ModelRefLike | null; parentID?: string | null; location?: { directory?: string } | null } | null | undefined>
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

/** The model catalogue is resolved once per provider/model; only hits are cached so a miss retries. */
const modelInfoCache = new Map<string, ModelLike>()

/** A rough characters-per-token ratio for estimating a pushed nudge's own output cost. */
const NUDGE_CHARS_PER_TOKEN = 4

/** The nudge's cost in tokens, reserved from the outgoing output budget. */
function nudgeTokenEstimate(text: string): number {
  return Math.ceil(text.length / NUDGE_CHARS_PER_TOKEN)
}

/** The two seams the status and policy actions reach, injectable for the side-effect-free int tier. */
export interface ContextDeps {
  resolveWorktree(context: ToolContext, project: string): Promise<string>
  readConfig(worktree: string): Promise<unknown>
}

/** The real seams: the suite's registered-project resolution and the worktree's `apg/config.json`. */
export const CONTEXT_DEPS: ContextDeps = {
  resolveWorktree: resolveProjectWorktree,
  readConfig: readContextSection,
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
    const messages = await surface.session.context({ sessionID: event.sessionID })
    const model = await resolveModel(surface, event.sessionID, messages, event.model, true)
    const measured = measureFill(messages, model.info)
    const fill: FillReading = measured.percent === null ? { used: null, limit: null, percent: null } : measured
    sessionFills.set(event.sessionID, { used: fill.used, limit: fill.limit, percent: fill.percent, state: contextState(fill, policy) })
    if (policy.inert) return
    const previous = sessionBuckets.get(event.sessionID) ?? "fresh"
    const decision = nextBucket(previous, fill, policy)
    sessionBuckets.set(event.sessionID, decision.bucket)
    if (decision.bucket === "fresh") sessionNudgedBand.delete(event.sessionID)
    if (decision.nudge === null || sessionNudgedBand.get(event.sessionID) === decision.nudge) return
    const text = NUDGE_TEXT[decision.nudge]
    event.system.push({ type: "text", text })
    sessionNudgedBand.set(event.sessionID, decision.nudge)
    if (event.options && typeof event.options.maxTokens === "number") {
      event.options.maxTokens = clampMaxTokens(event.options.maxTokens, policy.floorTokens, nudgeTokenEstimate(text))
    }
  } catch {
    // Never throw: a guard fault leaves the session running unguarded.
  }
}

export default Plugin.define({
  id: "apg_context",
  async setup(ctx) {
    const surface = { session: ctx.session, model: ctx.model } as unknown as ContextSurface
    await ctx.session.hook("context", (event) => applyContextHook(surface, event as unknown as ContextHookEvent))
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_context",
        options: { codemode: false },
        description:
          "Context-budget guard. `action=status` resolves the registered `project`, parses its `apg/config.json` `context` policy, measures the caller session's fill (used tokens, the model's context limit and the derived percentage) from opencode's own session messages, and returns `{ used, limit, percent, state, model, since }` as JSON — `state` is `ok`, `over-pause`, `over-hard` or `unknown`, and an unknown reading has null numbers, never zero. `since` is the measurement window's start: the last completed compaction, else the session start. `action=policy` returns the effective context policy as JSON — every resolved pause/hard/re-arm/floor threshold, enforcement, scope, replacement mode and handover cap, plus the inert flag and warnings. `handover` is not implemented yet. Pure read: no graph write, no compaction, no session wait.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            action: { type: "string", description: '"status" measures the fill; "policy" reports the effective context policy; "handover" is not implemented yet.' },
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
            if (action !== "status") {
              return { content: `Error: apg_context action "${action}" is not implemented yet; only "status" and "policy" are available.` }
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
