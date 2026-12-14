import { Plugin } from "@opencode/plugin"
import {
  runCypher,
  lit,
  csvToRows,
  isQueryError,
  planPhaseColumn,
  phaseComplete,
  resolveProjectWorktree,
  sessionAncestors,
  type ToolContext,
} from "../lib/apg.ts"

type ApgPlanPhasesInput = { project: string }

export default Plugin.define({
  id: "apg_plan_phases",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_plan_phases",
        options: { codemode: false },
        description:
          "Plan-phase health for a project: Gates cycles (a phase transitively gated on itself), phases with no tasks, and complete phases still carrying unresolved Feedback on the phase or its tasks. Each phase also prints its derived completion verdict — the scan-projected `PlanPhase.completion`, falling back to the recorded `status` on a database built by an older binary — its recorded review state, and its derived stage position (plan / implement / implementation review), with `done` and `cancelled` tasks both counted as terminal.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
          },
          required: ["project"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgPlanPhasesInput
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
          const project = input.project
          if (!project) return { content: "Error: project is required" }
          const pfx = `${project}/plan.phase-`

          // Every parse below runs through the guarded boundary: a `runCypher`
          // error string makes `csvToRows` throw (see expectQueryOk), so the whole
          // parse block is wrapped and the verbatim `apg query failed …` message is
          // returned as the tool result instead of crashing with an opaque
          // exception. Containers consumed after the block are declared here.
          let phases: string[][]
          let gates: Array<[string, string]>
          const taskCount = new Map<string, number>()
          const terminalCount = new Map<string, number>()
          const feedbackUnderReview = new Set<string>()
          try {
            // Which plan-surface columns this database carries. `completion` is
            // the scan-projected derived verdict and the review pair is projected
            // beside it, so a database built by an older binary lacks them and a
            // select naming one binder-errors: probe the table once and project
            // an empty literal in an absent column's place. The recorded `status`
            // stays the verdict a pre-`completion` database can answer.
            const probe = await runCypher(merged, "CALL table_info('PlanPhase') RETURN name")
            const columns = isQueryError(probe)
              ? new Set<string>()
              : new Set(csvToRows(probe).slice(1).map((row) => row[0]))
            const phasePrefix = `MATCH (p:PlanPhase) WHERE p.fqn STARTS WITH ${lit(pfx)} RETURN p.fqn, p.number, p.title, p.status, ${planPhaseColumn(columns, "review_status")}, ${planPhaseColumn(columns, "reviewed_revision")}, ${planPhaseColumn(columns)}`
            const order = " ORDER BY p.number"
            phases = csvToRows(await runCypher(merged, `${phasePrefix}${order}`))
            if (phases.length <= 1) return { content: `No plan for \`${project}\`.` }

            gates = csvToRows(
              await runCypher(merged, `MATCH (a:PlanPhase)-[:Gates]->(b:PlanPhase) WHERE a.fqn STARTS WITH ${lit(pfx)} RETURN a.fqn, b.fqn`),
            ).slice(1) as Array<[string, string]>
            for (const [phase, , status] of csvToRows(
              await runCypher(merged, `MATCH (pp:PlanPhase)-[:Contains]->(t:Task) WHERE pp.fqn STARTS WITH ${lit(pfx)} RETURN pp.fqn, t.fqn, t.status`),
            ).slice(1)) {
              taskCount.set(phase, (taskCount.get(phase) ?? 0) + 1)
              // `cancelled` is terminal too — the Rust render's counts and stage
              // treat a cancelled-out phase as reaching its review stage.
              if (status === "done" || status === "cancelled") {
                terminalCount.set(phase, (terminalCount.get(phase) ?? 0) + 1)
              }
            }
            for (const [, status, , target] of csvToRows(
              await runCypher(merged, "MATCH (f:Feedback)-[:Reviews]->(n) RETURN f.fqn, f.status, f.disposition, n.fqn"),
            ).slice(1)) {
              if (status !== "resolved" && target.startsWith(pfx)) feedbackUnderReview.add(target)
            }
          } catch (e) {
            // Surface the verbatim `apg query failed …` message instead of an
            // opaque crash (or a benign "no plan") when the guard rejects a result.
            return { content: e instanceof Error ? e.message : String(e) }
          }

          const lines: string[] = []
          for (const [pfqn, number, title, storedStatus, reviewStatus, reviewedRevision, completion] of phases.slice(1)) {
            const complete = phaseComplete(completion, storedStatus)
            lines.push(`Phase ${number} — ${title} (${pfqn})`)
            lines.push(`  complete: ${complete ? "yes" : "no"}`)
            // Recorded review state (empty on an older database without the
            // columns) and the same derived stage position the Rust plan
            // render prints: `plan` until a green review is recorded,
            // `implement` while its tasks are incomplete, then
            // `implementation review`.
            const status = reviewStatus ?? ""
            const revision = reviewedRevision ?? ""
            const reviewed = status.length > 0
            const review = !reviewed
              ? "none"
              : revision.length > 0
                ? `${status} @ ${revision.slice(0, 8)}`
                : status
            const total = taskCount.get(pfqn) ?? 0
            const terminal = terminalCount.get(pfqn) ?? 0
            const stage = !reviewed ? "plan" : terminal < total ? "implement" : "implementation review"
            lines.push(`  review: ${review}`)
            lines.push(`  stage: ${stage} — ${terminal}/${total} tasks done`)
            if (!total) lines.push(`  !! no tasks`)
            if (complete && feedbackUnderReview.has(pfqn)) lines.push(`  !! complete but under review (unresolved feedback)`)
          }

          const cycle = detectCycle(gates)
          if (cycle) lines.push(`!! Gates cycle detected: ${cycle.join(" -> ")}`)

          return { content: lines.join("\n") }
        },
      })
    })
  },
})

function detectCycle(edges: Array<[string, string]>): string[] | null {
  const adj = new Map<string, string[]>()
  for (const [a, b] of edges) adj.set(a, [...(adj.get(a) ?? []), b])
  const visiting = new Set<string>()
  const done = new Set<string>()
  const stack: string[] = []
  const visit = (n: string): string[] | null => {
    if (done.has(n)) return null
    if (visiting.has(n)) {
      const i = stack.indexOf(n)
      return [...stack.slice(i), n]
    }
    visiting.add(n)
    stack.push(n)
    for (const m of adj.get(n) ?? []) {
      const c = visit(m)
      if (c) return c
    }
    stack.pop()
    visiting.delete(n)
    done.add(n)
    return null
  }
  for (const [a] of edges) {
    const c = visit(a)
    if (c) return c
  }
  return null
}
