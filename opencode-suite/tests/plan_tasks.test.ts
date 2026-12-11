// Unit tests for the plan-task listing Cypher, numeric row order and page
// verdict (`tasksQuery`, `sortTasksByIndex` and `tasksPageNotice` in
// `opencode-suite/tools/apg_plan_tasks.ts`), the overview's phases query
// (`phasesQuery` in `opencode-suite/tools/apg_plan.ts`) and the phase
// `--satisfies`/`--prereq` forwarding (`appendSatisfies`/`appendPrereq` in
// `opencode-suite/tools/apg_plan_add.ts`). Pure string/row/argument
// composition — no database, no subprocess — so plain `bun test` runs them.
import { test, expect } from "bun:test"

import { sortTasksByIndex, tasksQuery, tasksPageNotice } from "../tools/apg_plan_tasks.ts"
import { phasesQuery } from "../tools/apg_plan.ts"
import { appendPrereq, appendSatisfies } from "../tools/apg_plan_add.ts"

/// The single WHERE clause of the composed query, from ` WHERE ` to the
/// `OPTIONAL MATCH` projection that follows it.
function whereClause(query: string): string {
  const start = query.indexOf("WHERE ")
  const end = query.indexOf("OPTIONAL MATCH", start)
  expect(start).toBeGreaterThan(-1)
  expect(end).toBeGreaterThan(start)
  return query.slice(start + "WHERE ".length, end).trim()
}

test("a supplied status joins the phase-prefix predicate in the one WHERE, and the query carries no ORDER BY/LIMIT tail", () => {
  const query = tasksQuery("proj", "done")

  expect(whereClause(query)).toBe("pp.fqn STARTS WITH 'proj/plan.' AND t.status = 'done'")
  // One WHERE only: the status predicate is not a post-query filter.
  expect(query.split("WHERE ")).toHaveLength(2)
  // The full filtered set is returned; the caller sorts it and applies the limit.
  expect(query.includes("ORDER BY")).toBe(false)
  expect(query.includes("LIMIT")).toBe(false)
})

test("an unfiltered query omits the status predicate entirely", () => {
  const query = tasksQuery("proj", undefined)

  expect(query.includes("t.status =")).toBe(false)
  expect(whereClause(query)).toBe("pp.fqn STARTS WITH 'proj/plan.'")
  expect(query.split("WHERE ")).toHaveLength(2)
  expect(query.includes("ORDER BY")).toBe(false)
  expect(query.includes("LIMIT")).toBe(false)
})

/// One task-listing data row (`pp.fqn, t.fqn, t.title, t.status, a.fqn, c.fqn`).
function taskRow(phase: number, task: number): string[] {
  const phaseFqn = `proj/plan.phase-${String(phase).padStart(2, "0")}`
  return [phaseFqn, `${phaseFqn}.task-${task}`, `task ${task}`, "pending", "agent.a", "solution.component.c"]
}

test("rows sort numerically by phase then task index, independent of the input row order and with task-10 after task-9", () => {
  const rows = [
    taskRow(10, 2),
    taskRow(9, 10),
    taskRow(2, 1),
    taskRow(10, 1),
    taskRow(9, 2),
  ]

  const sorted = sortTasksByIndex(rows)

  expect(sorted).toEqual([
    taskRow(2, 1),
    taskRow(9, 2),
    taskRow(9, 10),
    taskRow(10, 1),
    taskRow(10, 2),
  ])
  // Each row moves whole (columns stay together); the input is not mutated.
  expect(sorted[1][2]).toBe("task 2")
  expect(rows.map((row) => row[1])).toEqual([
    "proj/plan.phase-10.task-2",
    "proj/plan.phase-09.task-10",
    "proj/plan.phase-02.task-1",
    "proj/plan.phase-10.task-1",
    "proj/plan.phase-09.task-2",
  ])
})

test("an unparseable phase FQN throws the named error naming it, never sorting it last", () => {
  const bad = ["proj/plan.phase-x", "proj/plan.phase-01.task-1", "t", "pending", "a", "c"]

  expect(() => sortTasksByIndex([taskRow(1, 1), bad])).toThrow(
    "plan phase FQN `proj/plan.phase-x` has no numeric phase index",
  )
})

