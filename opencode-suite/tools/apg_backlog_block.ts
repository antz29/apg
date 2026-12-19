import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgBacklogBlockInput = { project: string; id: string; reason?: string }

export default Plugin.define({
  id: "apg_backlog_block",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_block",
        options: { codemode: false },
        description:
          "Mark one `doing` item blocked on the main checkout's backlog queue (`apg backlog block <id> [--reason <text>]`): the item keeps its `doing` state, claim, stored bucket and worktree, and records the explicit `reason` text when given, or the dependency-blocked marker when it has an unfinished `depends-on`. An item not in `doing` and a `doing` item with neither a `reason` nor an unfinished dependency is refused verbatim. The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            id: { type: "string", description: "The item id to mark blocked." },
            reason: {
              type: "string",
              description: "Optional explicit blocked reason text (omit to record the dependency-blocked marker when the item has an unfinished dependency).",
            },
          },
          required: ["project", "id"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogBlockInput
          const { project, id } = input
          if (!project) return { content: "Error: project is required" }
          if (!id) return { content: "Error: id is required" }
          const cli = ["backlog", "block", id]
          if (input.reason !== undefined) cli.push("--reason", input.reason)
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
