import { Plugin } from "@opencode/plugin"
import { mainCheckoutRoot, resolveProjectWorktree, runCli, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgUpgradeInput = { project: string }

/** The follow-up agents `apg upgrade` advises on stdout: it prints stable
 *  `advice: agent-builder` on any version crossing, plus
 *  `advice: migration-agent` when at least one `### Migration` section was
 *  sliced. Pure, so the suite test asserts the mapping without spawning. */
export function parseUpgradeAdvice(stdout: string): { agentBuilder: boolean; migrationAgent: boolean } {
  const advice = stdout
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.startsWith("advice: "))
  return {
    agentBuilder: advice.includes("advice: agent-builder"),
    migrationAgent: advice.includes("advice: migration-agent"),
  }
}

export default Plugin.define({
  id: "apg_upgrade",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_upgrade",
        options: { codemode: false },
        description:
          "Advance an existing layout to the installed binary's version. Takes the required registered `project` name (as recorded by `apg project start` / `apg init`) and runs `apg upgrade` from the MAIN checkout it belongs to — never a project worktree. The binary refuses an absent/malformed/newer layout before writing, and a same-version layout is a no-op; an older layout is healed and committed on the main checkout as one commit. On a version crossing it prints stable machine-readable follow-up advice, which this tool returns: `agent-builder` always, plus `migration-agent` when at least one `### Migration` section was sliced. Dispatch the named agents; the tool dispatches nothing itself.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description:
                "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves its main checkout and runs `apg upgrade` there.",
            },
          },
          required: ["project"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgUpgradeInput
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
          // `apg upgrade` is a main-checkout operation: run from the main root
          // the registered project's worktree belongs to, never the worktree.
          const main = await mainCheckoutRoot(merged)
          if (!main) {
            return {
              content:
                "Error: no main checkout root resolved from the registered project. Run `apg init` in the main checkout, then retry.",
            }
          }
          const output = await runCli(merged, ["upgrade"], main.root)
          const advice = parseUpgradeAdvice(output)
          const follow = [
            advice.agentBuilder ? "agent-builder" : null,
            advice.migrationAgent ? "migration-agent" : null,
          ].filter((agent): agent is string => agent !== null)
          if (follow.length === 0) {
            return { content: output || "apg upgrade: no follow-up advice (same-version no-op or no version crossing)." }
          }
          return { content: `apg upgrade advises: ${follow.join(", ")}` }
        },
      })
    })
  },
})
