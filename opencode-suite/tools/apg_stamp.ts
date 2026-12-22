import { Plugin } from "@opencode/plugin"
import { resolveProjectWorktree, runInProject, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgStampInput = { project: string; name: string; durable?: boolean }

export default Plugin.define({
  id: "apg_stamp",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_stamp",
        options: { codemode: false },
        description:
          "Issue a signed stamp of a named relevant set (`apg plan stamp <project> <name>`): the binary derives the sha and records the calling agent as the signer, with attribution from the calling agent's session boundary. With `durable: true` it forwards `--durable` and waits behind every earlier pending write's durable step before replying; default false.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            name: {
              type: "string",
              description: "The stamp name, `<kind>:<scope>` — e.g. `review:requirements`, `lint:domain`, `review:plan-phase-1` (required).",
            },
            durable: {
              type: "boolean",
              description:
                "When true, forward --durable to `apg plan`: the stamp waits behind every earlier pending write's durable step before replying (a durable session barrier). Default false.",
            },
          },
          required: ["project", "name"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgStampInput
          const merged: ToolContext = {
            agent: context.agent,
            sessionID: context.sessionID,
            messageID: context.messageID,
            id: context.id,
            location: ctx.location,
            ancestors: await sessionAncestors(ctx.session, context.sessionID),
          }
          merged.projectName = input.project
          merged.worktree = await resolveProjectWorktree(merged, input.project)
          const { project, name } = input
          if (!project || !name) return { content: "Error: project and name are required" }
          const cli = ["plan", "stamp", project, name]
          if (input.durable) cli.push("--durable")
          return { content: await runInProject(merged, cli) }
        },
      })
    })
  },
})
