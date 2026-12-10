import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgBacklogCompleteInput = { project: string; id: string; reason: "merged" | "dropped" }

export default Plugin.define({
  id: "apg_backlog_complete",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_complete",
        options: { codemode: false },
        description:
          "Land one item in `done` on the main checkout's backlog queue, recording exactly one reason (`apg backlog complete <id> --merged|--dropped`): `merged` records `reason: merged`, `dropped` records `reason: dropped`, rewriting only that item's file. Unlike a plain move, `done` here is a REASONED destination — the item cannot be completed without one of the two reasons, and a repeated or unknown id is surfaced verbatim. The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            id: { type: "string", description: "The item id to complete." },
            reason: {
              type: "string",
              enum: ["merged", "dropped"],
              description: 'The completion reason: "merged" (the work landed) or "dropped" (abandoned).',
            },
          },
          required: ["project", "id", "reason"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogCompleteInput
          const { project, id, reason } = input
          if (!project) return { content: "Error: project is required" }
          if (!id) return { content: "Error: id is required" }
          if (!reason) return { content: "Error: reason is required" }
          if (reason !== "merged" && reason !== "dropped")
            return { content: 'Error: reason must be "merged" or "dropped"' }
          const cli = ["backlog", "complete", id, reason === "merged" ? "--merged" : "--dropped"]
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
