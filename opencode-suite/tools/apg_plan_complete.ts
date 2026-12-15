import { Plugin } from "@opencode/plugin"
import { resolveProjectWorktree, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgPlanCompleteInput = { project: string; phaseNumber: string }

export default Plugin.define({
  id: "apg_plan_complete",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_plan_complete",
        options: { codemode: false },
        description:
          "Refuse phase completion: this tool id asserts nothing — `execute` returns a local refusal and spawns no CLI. Phase completion is derived and latched from every task `done` or `cancelled`, a valid `review:implementation-phase-<n>` stamp and zero open Feedback, and is reported by the `apg_plan_phases` tool and the verify gate (`apg plan verify`). The milestone concept is retired: report the derived verdict, do not assert it. Nothing is materialized and the plan is not retired: the plan survives until the verify gate and the merge act (`apg project merge` from the main checkout).",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            phaseNumber: { type: "string", description: "The phase number to complete (required)." },
          },
          required: ["project", "phaseNumber"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgPlanCompleteInput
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
          const { project, phaseNumber } = input
          if (!project || !phaseNumber) return { content: "Error: project and phaseNumber are required" }
          return {
            content: `Error: phase completion is derived and latched from every task done or cancelled, the review:implementation-phase-${phaseNumber} stamp and zero open Feedback for ${project}; this tool asserts nothing — apg_plan_phases and the verify gate report the verdict.`,
          }
        },
      })
    })
  },
})
