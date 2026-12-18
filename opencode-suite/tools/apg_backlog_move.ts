import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgBacklogMoveInput = { project: string; id: string; state: string; before?: string; after?: string }

export default Plugin.define({
  id: "apg_backlog_move",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_move",
        options: { codemode: false },
        description:
          "Move one item to a destination bucket and position in the main checkout's backlog queue (`apg backlog move <id> <state>`). Moving an item out of `done` is refused, because `done` is terminal (keep it finished or add a new item). The sparse rank slots the item between the destination bucket's neighbours without renumbering them, so only the moved item's file is rewritten. `before`/`after` name a neighbour id in the destination bucket; with neither, the item is appended past the bucket's last item. The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            id: { type: "string", description: "The item id to move." },
            state: { type: "string", description: 'The destination bucket: "later", "next", "now", "doing", or "done".' },
            before: { type: "string", description: "Optional id of the destination-bucket neighbour to slot the move BEFORE." },
            after: { type: "string", description: "Optional id of the destination-bucket neighbour to slot the move AFTER." },
          },
          required: ["project", "id", "state"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogMoveInput
          const { project, id, state } = input
          if (!project) return { content: "Error: project is required" }
          if (!id) return { content: "Error: id is required" }
          if (!state) return { content: "Error: state is required" }
          const cli = ["backlog", "move", id, state]
          if (input.before) cli.push("--before", input.before)
          if (input.after) cli.push("--after", input.after)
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
