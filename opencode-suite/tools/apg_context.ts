import { Plugin } from "@opencode/plugin"
import { readFile } from "node:fs/promises"
import path from "node:path"

import { resolveProjectWorktree, type ToolContext } from "../lib/apg.ts"
import {
  contextState,
  measureFill,
  parseContextPolicy,
  type ContextState,
  type FillReading,
  type ModelLike,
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

/** The plugin surface the tool closes over at `setup(ctx)`. */
export interface ContextSurface {
  session: {
    context(input: { sessionID: string }): Promise<readonly MessageLike[]>
    get(input: { sessionID: string }): Promise<{ model?: ModelRefLike | null } | null | undefined>
  }
  model: {
    list(input?: unknown): Promise<{ data?: readonly ModelLike[] }>
  }
}

/** The two seams the status action reaches, injectable for the side-effect-free int tier. */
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

export default Plugin.define({
  id: "apg_context",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_context",
        options: { codemode: false },
        description:
          "Context-budget status. `action=status` resolves the registered `project`, parses its `apg/config.json` `context` policy, measures the caller session's fill (used tokens, the model's context limit and the derived percentage) from opencode's own session messages, and returns `{ used, limit, percent, state, model, since }` as JSON — `state` is `ok`, `over-pause`, `over-hard` or `unknown`, and an unknown reading has null numbers, never zero. `since` is the measurement window's start: the last completed compaction, else the session start. `handover` and `policy` are not implemented yet. Pure read: no graph write, no compaction, no session wait.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            action: { type: "string", description: '"status" (required); "handover" and "policy" are not implemented yet.' },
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
            if (action !== "status") {
              return { content: `Error: apg_context action "${action}" is not implemented yet; only "status" is available.` }
            }
            const merged: ToolContext = {
              agent: context.agent,
              sessionID: context.sessionID,
              messageID: context.messageID,
              id: context.id,
              location: ctx.location,
            }
            const surface = { session: ctx.session, model: ctx.model } as unknown as ContextSurface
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
 * The session's model info: the session's selection first, else the newest
 * assistant step's model reference. A missing reference or an unavailable
 * model catalogue leaves `info` null so the fill is `unknown`, never zero.
 */
async function resolveModel(
  surface: ContextSurface,
  sessionID: string,
  messages: readonly MessageLike[],
): Promise<{ info: ModelLike | null; label: string | null }> {
  const ref = await sessionModelRef(surface, sessionID, messages)
  if (!ref?.id || !ref.providerID) return { info: null, label: null }
  let info: ModelLike | null = null
  try {
    const listed = await surface.model.list()
    info = (listed.data ?? []).find((model) => model.id === ref.id && model.providerID === ref.providerID) ?? null
  } catch {
    info = null
  }
  return { info, label: `${ref.providerID}/${ref.id}` }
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
