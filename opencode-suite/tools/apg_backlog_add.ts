import { Plugin } from "@opencode/plugin"
import { resolveBacklogRoot, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgBacklogAddInput = { project: string; id: string; kind: string; body: string; state?: string; rank?: number; dependsOn?: string[] }

export default Plugin.define({
  id: "apg_backlog_add",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_backlog_add",
        options: { codemode: false },
        description:
          "Add one item to the main checkout's backlog queue (`apg backlog add <id> --kind <stem> --body <text>`). Writes a new `apg/backlog/<id>.md` item file and re-derives the disposable index; a repeated id is refused (there is no implicit upsert). `kind` is required and names the item's type definition — a stem under the tracked `apg/types/` directory (e.g. `feature`) — and the CLI refuses a kind with no definition. `state` is the destination bucket (later/next/now/doing/done; defaults to `later`), and `rank` is an optional explicit ordinal (appended past the bucket's last item when omitted). The queue lives only on the MAIN checkout, so the tool resolves the registered project to its worktree, derives the main checkout root, and runs there. `dependsOn` optionally names the item ids the new item depends on, and the CLI refuses a self-edge or a cycle.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            id: { type: "string", description: "The item id — the `apg/backlog/<id>.md` file name (a single, traversal-free stem)." },
            kind: { type: "string", description: "The item's kind — a stem naming a definition under the tracked `apg/types/` directory (required; the CLI refuses a stem with no definition)." },
            body: { type: "string", description: "The item body text." },
            state: { type: "string", description: 'The destination bucket: "later" (default), "next", "now", "doing", or "done".' },
            rank: { type: "number", description: "Optional explicit rank (the one queue ordinal); appended past the bucket's last item when omitted." },
            dependsOn: {
              type: "array",
              items: { type: "string" },
              description: "Item ids the new item depends on; the CLI refuses a self-edge or a cycle.",
            },
          },
          required: ["project", "id", "kind", "body"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgBacklogAddInput
          const { project, id, kind, body } = input
          if (!project) return { content: "Error: project is required" }
          if (!id) return { content: "Error: id is required" }
          if (!kind) return { content: "Error: kind is required" }
          if (body === undefined || body === null) return { content: "Error: body is required" }
          const cli = ["backlog", "add", id, "--kind", kind, "--body", body]
          if (input.state) cli.push("--state", input.state)
          if (input.rank !== undefined) cli.push("--rank", String(input.rank))
          if (input.dependsOn) for (const dep of input.dependsOn) cli.push("--depends-on", dep)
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
