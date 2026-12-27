import { Plugin } from "@opencode/plugin"
import { apgBinary, resolveProjectWorktree, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgScanInput = {
  project: string
  force?: boolean
  durable?: boolean
}

export default Plugin.define({
  id: "apg_scan",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_scan",
        options: { codemode: false },
        description:
          "Rebuild the registered project's LadybugDB graph database (its worktree's apg/.trans/db.lbug, derived from the durable apg/layers/** node files and the scanned code) by running the apg scanner + ingestor pipeline in that worktree; the scan also writes apg/.trans/apg-frontend.log. Run this when source files have changed and the graph is stale. Pass `force` for a from-scratch rebuild: it discards the derived database and re-runs the present-file languages' frontends instead of reusing the shared fact store, leaving apg/layers and source files untouched.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree and scans there.",
            },
            force: {
              type: "boolean",
              description:
                "Force a from-scratch rebuild: discard apg/.trans/db.lbug (with its .wal/.shm sidecars), and re-run the present-file languages' frontends rather than reusing the shared fact store. apg/layers and source files are left untouched.",
            },
            durable: {
              type: "boolean",
              description:
                "When true, forward --durable to `apg scan`: the scan waits behind every earlier pending write's durable step before replying and performs no write step of its own. Default false.",
            },
          },
          required: ["project"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgScanInput
          const merged: ToolContext = {
            agent: context.agent,
            sessionID: context.sessionID,
            messageID: context.messageID,
            id: context.id,
            location: ctx.location,
            ancestors: await sessionAncestors(ctx.session, context.sessionID),
          }
          merged.projectName = input.project
          const worktree = await resolveProjectWorktree(merged, input.project)
          merged.worktree = worktree

          const spawnArgs: string[] = [apgBinary(), "scan", worktree]

          if (input.force) {
            spawnArgs.push("--force")
          }
          if (input.durable) {
            spawnArgs.push("--durable")
          }

          const proc = Bun.spawn(spawnArgs, {
            stdout: "pipe",
            stderr: "pipe",
            cwd: worktree,
          })
          const [output, stderr] = await Promise.all([
            new Response(proc.stdout).text(),
            new Response(proc.stderr).text(),
          ])
          const exitCode = await proc.exited

          if (exitCode !== 0) {
            return { content: `Scan failed (exit code ${exitCode}):\n${stderr.slice(-4000)}\n${output.slice(-2000)}` }
          }

          // stderr carries progress lines and the graph/cleanup counts. Surface the
          // summary lines only, not the per-file progress noise.
          const summary = stderr
            .split("\n")
            .map((l) => l.replace(/\r/g, "").trim())
            .filter((l) => /^(graph:|cleanup:|WARNING:|Skipped|Project:|Language:|\[load\])/.test(l))
            .join("\n")
          return { content: summary || "Scan completed successfully." }
        },
      })
    })
  },
})
