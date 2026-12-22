import { Plugin } from "@opencode/plugin"
import { runCypher, csvToRows, resolveProjectWorktree, sessionAncestors, type ToolContext } from "../lib/apg.ts"

/** The per-kind operation rel tables (SCHEMA.md task tier) with the kind and
 *  verb each one carries, in the projection's table order. */
const OPERATION_EDGES: [table: string, kind: string, verb: string][] = [
  ...["module", "file", "struct", "function"].flatMap((kind) =>
    ["create", "modify", "delete", "move", "rename"].map(
      (verb) => [`${kind[0].toUpperCase()}${kind.slice(1)}${verb[0].toUpperCase()}${verb.slice(1)}`, kind, verb] as [string, string, string],
    ),
  ),
]

/** Every task's assigned-to/implements rows, its per-kind operation rows and
 *  its `Target` destination, as one relation set (the DB has no `type()`
 *  function, so each table is named). */
function taskEdgeQuery(): string {
  return [
    ...OPERATION_EDGES.map(
      ([table, kind, verb]) =>
        `MATCH (t:Task)-[:${table}]->(x) RETURN t.fqn, '${kind}' AS kind, '${verb}' AS verb, x.fqn AS target`,
    ),
    "MATCH (t:Task)-[:Target]->(x) RETURN t.fqn, '' AS kind, 'target' AS verb, x.fqn AS target",
    "MATCH (t:Task)-[:AssignedTo]->(x:Agent) RETURN t.fqn, 'assigned' AS kind, '' AS verb, x.fqn AS target",
    "MATCH (t:Task)-[:Implements]->(x:Component) RETURN t.fqn, 'implements' AS kind, '' AS verb, x.fqn AS target",
  ].join(" UNION ALL ")
}

/** The overview's phase rows. `pp.number` is an INT64 property, so the order
 *  is numeric (phase 10 after phase 9), never store or FQN-string order. */
export function phasesQuery(): string {
  return "MATCH (pp:PlanPhase) RETURN pp.fqn, pp.number, pp.title, pp.deliverable ORDER BY pp.number"
}

type ApgPlanInput = { project: string; durable?: boolean }

export default Plugin.define({
  id: "apg_plan",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "apg_plan",
        options: { codemode: false },
        description:
          "Plan overview: the project's one implicit plan — its phase table (number, title, deliverable) and per-phase task progress (done/total) plus its targets — derived from each task's assigned Agent, implements Component and per-kind operation edges. A plan is born with the project worktree and lives transiently under apg/.trans/plan/ (phase-<n>.jsonl, tasks-<n>.jsonl, planned.jsonl, progress.jsonl), never committed — a store holding phases is the plan, so there is no plan-create step. With `durable: true` each read carries durable=true and waits behind every earlier pending write's durable step before replying; default false.",
        input: {
          type: "object",
          properties: {
            project: {
              type: "string",
              description: "The registered project name (as recorded by `apg project start` / `apg init`). The tool resolves it to that project's worktree.",
            },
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
          const input = raw as ApgPlanInput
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
          let phases: string[][]
          let tasks: string[][]
          let edges: string[][]
          try {
            phases = csvToRows(await runCypher(merged, phasesQuery(), { durable: input.durable }))
            tasks = csvToRows(await runCypher(merged, "MATCH (pp:PlanPhase)-[:Contains]->(t:Task) RETURN pp.fqn, t.fqn, t.status", { durable: input.durable }))
            edges = csvToRows(await runCypher(merged, taskEdgeQuery(), { durable: input.durable }))
          } catch (e) {
            // Surface the verbatim `apg query failed …` message instead of an
            // opaque crash when the guard rejects a result.
            return { content: e instanceof Error ? e.message : String(e) }
          }
          const project = input.project
          // The plan is implicit: a store holding phases IS the plan, so there
          // is no plan-level record to read — the project's phases carry its
          // identity.
          const rows = phases.slice(1).filter(([pfqn]) => pfqn.startsWith(`${project}/plan.phase-`))
          if (rows.length === 0) {
            return {
              content: `No plan for \`${project}\`: the plan is implicit — born with the project worktree, transient under apg/.trans/plan/, with no plan-create step. Author its first phase with \`apg plan phase add ${project} 1 --title ... --deliverable ...\`.`,
            }
          }

          const out: string[] = [`# Plan — ${project}`]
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
          for (const [pfqn, number, ptitle, deliverable] of rows) {
            const phaseTasks = tasks.filter((r) => r[0] === pfqn)
            const done = phaseTasks.filter((r) => r[2] === "done").length
            const targets = phaseTasks
              .flatMap((r) =>
                (ops.get(r[1]) ?? []).map(([kind, verb, target]) => {
                  const to = dest.get(r[1])
                  const arrow = to && (verb === "rename" || verb === "move") ? ` -> ${to}` : ""
                  return verb ? `${kind} ${verb} ${target}${arrow}` : `${kind} ${target}`
                }),
              )
              .join(",")
            out.push(
              `  Phase ${number} — ${ptitle}${deliverable ? ` (${deliverable})` : ""} | tasks: ${done}/${phaseTasks.length} done | targets: ${targets || "-"}`,
            )
          }
          return { content: out.join("\n") }
        },
      })
    })
  },
})
