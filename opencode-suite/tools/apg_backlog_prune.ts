import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

export type ApgBacklogPruneInput = {
  project: string
  ids?: string[]
  keepDone?: number
  reason?: "merged" | "dropped"
  yes?: boolean
}

export default Plugin.define({
  id: "apg_backlog_prune",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_prune",
        options: { codemode: false },
        description:
          "Retire `done` items from the main checkout's backlog queue (`apg backlog prune <id>… | --keep-done <n> | --reason merged|dropped [--yes]`). The selectors are mutually exclusive: explicit `done` ids, `keepDone` (keep the first N `done` items in queue order and select the rest), or `reason` (`merged` or `dropped`). It is a DRY RUN by default — without `yes` it reports each `would archive`/`would delete` item, the item count, and every dependent `depends-on` rewrite, touching no file and no index. With `yes` it applies the selection: durable mode archives each item to `apg/backlog/archive/<id>.md` as one staged index rename, local mode deletes the item file, each pruned id is stripped from every remaining dependent's `depends-on`, and nothing is committed. The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there.",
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
              description: "Explicit `done` item ids to prune (mutually exclusive with `keepDone` and `reason`).",
            },
            keepDone: {
              type: "number",
              description: "Keep the first N `done` items in queue order and prune the rest (mutually exclusive with `ids` and `reason`).",
            },
            reason: {
              type: "string",
              enum: ["merged", "dropped"],
              description: "Prune every `done` item completed with this reason (mutually exclusive with `ids` and `keepDone`).",
            },
            yes: {
              type: "boolean",
              description: "Apply the prune instead of the default dry run.",
            },
          },
          required: ["project"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogPruneInput
          const { project } = input
          if (!project) return { content: "Error: project is required" }
          const cli = ["backlog", "prune", ...(input.ids ?? [])]
          if (input.keepDone !== undefined) cli.push("--keep-done", String(input.keepDone))
          if (input.reason !== undefined) cli.push("--reason", input.reason)
          if (input.yes) cli.push("--yes")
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
