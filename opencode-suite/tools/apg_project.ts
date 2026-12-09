import { Plugin } from "@opencode/plugin"
import { mainCheckoutRoot, resolveProjectWorktree, runCli, runInProject, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgProjectInput = { project: string; action: "start" | "verify" | "merge" | "sync" | "claim"; claim?: string }

/** The `apg project start` argv: the positional name first, then the optional
 *  backlog-item `--claim <item-id>` pair (`apg project start <name> [--claim
 *  <item-id>]`). Pure, so the suite test asserts it without spawning. */
export function startArgv(project: string, claim?: string): string[] {
  return claim ? ["project", "start", project, "--claim", claim] : ["project", "start", project]
}

export default Plugin.define({
  id: "apg_project",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_project",
        options: { codemode: false },
        description:
          "Project lifecycle. Every action takes the required registered `project` name (as recorded by `apg project start` / `apg init`) and there is no `directory` or other path selector — the tool resolves the name to that project's worktree and runs there. `start <project>` — run from the MAIN checkout: creates the project worktree at <main>/apg/.worktrees/<project>, a branch off the repo's default branch, and seeds the branch DB by copying the main checkout's current scan (run `apg scan` on main first — start refuses a stale or missing scan); an optional `claim` argument claims a backlog item by forwarding `apg project start <name> --claim <item-id>`, moving that item to `doing` (the item id is the project name, so no separate link is stored). The binary prints the worktree path, and suite tools run with that worktree as cwd — so sessions operate with cwd inside it. `verify <project>` — the pre-merge coherence gate (`apg plan verify`): every planned node realized, all feedback resolved, derived solution coverage holds; read-only. `merge <project>` — run from the MAIN checkout: verify gate → merge the project branch → rebuild main's graph (guarded: it must be fresh for the merged HEAD and keep every Language root the branch carried). `sync <project>` — run from the MAIN checkout: brings a behind project branch current by rebasing it onto the repo's default branch inside its worktree, then re-scans and re-verifies the branch graph; a branch already current is a no-op, and a conflicted rebase is aborted with a named refusal that leaves the default branch, the project branch and its worktree unchanged (retryable). `claim <project>` — the separate project-row ownership action, distinct from `start`'s backlog-item `--claim <item-id>`: take ownership of an ownerless registered project (e.g. one recorded by `apg project reconstruct`), replacing the single owner with the calling session, reporting the previous owner, and refusing `main` and an unregistered name. Main is never a mutation place.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            action: { type: "string", description: '"start", "verify", "merge", "sync", or "claim" (required).' },
            claim: {
              type: "string",
              description: "Optional backlog item id to claim for a `start` (forwarded as `--claim <item-id>`); ignored by the other actions.",
            },
          },
          required: ["project", "action"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgProjectInput
          const merged: ToolContext = {
            agent: context.agent,
            sessionID: context.sessionID,
            messageID: context.messageID,
            id: context.id,
            location: ctx.location,
            ancestors: await sessionAncestors(ctx.session, context.sessionID),
          }
          const { action, project } = input
          if (!action || !project) return { content: "Error: action and project are required" }
          // verify/claim act on the project's own row: resolve it to its worktree
          // and run there with the caller's project environment set.
          if (action === "verify" || action === "claim") {
            merged.projectName = project
            merged.worktree = await resolveProjectWorktree(merged, project)
            const cli = action === "verify" ? ["plan", "verify", project] : ["project", "claim", project]
            return { content: await runInProject(merged, cli) }
          }
          // start/merge/sync are main-checkout operations and need no registry row
          // (start creates it): run from the main root, never the caller's cwd.
          if (action === "start" || action === "merge" || action === "sync") {
            const main = await mainCheckoutRoot(merged)
            if (!main) {
              return {
                content:
                  "Error: no main checkout root resolved from the caller's context. Run `apg init` in the main checkout, then `apg project start <project>` from there.",
              }
            }
            const cli = action === "start" ? startArgv(project, input.claim) : ["project", action, project]
            return { content: await runCli(merged, cli, main.root) }
          }
          return { content: 'Error: action must be "start", "verify", "merge", "sync", or "claim"' }
        },
      })
    })
  },
})