test("an unparseable task FQN throws the named error naming it, never sorting it last", () => {
  // Both rows share a phase, so the comparator reaches the task index.
  const bad = ["proj/plan.phase-01", "proj/plan.phase-01.task-x", "t", "pending", "a", "c"]

  expect(() => sortTasksByIndex([taskRow(1, 1), bad])).toThrow(
    "plan task FQN `proj/plan.phase-01.task-x` has no numeric task index",
  )
})

test("the overview's phases query orders numerically by the INT64 phase number, never by store or FQN order", () => {
  const query = phasesQuery()

  expect(query.endsWith("ORDER BY pp.number")).toBe(true)
  expect(query.includes("ORDER BY pp.fqn")).toBe(false)
})

/// `n` data rows (the CSV header is already stripped before the verdict).
function dataRows(n: number): string[][] {
  return Array.from({ length: n }, (_, i) => [`proj/plan.phase-01.task-${i + 1}`])
}

test("an exactly-limit page is complete: no truncation notice", () => {
  const limit = 2
  const rows = dataRows(limit)

  const page = tasksPageNotice("proj", undefined, limit, rows)

  expect(page.notice).toBeUndefined()
  expect(page.rows).toHaveLength(limit)
})

test("limit+1 rows truncate to exactly limit and the notice names that limit", () => {
  const limit = 2
  const rows = dataRows(limit + 1)

  const page = tasksPageNotice("proj", undefined, limit, rows)

  expect(page.rows).toHaveLength(limit)
  expect(page.rows).toEqual(rows.slice(0, limit))
  expect(page.notice).toBe(`Truncated to the first ${limit} tasks; raise \`limit\` to see more.`)
})

test("an unfiltered empty plan keeps the `No tasks in plan` message", () => {
  const page = tasksPageNotice("proj", undefined, 500, [])

  expect(page.rows).toHaveLength(0)
  expect(page.notice).toBe("No tasks in plan `proj`.")
})

test("zero-match appears only for a status-filtered query, distinct from an empty plan", () => {
  const filtered = tasksPageNotice("proj", "done", 500, [])

  expect(filtered.rows).toHaveLength(0)
  expect(filtered.notice).toBe("No tasks match status=done")
  expect(filtered.notice).not.toBe("No tasks in plan `proj`.")
})

test("a present-but-empty satisfies list emits the bare --satisfies flag so the CLI clears the phase's set", () => {
  const cli = ["plan", "update", "proj", "phase", "1"]

  appendSatisfies(cli, [])

  // The bare flag is the CLI's supplied-empty marker: the last token is the
  // flag itself, so no value argument follows it — and never `--satisfies ""`,
  // which requirement validation refuses.
  expect(cli.slice(-1)).toEqual(["--satisfies"])
  expect(cli).not.toContain("")
  expect(cli.filter((arg) => arg === "--satisfies")).toHaveLength(1)
})

test("a populated satisfies list emits --satisfies <name> once per entry, in order", () => {
  const cli = ["plan", "update", "proj", "phase", "1"]

  appendSatisfies(cli, ["first-req", "second-req"])

  expect(cli.slice(-4)).toEqual(["--satisfies", "first-req", "--satisfies", "second-req"])
})

test("a present-but-empty prereq list emits the bare --prereq flag so the CLI clears the phase's gates", () => {
  const cli = ["plan", "update", "proj", "phase", "1"]

  appendPrereq(cli, [])

  // The bare flag is the CLI's supplied-empty marker: the last token is the
  // flag itself, so no value argument follows it — and never `--prereq ""`.
  expect(cli.slice(-1)).toEqual(["--prereq"])
  expect(cli).not.toContain("")
  expect(cli.filter((arg) => arg === "--prereq")).toHaveLength(1)
})

test("a populated prereq list emits --prereq <phase> once per entry, in order", () => {
  const cli = ["plan", "update", "proj", "phase", "1"]

  appendPrereq(cli, ["1", "2"])

  expect(cli.slice(-4)).toEqual(["--prereq", "1", "--prereq", "2"])

  // An omitted list emits nothing: the phase's Gates set is left untouched.
  const untouched = ["plan", "update", "proj", "phase", "1"]
  appendPrereq(untouched, undefined)
  expect(untouched).toEqual(["plan", "update", "proj", "phase", "1"])
})
