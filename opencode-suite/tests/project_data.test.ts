// Unit tests for `parseProjectData` (`opencode-suite/tools/apg_project.ts`):
// the exact `apg project data <project>` TSV contract — the header `project`,
// `stage_number`, `stage_name` and one data row whose stage cells carry a
// canonical stage number 1..6 and name, or are both empty where the worktree
// carries no change-set data — and every malformed form the parser rejects.
// Pure string parsing — no subprocess, no filesystem — so plain `bun test`
// runs it.
import { describe, expect, test } from "bun:test"

import { parseProjectData } from "../tools/apg_project.ts"

/// The exact TSV header the read emits, built cell by cell.
const HEADER = ["project", "stage_number", "stage_name"].join("\t")

/// One TSV read: the exact header and one data row carrying `cells`.
function tsv(project: string, cells: string[] = []): string {
  return `${HEADER}\n${[project, ...cells].join("\t")}\n`
}

/// The six canonical write/review cycles and their fixed stage numbers.
const STAGES: ReadonlyArray<[number, string]> = [
  [1, "Requirements"],
  [2, "Domain"],
  [3, "Solution"],
  [4, "Plan Skeleton"],
  [5, "Plan Phases"],
  [6, "Implementation"],
]

describe("project data TSV format", () => {
  test("the header is the exact `project`, `stage_number`, `stage_name` cells", () => {
    expect(HEADER).toBe("project\tstage_number\tstage_name")
    // A reordered or renamed header is refused, naming both headers.
    expect(() =>
      parseProjectData("project\tstage_name\tstage_number\nproj\t1\tRequirements\n"),
    ).toThrow("project data header `project\tstage_name\tstage_number` does not match `project\tstage_number\tstage_name`")
  })

  test("each canonical stage row parses to its number 1..6 and name", () => {
    for (const [number, name] of STAGES) {
      expect(parseProjectData(tsv("stage-in-project-data", [String(number), name]))).toEqual({
        project: "stage-in-project-data",
        stageNumber: number,
        stageName: name,
      })
    }
  })

  test("empty stage cells parse to null number and null name — never a fabricated default", () => {
    expect(parseProjectData(`${HEADER}\nproject\t\t\n`)).toEqual({
      project: "project",
      stageNumber: null,
      stageName: null,
    })
    // The trimmed form: trailing empty cells omitted, still no stage.
    expect(parseProjectData(tsv("project"))).toEqual({ project: "project", stageNumber: null, stageName: null })
  })

  test("CRLF, a lone CR and trailing newlines are tolerated", () => {
    expect(parseProjectData(`${HEADER}\r\nproj\t3\tSolution\r\n`)).toEqual({
      project: "proj",
      stageNumber: 3,
      stageName: "Solution",
    })
    expect(parseProjectData(`${HEADER}\rproj\t4\tPlan Skeleton\r`)).toEqual({
      project: "proj",
      stageNumber: 4,
      stageName: "Plan Skeleton",
    })
    // No trailing newline at all.
    expect(parseProjectData(`${HEADER}\nproj\t5\tPlan Phases`)).toEqual({
      project: "proj",
      stageNumber: 5,
      stageName: "Plan Phases",
    })
    // Extra blank lines after the row are trailing newlines, not extra rows.
    expect(parseProjectData(`${HEADER}\nproj\t6\tImplementation\n\n`)).toEqual({
      project: "proj",
      stageNumber: 6,
      stageName: "Implementation",
    })
  })
})

describe("malformed project data", () => {
  test("a wrong or missing header throws naming both headers", () => {
    expect(() => parseProjectData("project\tstage\tname\nproj\t1\tRequirements\n")).toThrow(
      "project data header `project\tstage\tname` does not match `project\tstage_number\tstage_name`",
    )
    expect(() => parseProjectData("")).toThrow(
      "project data header `` does not match `project\tstage_number\tstage_name`",
    )
  })

  test("zero or more than one data row throws naming the count", () => {
    expect(() => parseProjectData(`${HEADER}\n`)).toThrow(
      "project data expected one data row after the header, got 0",
    )
    expect(() =>
      parseProjectData(`${HEADER}\nproj\t1\tRequirements\nproj\t2\tDomain\n`),
    ).toThrow("project data expected one data row after the header, got 2")
  })

  test("an extra column throws naming the column count", () => {
    expect(() => parseProjectData(`${HEADER}\nproj\t1\tRequirements\textra\n`)).toThrow(
      "project data row has 4 columns, expected 3",
    )
  })

  test("an empty project name throws", () => {
    expect(() => parseProjectData(`${HEADER}\n\t1\tRequirements\n`)).toThrow(
      "project data row carries no project name",
    )
    expect(() => parseProjectData(`${HEADER}\n\t\t\n`)).toThrow("project data row carries no project name")
  })

  test("one-sided stage cells throw naming both cells", () => {
    expect(() => parseProjectData(`${HEADER}\nproj\t1\t\n`)).toThrow(
      "project data stage cells must both be present or both empty (number `1`, name ``)",
    )
    expect(() => parseProjectData(`${HEADER}\nproj\t\tRequirements\n`)).toThrow(
      "project data stage cells must both be present or both empty (number ``, name `Requirements`)",
    )
  })

  test("a stage number outside 1..6 throws naming the number", () => {
    for (const bad of ["0", "7", "-1", "01", "x"]) {
      expect(() => parseProjectData(tsv("proj", [bad, "Requirements"]))).toThrow(
        `project data stage_number \`${bad}\` is not a stage number 1..6`,
      )
    }
  })
})
