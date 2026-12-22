import { Plugin } from "@opencode/plugin"
import { resolveProjectWorktree, runInProject, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgEdgeInput = {
  project: string
  action: string
  kind: string
  from: string
  to: string
  properties?: string[]
  unsetProperties?: string[]
  durable?: boolean
}

export default Plugin.define({
  id: "apg_edge",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_edge",
        options: { codemode: false },
        description:
          "Durable node-file edge mutations (`apg edge add|update|rm <kind> <from> <to> [--property k=v]*`). Database access goes through the worktree's live session: one long-lived `apg session serve --worktree <path>` process, lazily started by the first request, holding one `apg/.trans/db.lbug` connection that dispatches every client's requests in order and closing after its idle timeout (default 300 s; the next request lazily starts a fresh session). A mutation sends the validated change to the live session as one `write` request: the session applies it to its held connection at once (immediately queryable) and queues its durable step — writing BOTH endpoint files (the out half in the source's file, the matching in half in the target's), making exactly one git commit and refreshing the Scan row — behind earlier pending writes, in apply order. Without `durable` the tool returns once the change is applied, before that step runs; nothing reaches apg/layers/** or git until the durable step does. With `durable: true` it forwards `--durable` and returns only after this edge write's own durable step completes. Kinds (SPEC §4): requires, contains, driven-by, reads, writes, calls, publishes, subscribes, realises, is-role, uses, represents, implemented-by, details. Endpoints are authored FQNs (`<layer>.<type>.<name>`) or, for implemented-by/details targets, code FQNs validated against the scanned graph (a planned code FQN is pending; a vanished one is drift and refused). Both endpoints must already exist. `add` refuses an identical `(kind,from,to)` already on the source (no implicit upsert); `update` is properties-only (kind/from/to are identity: it MERGEs `--property` and applies `--unset-property` (an absent key is refused), rewriting both halves to the same map) and refuses an absent edge; `rm` removes the edge from both endpoint files.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            action: { type: "string", description: '"add", "update", or "rm" (required).' },
            kind: {
              type: "string",
              description:
                "Edge kind: requires, contains, driven-by, reads, writes, calls, publishes, subscribes, realises, is-role, uses, represents, implemented-by, details (required).",
            },
            from: { type: "string", description: "Source FQN (required)." },
            to: {
              type: "string",
              description: "Target FQN — an authored FQN or, for implemented-by/details, a code FQN (required).",
            },
            properties: {
              type: "array",
              items: { type: "string" },
              description:
                "For add/update: `k=v` edge properties (repeatable), e.g. a coupling flavor on calls/publishes/subscribes. On update these MERGE (only the passed keys change on both halves).",
            },
            unsetProperties: {
              type: "array",
              items: { type: "string" },
              description:
                "For update: property keys to delete explicitly (repeatable). Omitting this never drops a key.",
            },
            durable: {
              type: "boolean",
              description:
                "When true, forward --durable to `apg edge`: the write returns only after its own durable step completes (both endpoint files written, one commit, Scan row refreshed). Default false.",
            },
          },
          required: ["project", "action", "kind", "from", "to"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgEdgeInput
          const merged: ToolContext = {
            agent: context.agent,
            sessionID: context.sessionID,
            messageID: context.messageID,
            id: context.id,
            location: ctx.location,
            ancestors: await sessionAncestors(ctx.session, context.sessionID),
          }
          merged.projectName = input.project
          merged.worktree = await resolveProjectWorktree(merged, input.project)
          const { action, kind, from, to } = input
          if (!action || !kind || !from || !to) return { content: "Error: action, kind, from, and to are required" }
          if (action !== "add" && action !== "update" && action !== "rm") {
            return { content: 'Error: action must be "add", "update", or "rm"' }
          }
          const cli = ["edge", action, kind, from, to]
          if (action === "add" || action === "update") {
            for (const p of input.properties ?? []) cli.push("--property", p)
          }
          if (action === "update") {
            for (const u of input.unsetProperties ?? []) cli.push("--unset-property", u)
          }
          if (input.durable) cli.push("--durable")
          return { content: await runInProject(merged, cli) }
        },
      })
    })
  },
})
