import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

export type ApgBacklogArchiveInput = { project: string; ids: string[] }

export default Plugin.define({
  id: "apg_backlog_archive",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_archive",
        options: { codemode: false },
        description:
          "Archive one or more `done` items out of the main checkout's backlog queue (`apg backlog archive <id>…`): each named completed (done) item moves to `apg/backlog/archive/<id>.md` with its content unchanged, staged as one rename in the git index (nothing is committed). Durable mode only — a local-mode checkout refuses, naming the local mode, and creates no archive file; an id naming no `done` item, or whose archive file already exists, is refused verbatim before any file is touched. The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            ids: {
              type: "array",
              items: { type: "string" },
              description: "The `done` item ids to archive (each the `apg/backlog/<id>.md` file name).",
            },
          },
          required: ["project", "ids"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogArchiveInput
          const { project, ids } = input
          if (!project) return { content: "Error: project is required" }
          if (!ids || ids.length === 0) return { content: "Error: ids is required" }
          const cli = ["backlog", "archive", ...ids]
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
