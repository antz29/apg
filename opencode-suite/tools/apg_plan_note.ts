import { Plugin } from "@opencode/plugin"
import { resolveProjectWorktree, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgPlanNoteInput = { project: string; task: string; body: string }

export default Plugin.define({
  id: "apg_plan_note",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_plan_note",
        options: { codemode: false },
        description:
          "Refuse a plan note by name: `apg_plan_note` returns a local refusal and spawns no CLI, because plan notes are banned — the split plan store has no note home, so no note verb is persisted anywhere, and the ban is enforced by this refusal rather than by convention. A deviation, decision, concern or commit hash belongs in the returned report to the coordinator, not in the plan.",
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
            body: { type: "string", description: "The note body (required)." },
          },
          required: ["project", "task", "body"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgPlanNoteInput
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
          const { project, task, body } = input
          if (!project || !task || !body) return { content: "Error: project, task, and body are required" }
          return {
            content: `Error: apg_plan_note refuses locally and spawns no CLI: plan notes are banned for ${project} — the split plan store has no note home, so nothing is persisted. Record the deviation, decision, concern or commit hash in the returned report to the coordinator, not in the plan.`,
          }
        },
      })
    })
  },
})
