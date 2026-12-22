import { Plugin } from "@opencode/plugin"
import { mainCheckoutRoot, resolveProjectWorktree, runCli, runInProject, sessionAncestors, type ToolContext } from "../lib/apg.ts"

type ApgProjectInput = { project: string; action: "start" | "verify" | "merge" | "sync" | "claim" | "data"; durable?: boolean }

/** The `apg project start` argv: the positional name alone. The name is BOTH
 *  the project name and the backlog item id it claims (`apg project start
 *  <name>`), so there is no separate claim input. Pure, so the suite test
 *  asserts it without spawning. */
export function startArgv(project: string): string[] {
  return ["project", "start", project]
}

/** Parse the `apg project data <project>` read: the exact TSV header `project`,
 *  `stage_number`, `stage_name` and one data row. Empty stage cells mean the
 *  worktree carries no change-set data (`stageNumber` and `stageName` are
 *  null, never a fabricated default); a row whose trailing empty cells were
 *  trimmed is read the same way. A wrong header, a row count other than one,
 *  an extra column, a non-1..6 stage number, or only one of the two stage cells
 *  throws a named Error. Pure, so the suite test pins it without spawning. */
export function parseProjectData(stdout: string): {
  project: string
  stageNumber: number | null
  stageName: string | null
} {
  const header = "project\tstage_number\tstage_name"
  const lines = stdout.replace(/\r\n?/g, "\n").split("\n")
  while (lines.length > 0 && lines[lines.length - 1] === "") lines.pop()
  if (lines[0] !== header)
    throw new Error(`project data header \`${lines[0] ?? ""}\` does not match \`${header}\``)
  if (lines.length !== 2)
    throw new Error(`project data expected one data row after the header, got ${lines.length - 1}`)
  const cells = lines[1].split("\t")
  if (cells.length > 3)
    throw new Error(`project data row has ${cells.length} columns, expected 3`)
  const [project, numberCell = "", nameCell = ""] = cells
  if (!project) throw new Error("project data row carries no project name")
  if (numberCell === "" && nameCell === "") return { project, stageNumber: null, stageName: null }
  if (numberCell === "" || nameCell === "")
    throw new Error(
      `project data stage cells must both be present or both empty (number \`${numberCell}\`, name \`${nameCell}\`)`,
    )
  if (!/^[1-6]$/.test(numberCell))
    throw new Error(`project data stage_number \`${numberCell}\` is not a stage number 1..6`)
  return { project, stageNumber: Number(numberCell), stageName: nameCell }
}

export default Plugin.define({
  id: "apg_project",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_project",
        options: { codemode: false },
        description:
          "Project lifecycle. Every action takes the required registered `project` name (as recorded by `apg project start` / `apg init`) and there is no `directory` or other path selector — the tool resolves the name to that project's worktree and runs there. `start <project>` — run from the MAIN checkout: creates the project worktree at <main>/apg/.worktrees/<project>, a branch off the repo's default branch, and seeds the branch DB by copying the main checkout's current scan (run `apg scan` on main first — start refuses a stale or missing scan); the positional name is BOTH the project name and the backlog item id, so start claims that item (`apg project start <name>`), moving it to `doing` before the worktree is cut (the claim is committed on the default branch first). The binary prints the worktree path, and suite tools run with that worktree as cwd — so sessions operate with cwd inside it. `verify <project>` — the pre-merge coherence gate (`apg plan verify`): every planned node realized, all feedback resolved, derived solution coverage holds; read-only. `merge <project>` — run from the MAIN checkout: verify gate → merge the project branch → rebuild main's graph (guarded: it must be fresh for the merged HEAD and keep every Language root the branch carried). `sync <project>` — run from the MAIN checkout: brings a behind project branch current by rebasing it onto the repo's default branch inside its worktree, then re-scans and re-verifies the branch graph; a branch already current is a no-op, and a conflicted rebase is aborted with a named refusal that leaves the default branch, the project branch and its worktree unchanged (retryable). `claim <project>` — the separate project-row ownership action: take ownership of an ownerless registered project (e.g. one recorded by `apg project reconstruct`), replacing the single owner with the calling session, reporting the previous owner, and refusing `main` and an unregistered name. `data <project>` — read the worktree's derived staged-flow stage (`apg project data <project>`): the fixed TSV header `project`, `stage_number`, `stage_name` plus one data row, returned parsed as `{ project, stageNumber, stageName }` with both stage fields null where the worktree carries no change-set data (never a fabricated default). Main is never a mutation place. With `durable: true` it forwards `--durable` and waits behind every earlier pending write's durable step before replying; default false.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            action: { type: "string", description: '"start", "verify", "merge", "sync", "claim", or "data" (required).' },
            durable: {
              type: "boolean",
              description:
                "When true, forward --durable to `apg project` / `apg plan verify`: the command waits behind every earlier pending write's durable step before replying (a durable session barrier). Default false.",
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
          // verify/claim/data act on the project's own row: resolve it to its
          // worktree and run there with the caller's project environment set.
          if (action === "verify" || action === "claim" || action === "data") {
            merged.projectName = project
            merged.worktree = await resolveProjectWorktree(merged, project)
            if (action === "data") {
              const cli = ["project", "data", project]
              if (input.durable) cli.push("--durable")
              const out = await runInProject(merged, cli)
              try {
                return { content: JSON.stringify(parseProjectData(out)) }
              } catch (e) {
                return { content: out || (e instanceof Error ? e.message : String(e)) }
              }
            }
            const cli = action === "verify" ? ["plan", "verify", project] : ["project", "claim", project]
            if (input.durable) cli.push("--durable")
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
            const cli = action === "start" ? startArgv(project) : ["project", action, project]
            if (input.durable) cli.push("--durable")
            return { content: await runCli(merged, cli, main.root) }
          }
          return { content: 'Error: action must be "start", "verify", "merge", "sync", "claim", or "data"' }
        },
      })
    })
  },
})
