import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgBacklogUnblockInput = { project: string; id: string }

export default Plugin.define({
  id: "apg_backlog_unblock",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_unblock",
        options: { codemode: false },
        description:
          "Return one `doing.blocked` item to `doing.active` on the main checkout's backlog queue (`apg backlog unblock <id>`): it refuses while another item is `doing.active` or any `depends-on` item is unfinished, naming the active blocker or the unfinished dependency ids, and refuses an item that is not `doing.blocked`. On success it sets `substate: active` and clears the blocked record without entering or leaving `doing`, rewriting only that item's file. The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            id: { type: "string", description: "The item id to unblock (return to doing.active)." },
          },
          required: ["project", "id"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogUnblockInput
          const { project, id } = input
          if (!project) return { content: "Error: project is required" }
          if (!id) return { content: "Error: id is required" }
          const cli = ["backlog", "unblock", id]
          const merged: ToolContext = {
            agent: context.agent,
            sessionID: context.sessionID,
            messageID: context.messageID,
            id: context.id,
            location: ctx.location,
            ancestors: await sessionAncestors(ctx.session, context.sessionID),
          }
          const root = await resolveBacklogRoot(merged, project)
          return { content: await runCli(merged, cli, root) }
        },
      })
    })
  },
})
