import { Plugin } from "@opencode/plugin"
import { runCypher, lit, csvToRows, resolveProjectWorktree, sessionAncestors, type ToolContext } from "../lib/apg.ts"

/** The per-kind operation rel tables (SCHEMA.md task tier) with the kind and
 *  verb each one carries, in the projection's table order. */
const OPERATION_EDGES: [table: string, kind: string, verb: string][] = [
  ...["module", "file", "struct", "function"].flatMap((kind) =>
    ["create", "modify", "delete", "move", "rename"].map(
      (verb) => [`${kind[0].toUpperCase()}${kind.slice(1)}${verb[0].toUpperCase()}${verb.slice(1)}`, kind, verb] as [string, string, string],
    ),
  ),
]

/** The task listing Cypher: every task under the project's phases with its
 *  optional assigned Agent and implemented Component. The status predicate
 *  joins the phase-prefix predicate in the one WHERE, so the status filter
 *  bounds the set in the query; the numeric order and the limit are applied by
 *  the caller to the full filtered set. */
export function tasksQuery(project: string, status: string | undefined): string {
  const where = [`pp.fqn STARTS WITH ${lit(`${project}/plan.`)}`]
  if (status) where.push(`t.status = ${lit(status)}`)
  return `MATCH (pp:PlanPhase)-[:Contains]->(t:Task)
 WHERE ${where.join(" AND ")}
 OPTIONAL MATCH (t)-[:AssignedTo]->(a:Agent)
 OPTIONAL MATCH (t)-[:Implements]->(c:Component)
 RETURN pp.fqn, t.fqn, t.title, t.status, a.fqn, c.fqn`
}

/** The numeric index a plan FQN's `<marker><n>` tail carries. A malformed FQN
 *  is a named error rather than an ordering fallback (mirroring the render). */
function fqnIndex(fqn: string, marker: string, what: string): number {
  const at = fqn.lastIndexOf(marker)
  const digits = at < 0 ? "" : fqn.slice(at + marker.length)
  if (!/^\d+$/.test(digits))
    throw new Error(`plan ${what} FQN \`${fqn}\` has no numeric ${what} index`)
  return Number(digits)
}

/** Order the task-listing data rows numerically by the phase index parsed from
 *  the phase FQN, then by the task index parsed from the task FQN, so task-10
 *  follows task-9 and phase-10 follows phase-9 regardless of the CSV row order
 *  or the FQN's string form. */
export function sortTasksByIndex(rows: string[][]): string[][] {
  return [...rows].sort(
    (a, b) =>
      fqnIndex(a[0], "/plan.phase-", "phase") - fqnIndex(b[0], "/plan.phase-", "phase") ||
      fqnIndex(a[1], ".task-", "task") - fqnIndex(b[1], ".task-", "task"),
  )
}

/** The page verdict for a task listing: the data rows (the CSV header already
 *  stripped) clamped to exactly `limit`, plus the notice to show in place of
 *  the table (zero rows) or beneath it (truncated). An exactly-`limit` page is
 *  complete and carries no notice; the caller passes the full sorted set, so
 *  any row past the limit proves the page was truncated. */
export function tasksPageNotice(
  project: string,
  status: string | undefined,
  limit: number,
  rows: string[][],
): { rows: string[][]; notice?: string } {
  if (rows.length === 0)
    return {
      rows,
      notice: status ? `No tasks match status=${status}` : `No tasks in plan \`${project}\`.`,
    }
  if (rows.length > limit)
    return {
      rows: rows.slice(0, limit),
      notice: `Truncated to the first ${limit} tasks; raise \`limit\` to see more.`,
    }
  return { rows }
}

/** Every task's operation rel rows plus its `Target` destination rows, as one
 *  relation set (the DB has no `type()` function, so each table is named). */
