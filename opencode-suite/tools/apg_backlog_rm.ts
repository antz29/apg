import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgBacklogRmInput = { project: string; id: string }

export default Plugin.define({
  id: "apg_backlog_rm",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_rm",
        options: { codemode: false },
        description:
          "Remove one item from the main checkout's backlog queue (`apg backlog rm <id>`): deletes the `apg/backlog/<id>.md` item file and drops its index row. An unknown id is refused. The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            id: { type: "string", description: "The item id to remove." },
          },
          required: ["project", "id"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogRmInput
          const { project, id } = input
          if (!project) return { content: "Error: project is required" }
          if (!id) return { content: "Error: id is required" }
          const merged: ToolContext = {
            agent: context.agent,
            sessionID: context.sessionID,
            messageID: context.messageID,
            id: context.id,
            location: ctx.location,
            ancestors: await sessionAncestors(ctx.session, context.sessionID),
          }
          const root = await resolveBacklogRoot(merged, project)
          return { content: await runCli(merged, ["backlog", "rm", id], root) }
        },
      })
    })
  },
})
