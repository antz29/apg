import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgBacklogInput = { project: string; view?: "board" | "list" }

export default Plugin.define({
  id: "apg_backlog",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog",
        options: { codemode: false },
        description:
          "Read the main checkout's backlog queue (`apg backlog board` / `apg backlog list`). The queue is ONE main-checkout store at `apg/backlog/` — never a project worktree — so the tool resolves the registered project to its worktree, derives the main checkout root, and runs the read there. `view: \"board\"` (default) prints the five-bucket board (later/next/now/doing/done), each bucket in queue order; `view: \"list\"` prints one tab-separated row per item under the seven-column header (id, kind, state, blocked, reason, body, depends-on — the last the item's full depends-on id list). `add`/`move`/`update`/`rm`/`promote`/`complete` are separate tools.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            view: {
              type: "string",
              description: '"board" (default) for the five-bucket board, or "list" for the flat item rows.',
            },
          },
          required: ["project"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogInput
          const { project } = input
          if (!project) return { content: "Error: project is required" }
          const view = input.view ?? "board"
          if (view !== "board" && view !== "list") {
            return { content: 'Error: view must be "board" or "list"' }
          }
          const merged: ToolContext = {
            agent: context.agent,
            sessionID: context.sessionID,
            messageID: context.messageID,
            id: context.id,
            location: ctx.location,
            ancestors: await sessionAncestors(ctx.session, context.sessionID),
          }
          const root = await resolveBacklogRoot(merged, project)
          return { content: await runCli(merged, ["backlog", view], root) }
        },
      })
    })
  },
})