function operationQuery(): string {
  return [
    ...OPERATION_EDGES.map(
      ([table, kind, verb]) =>
        `MATCH (t:Task)-[:${table}]->(x) RETURN t.fqn, '${kind}' AS kind, '${verb}' AS verb, x.fqn AS target`,
    ),
    "MATCH (t:Task)-[:Target]->(x) RETURN t.fqn, '' AS kind, 'target' AS verb, x.fqn AS target",
  ].join(" UNION ALL ")
}

type ApgPlanTasksInput = { project: string; status?: string; limit?: string; durable?: boolean }

export default Plugin.define({
  id: "apg_plan_tasks",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_plan_tasks",
        options: { codemode: false },
        description:
          "List a plan's tasks with phase, title, status, the assigned Agent (the assigned-to edge), the implemented Component (the implements edge) and the per-kind operation edges (kind, verb and target, plus a renames/moves destination). A task whose assigned Agent is absent from the branch graph is marked `(drift)`. The implementation checklist view. With `durable: true` each read carries durable=true and waits behind every earlier pending write's durable step before replying; default false.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
            status: {
              type: "string",
              enum: ["planned", "started", "done", "cancelled"],
              description: 'Only tasks in this state: "planned", "started", "done" or "cancelled".',
            },
            limit: { type: "string", description: "Max rows (default 500)." },
            durable: {
              type: "boolean",
              description:
                "When true, the read request carries durable=true: it waits behind every earlier pending write's durable step before replying and performs no write step of its own. Default false.",
            },
          },
          required: ["project"],
          additionalProperties: false,
        },
        async execute(raw, context) {
          const input = raw as ApgPlanTasksInput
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
          const limit = input.limit ? Math.max(1, Math.min(1000, Number(input.limit))) : 500

          let rows: string[][]
          let edges: string[][]
          try {
            rows = sortTasksByIndex(
              csvToRows(await runCypher(merged, tasksQuery(project, input.status), { durable: input.durable })).slice(1),
            )
            edges = csvToRows(await runCypher(merged, operationQuery(), { durable: input.durable }))
          } catch (e) {
            // Surface the verbatim `apg query failed …` (or malformed-FQN) message
            // instead of an opaque crash (or a benign "no tasks") when the guard
            // rejects the result or an index does not parse.
            return { content: e instanceof Error ? e.message : String(e) }
          }
          // The header row is stripped before the page verdict, so a
          // status-filtered empty result is a zero-match, never "no plan".
          const page = tasksPageNotice(project, input.status, limit, rows)
          if (page.rows.length === 0 && page.notice) return { content: page.notice }

          const ops = new Map<string, [string, string, string][]>()
          const dest = new Map<string, string>()
          for (const [fqn, kind, verb, target] of edges.slice(1)) {
            if (verb === "target") {
              dest.set(fqn, target)
              continue
            }
            const list = ops.get(fqn) ?? []
            list.push([kind, verb, target])
            ops.set(fqn, list)
          }

          const lines = ["task,phase,title,status,assignedTo,implements,operations"]
          for (const [phase, fqn, title, status, assigned, component] of page.rows) {
            const short = fqn.replace(`${project}/`, "")
            const phaseShort = phase.replace(`${project}/`, "")
            // The projection drops an AssignedTo edge whose Agent is absent
            // from the branch graph, so a task with no edge is a drifted one.
            const operations = (ops.get(fqn) ?? [])
              .map(([kind, verb, target]) => {
                const to = dest.get(fqn)
                const arrow = to && (verb === "rename" || verb === "move") ? ` -> ${to}` : ""
                return `${kind} ${verb} ${target}${arrow}`
              })
              .join("; ")
            lines.push(
              [
                short,
                phaseShort,
                `"${title.replace(/"/g, '""')}"`,
                status,
                assigned || "(drift)",
                component,
                `"${operations}"`,
              ].join(","),
            )
          }
          const table = lines.join("\n")
          return { content: page.notice ? `${table}\n\n${page.notice}` : table }
        },
      })
    })
  },
})
