// Unit tests for the shared phase-completion helpers (`planPhaseColumn` and
// `phaseComplete` in `opencode-suite/lib/apg.ts`) that both plan readers —
// `tools/apg_plan_phases.ts` and `plugins/apg_status/tui.tsx` — project and
// judge through: the `table_info('PlanPhase')` probe interpretation and the
// derived verdict (`"true"`, or an empty cell beside a stored `done`). Pure
// set/string logic — no database, no subprocess — so plain `bun test` runs them.
import { test, expect } from "bun:test"

import { phaseComplete, planPhaseColumn } from "../lib/apg.ts"

test("an absent completion column falls back to the stored status: done is complete", () => {
  // No `completion` column projects the empty cell, as on a database built by
  // an older binary; the recorded `done` answers the verdict.
  expect(phaseComplete("", "done")).toBe(true)
})

test("an absent completion column with a pending status is incomplete", () => {
  expect(phaseComplete("", "pending")).toBe(false)
})

test("a projected `true` is complete", () => {
  expect(phaseComplete("true", "pending")).toBe(true)
})

test("a projected `false` is incomplete even when the stored status is done", () => {
  expect(phaseComplete("false", "done")).toBe(false)
})

test("an empty completion cell beside a stored done is complete", () => {
  expect(phaseComplete("", "done")).toBe(true)
})

test("the column selection is p.completion for a two-column table_info row set carrying it, the empty literal otherwise", () => {
  // `CALL table_info('PlanPhase') RETURN name` rows: the header plus one row
  // per column; the readers map the data rows' `name` cell into a set.
  const withCompletion = [["name"], ["number"], ["completion"]]
  const withoutCompletion = [["name"], ["number"], ["status"]]
  const columnsOf = (rows: string[][]) => new Set(rows.slice(1).map((row) => row[0]))

  expect(planPhaseColumn(columnsOf(withCompletion))).toBe("p.completion")
  expect(planPhaseColumn(columnsOf(withoutCompletion))).toBe("''")
})
