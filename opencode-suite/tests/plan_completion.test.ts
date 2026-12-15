// Unit tests for the shared phase-completion helpers (`planPhaseColumn` and
// `phaseComplete` in `opencode-suite/lib/apg.ts`) that both plan readers —
// `tools/apg_plan_phases.ts` and `plugins/apg_status/tui.tsx` — read: the
// `table_info('PlanPhase')` probe interpretation and the scan-projected
// `completion` cell, which is the whole verdict — `"true"` is complete, an
// empty cell is incomplete, and the recorded status is never consulted. Pure
// set/string logic — no database, no subprocess, no filesystem — so plain
// `bun test` runs them.
import { test, expect } from "bun:test"

import { phaseComplete, planPhaseColumn } from "../lib/apg.ts"

test("a projected `true` is complete", () => {
  expect(phaseComplete("true")).toBe(true)
})

test("a projected `false` is incomplete even beside a recorded done", () => {
  // This phase row's recorded status is `done`; the verdict reads only the
  // scan-projected `completion` cell, so its `false` cell is incomplete.
  expect(phaseComplete("false")).toBe(false)
})

test("an absent completion column projects the empty cell, incomplete even beside a recorded done", () => {
  // No `completion` column projects the empty cell, as on a database built by
  // an older binary; the phase row's recorded status is `done`, but the
  // recorded status answers nothing — the empty cell is incomplete.
  expect(phaseComplete("")).toBe(false)
})

test("an empty completion cell beside a recorded done is incomplete", () => {
  // The `completion` column is present but empty and the row's recorded status
  // is `done`; the verdict reads only the cell, so it is incomplete.
  expect(phaseComplete("")).toBe(false)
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
