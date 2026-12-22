import { Plugin } from "@opencode/plugin"
import { resolveProjectWorktree, runInProject, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgPlanStartInput = { project: string; task: string; durable?: boolean }

export default Plugin.define({
  id: "apg_plan_start",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_plan_start",
        options: { codemode: false },
        description:
          "Mark a plan task started: `apg plan task status <project> <task-fqn> started`. Moves a `planned` task to `started`; every other source status is refused. Run `apg_plan_done` when the work is complete. With `durable: true` it forwards `--durable` and waits behind every earlier pending write's durable step before replying; default false.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            task: {
              type: "string",
              description:
                "Task FQN or short id, e.g. <project>/plan.phase-01.task-1 or plan.phase-01.task-1 (required).",
            },
            durable: {
              type: "boolean",
              description:
                "When true, forward --durable to `apg plan`: the mutation waits behind every earlier pending write's durable step before replying (a durable session barrier). Default false.",
            },
          },
          required: ["project", "task"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgPlanStartInput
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
          const { project, task } = input
          if (!project || !task) return { content: "Error: project and task are required" }
          const fqn = task.includes("/") ? task : `${project}/${task}`
          const cli = ["plan", "task", "status", project, fqn, "started"]
          if (input.durable) cli.push("--durable")
          return { content: await runInProject(merged, cli) }
        },
      })
    })
  },
})
