import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgBacklogUpdateInput = {
  project: string
  id: string
  body?: string
  kind?: string
  state?: string
  rank?: number
  dependsOn?: string[]
}

export default Plugin.define({
  id: "apg_backlog_update",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_update",
        options: { codemode: false },
        description:
          "Edit an existing item in the main checkout's backlog queue in place (`apg backlog update <id>`). Forward only the fields to change: `body` replaces the item text, `kind` resets its type definition — a stem under the tracked `apg/types/` directory (the CLI refuses a kind with no definition), `state` re-buckets it (later/next/now/doing/done), `rank` sets its explicit ordinal, and `dependsOn` replaces its dependency list (an empty array clears the list; omitting it leaves the list unchanged — the CLI refuses a self-edge or a cycle). An unknown id, or any other CLI refusal, is surfaced verbatim. The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            id: { type: "string", description: "The item id being edited (the `apg/backlog/<id>.md` file name)." },
            body: { type: "string", description: "New item body text (omit to leave the body unchanged)." },
            kind: { type: "string", description: "New kind — a stem naming a definition under the tracked `apg/types/` directory (omit to leave unchanged; the CLI refuses an undefined stem)." },
            state: { type: "string", description: 'New bucket: "later", "next", "now", "doing", or "done" (omit to leave unchanged).' },
            rank: { type: "number", description: "New explicit rank / queue ordinal (omit to leave unchanged)." },
            dependsOn: {
              type: "array",
              items: { type: "string" },
              description: "Item ids the item now depends on — replaces the whole list; an empty array clears it, and omitting leaves it unchanged. The CLI refuses a self-edge or a cycle.",
            },
          },
          required: ["project", "id"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogUpdateInput
          const { project, id } = input
          if (!project) return { content: "Error: project is required" }
          if (!id) return { content: "Error: id is required" }
          const cli = ["backlog", "update", id]
          if (input.body !== undefined) cli.push("--body", input.body)
          if (input.kind !== undefined) cli.push("--kind", input.kind)
          if (input.state !== undefined) cli.push("--state", input.state)
          if (input.rank !== undefined) cli.push("--rank", String(input.rank))
          if (input.dependsOn !== undefined) {
            if (input.dependsOn.length === 0) cli.push("--no-depends-on")
            else for (const dep of input.dependsOn) cli.push("--depends-on", dep)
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
          return { content: await runCli(merged, cli, root) }
        },
      })
    })
  },
})
