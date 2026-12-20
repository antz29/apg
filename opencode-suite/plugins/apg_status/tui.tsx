/** @jsxImportSource @opentui/solid */
// The apg status TUI part: a live session-sidebar view of the main checkout's
// backlog queue and the current project's plan health. `apg init` installs this
// file as the plugin directory `plugins/apg_status/tui.tsx`, so the opencode
// host compiles the JSX with its OWN Solid/OpenTUI instances (never a bundled
// copy), which is what keeps the sidebar repainting.
import { Plugin } from "@opencode/plugin/tui"
import { readFile } from "node:fs/promises"
import path from "node:path"
import { createSignal } from "solid-js"
import {
  csvToRows,
  isQueryError,
  lit,
  mainCheckoutRoot,
  phaseComplete,
  planPhaseColumn,
  runCli,
  runCypher,
  type ToolContext,
} from "../../lib/apg.ts"
import {
  measureFill,
  parseContextPolicy,
  UNKNOWN_FILL,
  type ContextPolicy,
  type FillReading,
  type ModelLike,
  type SessionMessageLike,
} from "../../lib/context_budget.ts"

/** The five backlog states, in queue order (`apg backlog list`'s `state` column). */
const BUCKETS = ["later", "next", "now", "doing", "done"] as const

/** A theme colour value's RGB triplet (0..255), or null when it is not a colour. */
function themeColorRgb(value: unknown): [number, number, number] | null {
  if (typeof value === "string") {
    const text = value.trim()
    const hex = /^#([0-9a-f]{3,8})$/i.exec(text)?.[1]
    if (hex) {
      if (hex.length === 3 || hex.length === 4) {
        return [0, 1, 2].map((i) => parseInt(hex[i] + hex[i], 16)) as [number, number, number]
      }
      if (hex.length === 6 || hex.length === 8) {
        return [0, 2, 4].map((i) => parseInt(hex.slice(i, i + 2), 16)) as [number, number, number]
      }
      return null
    }
    const rgb = /^rgba?\(\s*([\d.]+)[\s,]+([\d.]+)[\s,]+([\d.]+)/i.exec(text)
    return rgb ? [Number(rgb[1]), Number(rgb[2]), Number(rgb[3])] : null
  }
  if (value && typeof value === "object") {
    const color = value as {
      toInts?: () => [number, number, number, number]
      r?: number
      g?: number
      b?: number
    }
    if (typeof color.toInts === "function") {
      try {
        const [r, g, b] = color.toInts()
        if ([r, g, b].every((n) => Number.isFinite(n))) return [r, g, b]
      } catch {
        return null
      }
    }
    if (typeof color.r === "number" && typeof color.g === "number" && typeof color.b === "number") {
      // OpenTUI's RGBA exposes 0..1 getters; plain rgb objects use 0..255.
      const scale = Math.max(color.r, color.g, color.b) <= 1 ? 255 : 1
      return [color.r * scale, color.g * scale, color.b * scale]
    }
  }
  return null
}

/**
 * Picks the host theme's colour token closest to orange and returns that
 * token's own value (a host string or RGBA, never a fixed hex literal).
 */
function closestToOrange(theme: unknown): unknown {
  const orange = [255, 165, 0]
  let best: { value: unknown; distance: number } | undefined
  const seen = new WeakSet<object>()
  const visit = (value: unknown, depth: number): void => {
    if (value === null || value === undefined || depth > 4) return
    if (value === "") return
    const isObject = typeof value === "object"
    if (isObject) {
      if (seen.has(value)) return
      seen.add(value)
    }
    if (typeof value === "string" || isObject) {
      const rgb = themeColorRgb(value)
      if (rgb) {
        const distance =
          (rgb[0] - orange[0]) ** 2 + (rgb[1] - orange[1]) ** 2 + (rgb[2] - orange[2]) ** 2
        if (!best || distance < best.distance) best = { value, distance }
        return
      }
    }
    if (isObject) {
      for (const child of Array.isArray(value) ? value : Object.values(value as Record<string, unknown>)) {
        visit(child, depth + 1)
      }
    }
  }
  visit(theme, 0)
  return best?.value
}

/**
 * Builds the sidebar view for one session's directory: the five backlog bucket
 * counts from the MAIN checkout's queue (`apg backlog list`) plus the current
 * project's plan health from its branch graph — per-phase task progress, the
 * feedback tally, and the unrealized planned-node count — and the session's
 * measured context fill beside the project's parsed `context` policy for the
 * footer context bar.
 *
 * Verify health is read from that data, never assumed: `blocked` while any
 * feedback item is open/actioned or any planned code node is still unrealized
 * (the plan's own verify gate refuses both), `ready` once the branch has a plan
 * with nothing pending, and `unknown` where there is no change-set in scope
 * (e.g. the main checkout). The slots render the one cached view; `updatedAt` 0
 * means not loaded. A context fill with no measured percent is the all-null
 * unknown reading, never a fabricated zero.
 */
export async function buildSidebarModel(input: {
  sessionID: string
  directory: string
  /** The session's messages; the fill reads the newest assistant step's token usage. */
  messages?: readonly SessionMessageLike[]
  /** The session model's info, whose `limit.context` the fill divides by; null/absent is unknown. */
  model?: ModelLike | null
}): Promise<{
  project: string
  buckets: { later: number; next: number; now: number; doing: number; done: number }
  sections: Record<
    "done" | "now" | "next" | "later",
    {
      count: number
      rows: {
        id: string
        kind: string
        state: string
        blocked: string
        reason: string
        body: string
        dependsOn: string[]
        childCount: number
        // Now-row summaries: `percent` null is the no-plan `~`; the four
        // sub-lines are empty when absent.
        percent: number | null
        blockedMarker: string
        stageLine: string
        phaseLine: string
        taskLine: string
        feedbackLine: string
      }[]
    }
  >
  phases: { number: number; title: string; status: string; complete: boolean; tasks: number; done: number }[]
  plan: { phases: number; tasks: number; done: number }
  feedback: { open: number; actioned: number; resolved: number }
  planned: number
  verify: "ready" | "blocked" | "unknown"
  contextFill: FillReading
  contextPolicy: ContextPolicy
  error: string
  updatedAt: number
}> {
  const { sessionID, directory } = input
  const model: Awaited<ReturnType<typeof buildSidebarModel>> = {
    project: "",
    buckets: { later: 0, next: 0, now: 0, doing: 0, done: 0 },
    sections: {
      done: { count: 0, rows: [] },
      now: { count: 0, rows: [] },
      next: { count: 0, rows: [] },
      later: { count: 0, rows: [] },
    },
    phases: [] as { number: number; title: string; status: string; complete: boolean; tasks: number; done: number }[],
    plan: { phases: 0, tasks: 0, done: 0 },
    feedback: { open: 0, actioned: 0, resolved: 0 },
    planned: 0,
    verify: "unknown" as "ready" | "blocked" | "unknown",
    contextFill: { ...UNKNOWN_FILL },
    contextPolicy: parseContextPolicy(undefined, () => {}),
    error: "",
    updatedAt: 0,
  }
  const context: ToolContext = { agent: "", sessionID, messageID: "", id: "", worktree: directory }

  // The main checkout root (and the linked worktree's project name) come from
  // git's shared common dir, so a session anywhere in the checkout resolves to
  // the one backlog queue and the one branch graph.
  const main = await mainCheckoutRoot({ ...context, location: { directory } })
  if (!main) {
    return { ...model, error: `no apg checkout resolved from ${directory}` }
  }
  model.project = main.project ?? "main"

  // The backlog queue is ONE main-checkout store; count the header-bearing TSV
  // rows by their `state` column (a header row's "state" cell matches nothing).
  const listed = await runCli(context, ["backlog", "list"], main.root)
  // A genuine `apg backlog list` success always begins with the fixed TSV header
  // the CLI prints; a failure (a `… failed (exit N):` wrapper or a raw CLI error)
  // never does. Discriminate structurally rather than scanning the whole dump — a
  // successful read whose item body quotes a failure line must not become an error.
  const listedLines = listed.split("\n")
  if (listedLines[0]?.trimEnd() !== "id\tkind\tstate\tblocked\treason\tbody\tdepends-on") {
    model.error = listed
  } else {
    // The `blocked` cell carries a free-text doing reason unescaped, so a tab
    // or newline can land inside it. Every row has six fixed cells around it
    // (`id`, `kind`, `state`, `reason`, `body`, `depends-on`), so accumulate
    // lines until the row has seven cells and read the last three from the
    // right, keeping the middle as the `blocked` cell.
    const rows: Awaited<ReturnType<typeof buildSidebarModel>>["sections"]["done"]["rows"] = []
    const appendRow = (cells: string[]) => {
      const [id, kind, state] = cells
      const [reason, rawBody, dependsCell] = cells.slice(-3)
      // Inverse of the CLI's `escape` (body cell): `\\`, `\n`, `\t`, one pass
      // so a literal `\n` (escaped as `\\n`) does not become a newline.
      const body = rawBody.replace(/\\([\\nt])/g, (_, ch: string) => (ch === "n" ? "\n" : ch === "t" ? "\t" : "\\"))
      const blocked = cells.slice(3, cells.length - 3).join("\t")
      if (!(BUCKETS as readonly string[]).includes(state)) return
      model.buckets[state as (typeof BUCKETS)[number]] += 1
      const dependsOn = dependsCell ? dependsCell.split(",").map((dep) => dep.trim()).filter(Boolean) : []
      rows.push({
        id,
        kind,
        state,
        blocked,
        reason,
        body,
        dependsOn,
        childCount: dependsOn.length,
        percent: null,
        blockedMarker: "",
        stageLine: "",
        phaseLine: "",
        taskLine: "",
        feedbackLine: "",
      })
    }
    let buffered = ""
    for (const line of listedLines.slice(1)) {
      buffered = buffered ? `${buffered}\n${line}` : line
      const cells = buffered.split("\t")
      if (cells.length < 7) continue
      buffered = ""
      appendRow(cells)
    }
    if (buffered) {
      // `runCli` trims the whole stdout, stripping the trailing empty cells of
      // the last row; pad them back so a compact final row is still parsed.
      const cells = buffered.split("\t")
      while (cells.length < 7) cells.push("")
      appendRow(cells)
    }
    // A top-level item is named in no OTHER item's `depends-on`; the doing item
    // is top-level regardless (it renders first in Now even when depended on).
    const namedByOther = new Set<string>()
    for (const row of rows) {
      for (const dep of row.dependsOn) if (dep !== row.id) namedByOther.add(dep)
    }
    const topLevel = (state: string) =>
      rows.filter((row) => row.state === state && (state === "doing" || !namedByOther.has(row.id)))
    const doing = topLevel("doing")
    const now = topLevel("now")
    const next = topLevel("next")
    const later = topLevel("later")
    const done = topLevel("done")
    model.sections = {
      done: { count: done.length, rows: done },
      now: { count: doing.length + now.length, rows: [...doing, ...now] },
      next: { count: next.length, rows: next },
      later: { count: later.length, rows: later },
    }
  }

  // Plan phases, tasks and feedback live in the branch graph as
  // `<project>/plan.*` and `<project>/feedback-*`; planned code nodes are the
  // branch plan's unrealized creates. A main-checkout graph carries none of
  // them, so the read stays empty there. One row per phase/task/feedback, plus
  // a row per planned code node across the four code labels that can carry the
  // `planned` status.
  const project = model.project
  // `completion` is the scan-projected derived verdict, and a database built by
  // an older binary lacks the column, so probe the table once and project an
  // empty literal in its place. The recorded `status` answers nothing — the
  // projected cell is the whole verdict, exactly as `apg_plan_phases` reads it.
  const planColumns = await runCypher(context, "CALL table_info('PlanPhase') RETURN name")
  const columns = isQueryError(planColumns) ? new Set<string>() : new Set(csvToRows(planColumns).slice(1).map((row) => row[0]))
  const completion = planPhaseColumn(columns)
  const planQuery = [
    `MATCH (t:Task) WHERE t.fqn STARTS WITH ${lit(`${project}/plan.`)} RETURN 'task' AS kind, t.fqn AS name, t.status AS status, t.title AS title, 0 AS number, '' AS completion`,
    `MATCH (p:PlanPhase) WHERE p.fqn STARTS WITH ${lit(`${project}/plan.`)} RETURN 'phase' AS kind, p.fqn AS name, p.status AS status, p.title AS title, p.number AS number, ${completion} AS completion`,
    `MATCH (f:Feedback) WHERE f.fqn STARTS WITH ${lit(`${project}/`)} RETURN 'feedback' AS kind, f.fqn AS name, f.status AS status, '' AS title, 0 AS number, '' AS completion`,
    `MATCH (n:Function) WHERE n.status = 'planned' RETURN 'planned' AS kind, n.fqn AS name, n.status AS status, '' AS title, 0 AS number, '' AS completion`,
    `MATCH (n:Struct) WHERE n.status = 'planned' RETURN 'planned' AS kind, n.fqn AS name, n.status AS status, '' AS title, 0 AS number, '' AS completion`,
    `MATCH (n:Module) WHERE n.status = 'planned' RETURN 'planned' AS kind, n.fqn AS name, n.status AS status, '' AS title, 0 AS number, '' AS completion`,
    `MATCH (n:File) WHERE n.status = 'planned' RETURN 'planned' AS kind, n.fqn AS name, n.status AS status, '' AS title, 0 AS number, '' AS completion`,
  ].join(" UNION ALL ")
  // Task FQNs embed their phase (`<project>/plan.phase-02.task-3`), which is
  // the only link between a Task and its PlanPhase node, so tally tasks into a
  // per-phase-number map and attach the counts to the phase rows afterwards.
  const taskByPhase = new Map<
    number,
    { tasks: number; done: number; items: { index: number; status: string }[] }
  >()
  try {
    for (const [kind, name, status, title, number, completion] of csvToRows(await runCypher(context, planQuery)).slice(1)) {
      if (kind === "phase") {
        model.phases.push({
          number: Number(number) || 0,
          title,
          status,
          complete: phaseComplete(completion),
          tasks: 0,
          done: 0,
        })
      } else if (kind === "task") {
        model.plan.tasks += 1
        // `cancelled` is terminal too, as the Rust render's counts and stage are.
        if (status === "done" || status === "cancelled") model.plan.done += 1
        const phase = /plan\.phase-(\d+)/.exec(name)
        if (phase) {
          const key = Number(phase[1])
          const tally = taskByPhase.get(key) ?? { tasks: 0, done: 0, items: [] }
          tally.tasks += 1
          if (status === "done" || status === "cancelled") tally.done += 1
          const task = /\.task-(\d+)$/.exec(name)
          tally.items.push({ index: task ? Number(task[1]) : tally.tasks, status })
          taskByPhase.set(key, tally)
        }
      } else if (kind === "feedback") {
        if (status === "open") model.feedback.open += 1
        else if (status === "actioned") model.feedback.actioned += 1
        else if (status === "resolved") model.feedback.resolved += 1
      } else if (kind === "planned") {
        model.planned += 1
      }
    }
    for (const phase of model.phases) {
      const tally = taskByPhase.get(phase.number)
      if (tally) {
        phase.tasks = tally.tasks
        phase.done = tally.done
      }
    }
    model.phases.sort((a, b) => a.number - b.number)
    model.plan.phases = model.phases.length
  } catch (e) {
    model.error = e instanceof Error ? e.message : String(e)
  }

  // The plan verify gate refuses while any feedback item is unresolved or any
  // planned code node is still unrealized, so either blocks; with a change-set
  // in scope and nothing pending it is ready, and with no plan at all (the
  // main checkout) there is nothing to verify.
  const pending = model.feedback.open + model.feedback.actioned
  const inScope = model.plan.phases > 0 || model.plan.tasks > 0 || model.planned > 0
  model.verify = pending > 0 || model.planned > 0 ? "blocked" : inScope ? "ready" : "unknown"

  // The binary's own staged-flow stage read for the current project — never a
  // stage the sidebar derives. A failure or malformed row means no project data
  // (the stage and feedback sub-lines stay absent, never fabricated). The read
  // is read-only: no queue or plan write.
  let stage: { number: number; name: string } | null = null
  const projectData = await runCli(context, ["project", "data", project], main.root)
  const dataLines = projectData.replace(/\r\n?/g, "\n").split("\n")
  while (dataLines.length > 0 && dataLines[dataLines.length - 1] === "") dataLines.pop()
  if (dataLines[0] === "project\tstage_number\tstage_name" && dataLines.length === 2) {
    const cells = dataLines[1].split("\t")
    const [projectName, stageNumber = "", stageName = ""] = cells
    if (
      cells.length <= 3 &&
      projectName &&
      stageNumber !== "" &&
      stageName !== "" &&
      /^[1-6]$/.test(stageNumber)
    ) {
      stage = { number: Number(stageNumber), name: stageName }
    }
  }

  // Now-row summaries: the inline blocked marker on every blocked Now row (the
  // full `blocked by <ids>` reason stays on the row for the details dialog
  // alone), and the current project's plan summary on the Now row the project
  // item names. A row with no plan leaves `percent` null (`~`). From the
  // Implementation stage on, the phase/task sub-lines position the first phase
  // not fully done and the first not-done task in it (that phase's task count as
  // the task denominator); below Implementation they carry the totals only.
  const nowRows = model.sections.now.rows
  for (const row of nowRows) {
    if (row.blocked && row.blocked !== "active") row.blockedMarker = "⛔"
  }
  const projectRow = nowRows.find((row) => row.id === project)
  if (projectRow) {
    if (model.plan.tasks > 0) projectRow.percent = Math.round((model.plan.done / model.plan.tasks) * 100)
    if (stage) {
      projectRow.stageLine = `- stage ${stage.number}/6 - ${stage.name}`
      projectRow.feedbackLine = `- feedback - O:${model.feedback.open} / A:${model.feedback.actioned} / R:${model.feedback.resolved}`
      if (stage.number >= 6) {
        const firstOpen = model.phases.find((phase) => !phase.complete)
        if (firstOpen) {
          projectRow.phaseLine = `- phase ${firstOpen.number}/${model.plan.phases}`
          const tasks = (taskByPhase.get(firstOpen.number)?.items ?? [])
            .slice()
            .sort((a, b) => a.index - b.index)
          const nextTask = tasks.find((task) => task.status !== "done" && task.status !== "cancelled")
          projectRow.taskLine = `- task ${nextTask ? nextTask.index : "—"}/${firstOpen.tasks}`
        } else {
          projectRow.phaseLine = `- phase —/${model.plan.phases}`
          projectRow.taskLine = `- task —/${model.plan.tasks}`
        }
      } else {
        projectRow.phaseLine = `- phase —/${model.plan.phases}`
        projectRow.taskLine = `- task —/${model.plan.tasks}`
      }
    }
  }

  // The footer context bar's reading and thresholds: the session's measured
  // fill (the all-null unknown reading when the messages or model are absent)
  // and the project worktree's parsed `context` policy (inert defaults when the
  // config is absent or malformed). Read-only, and a config read fault never
  // fails the sidebar.
  const projectRoot = main.project ? path.join(main.root, "apg", ".worktrees", main.project) : main.root
  let configText: string | undefined
  try {
    configText = await readFile(path.join(projectRoot, "apg", "config.json"), "utf8")
  } catch {
    // No readable config: parseContextPolicy sees no section and stays inert.
  }
  let policySection: unknown
  if (configText !== undefined) {
    try {
      const parsed: unknown = JSON.parse(configText)
      policySection =
        parsed && typeof parsed === "object" && !Array.isArray(parsed)
          ? (parsed as Record<string, unknown>).context
          : undefined
    } catch {
      policySection = configText
    }
  }
  model.contextPolicy = parseContextPolicy(policySection, () => {})
  const measured = measureFill(input.messages, input.model)
  model.contextFill = measured.percent === null ? { ...UNKNOWN_FILL } : measured

  model.updatedAt = Date.now()
  return model
}

export default Plugin.define({
  id: "apg.status",
  setup(ctx) {
    type SidebarUiState = {
      openSection: "now" | "next" | "later"
      doneOpen: boolean
      selectedId?: string
    }
    // One cached view in ephemeral storage memory: survives plugin reloads and
    // is shared by both slots, beside the per-session UI state.
    const [model, setModel] = ctx.storage.memory<{
      view: Awaited<ReturnType<typeof buildSidebarModel>>
      sessions: Record<string, SidebarUiState>
    }>("apg.status", {
      initial: {
        view: {
          project: "",
          buckets: { later: 0, next: 0, now: 0, doing: 0, done: 0 },
          sections: {
            done: { count: 0, rows: [] },
            now: { count: 0, rows: [] },
            next: { count: 0, rows: [] },
            later: { count: 0, rows: [] },
          },
          phases: [],
          plan: { phases: 0, tasks: 0, done: 0 },
          feedback: { open: 0, actioned: 0, resolved: 0 },
          planned: 0,
          verify: "unknown",
          contextFill: { ...UNKNOWN_FILL },
          contextPolicy: parseContextPolicy(undefined, () => {}),
          error: "",
          updatedAt: 0,
        },
        sessions: {},
      },
    })

    let shownSession: string | undefined
    let cachedSession: string | undefined
    let refreshing = false
    let refreshedAt = 0

    // One in-flight read, throttled so a burst of session events cannot open
    // the graph on every tool call. A session switch always bypasses the
    // throttle so a new sidebar is not left showing the previous view.
    const refresh = async (sessionID: string | undefined) => {
      if (!sessionID) return
      const session = ctx.data.session.get(sessionID)
      const directory = session?.location.directory
      if (!directory) return
      syncUi(sessionID)
      const switching = sessionID !== cachedSession
      if (refreshing || (!switching && Date.now() - refreshedAt < 2000)) return
      refreshing = true
      try {
        // The footer context bar's inputs: the session's messages, and its
        // model catalogue entry (its own selection, else the newest assistant
        // step's model) carrying `limit.context`. Any unavailable reading
        // leaves the fill unknown, never zero.
        let messages: ReturnType<typeof ctx.data.session.message.list> | undefined
        let modelInfo: ModelLike | null = null
        try {
          messages = ctx.data.session.message.list(sessionID)
          let ref = session?.model
          if (!ref) {
            for (let index = messages.length - 1; index >= 0; index--) {
              const message = messages[index]
              if (message?.type === "assistant") {
                ref = message.model
                break
              }
            }
          }
          if (ref) {
            const listed = ctx.data.location.model.list(session?.location) ?? []
            modelInfo =
              listed.find(
                (candidate) =>
                  candidate.id === ref.id && candidate.providerID === ref.providerID,
              ) ?? null
          }
        } catch {
          // An unavailable session/message/model read keeps the fill unknown.
        }
        const view = await buildSidebarModel({ sessionID, directory, messages, model: modelInfo })
        await setModel((draft) => {
          draft.view = view
        })
        cachedSession = sessionID
      } catch (e) {
        await setModel((draft) => {
          draft.view.error = e instanceof Error ? e.message : String(e)
        })
      } finally {
        refreshing = false
        refreshedAt = Date.now()
      }
    }

    // Session activity refreshes the view; the poll is the conservative
    // fallback for changes that raise no session event.
    const unsubscribes = (
      ["session.execution.succeeded", "session.tool.called", "session.idle"] as const
    ).map((type) => ctx.data.on(type, () => void refresh(shownSession)))
    const timer = setInterval(() => void refresh(shownSession), 30_000)

    // The open Now/Next/Later section: one at a time, Next open by default.
    const [openSection, setOpenSectionSignal] = createSignal<"now" | "next" | "later">("next")
    // Done's own expand toggle, independent of the Now/Next/Later accordion.
    const [doneOpen, setDoneOpenSignal] = createSignal(false)
    // The selected sidebar item's id; its details dialog renders from the row
    // model alone.
    const [selectedId, setSelectedIdSignal] = createSignal<string | undefined>(undefined)
    // The UI state lives in session storage memory, keyed by the shown session,
    // so it survives the refresh throttle and a session switch while the
    // signals keep the render reactive.
    let stateSession: string | undefined
    const persistUi = () => {
      const sessionID = stateSession ?? shownSession
      if (!sessionID) return
      const state: SidebarUiState = {
        openSection: openSection(),
        doneOpen: doneOpen(),
        selectedId: selectedId(),
      }
      setModel((draft) => {
        if (!draft.sessions) draft.sessions = {}
        draft.sessions[sessionID] = state
      })
    }
    const syncUi = (sessionID: string | undefined) => {
      if (!sessionID || sessionID === stateSession) return
      stateSession = sessionID
      const stored = model.sessions?.[sessionID]
      setOpenSectionSignal(stored?.openSection ?? "next")
      setDoneOpenSignal(stored?.doneOpen ?? false)
      setSelectedIdSignal(stored?.selectedId)
    }
    const setOpenSection = (section: "now" | "next" | "later") => {
      setOpenSectionSignal(section)
      persistUi()
    }
    const toggleDoneOpen = () => {
      setDoneOpenSignal((expanded) => !expanded)
      persistUi()
    }
    const setSelectedId = (id: string | undefined) => {
      setSelectedIdSignal(id)
      persistUi()
    }
    const rowById = (view: Awaited<ReturnType<typeof buildSidebarModel>>, id: string) =>
      [view.sections.done, view.sections.now, view.sections.next, view.sections.later]
        .flatMap((section) => section.rows)
        .find((row) => row.id === id)
    const closeDialog = () => {
      setSelectedId(undefined)
      ctx.ui?.dialog?.clear?.()
    }
    // Selecting a row opens the host dialog overlay; its content derives only
    // from the selected row and closing returns to the sidebar.
    const openDialog = (id: string) => {
      setSelectedId(id)
      ctx.ui?.dialog?.show?.(
        () => {
          const view = model.view
          const selected = selectedId()
          const row = selected ? rowById(view, selected) : undefined
          if (!row) return <box />
          const percent = row.percent === null ? "~" : `${row.percent}%`
          const subLines = [row.stageLine, row.phaseLine, row.taskLine, row.feedbackLine].filter(Boolean)
          return (
            <box>
              <text>{`id: ${row.id}`}</text>
              <text>{`kind: ${row.kind}`}</text>
              <text>{`state: ${row.state}`}</text>
              <text>{`blocked: ${row.blocked}`}</text>
              <text>{`reason: ${row.reason}`}</text>
              <text>{`percent: ${percent}`}</text>
              {subLines.map((subLine) => (
                <text>{subLine}</text>
              ))}
              {row.body.split("\n").map((line) => (
                <text>{line}</text>
              ))}
              <text onMouseDown={closeDialog}>Close</text>
            </box>
          )
        },
        () => setSelectedId(undefined),
      )
    }
    // The doing row's highlight is the host theme's own closest-to-orange token
    // (never a fixed hex colour); no theme leaves the row unhighlighted.
    const doingColor = closestToOrange(ctx.theme) as string | undefined
    // Picks the host theme's colour token closest to a target RGB and returns
    // that token's own value (a host string or RGBA, never a fixed hex literal).
    const closestColor = (target: [number, number, number]): string | undefined => {
      let best: { value: unknown; distance: number } | undefined
      const seen = new WeakSet<object>()
      const visit = (value: unknown, depth: number): void => {
        if (value === null || value === undefined || depth > 4) return
        if (value === "") return
        const isObject = typeof value === "object"
        if (isObject) {
          if (seen.has(value)) return
          seen.add(value)
        }
        if (typeof value === "string" || isObject) {
          const rgb = themeColorRgb(value)
          if (rgb) {
            const distance =
              (rgb[0] - target[0]) ** 2 + (rgb[1] - target[1]) ** 2 + (rgb[2] - target[2]) ** 2
            if (!best || distance < best.distance) best = { value, distance }
            return
          }
        }
        if (isObject) {
          for (const child of Array.isArray(value) ? value : Object.values(value as Record<string, unknown>)) {
            visit(child, depth + 1)
          }
        }
      }
      visit(ctx.theme, 0)
      return best?.value as string | undefined
    }
    // The footer context bar's band colours: the host theme's closest token to
    // green, amber, red and a neutral grey (never fixed hex literals).
    const contextColor = {
      green: closestColor([0, 200, 0]),
      amber: closestColor([255, 191, 0]),
      red: closestColor([220, 40, 40]),
      neutral: closestColor([128, 128, 128]),
    }
    const renderRow = (
      row: Awaited<ReturnType<typeof buildSidebarModel>>["sections"]["done"]["rows"][number],
      now = false,
    ) => {
      const parts = [row.id]
      if (now) parts.push(row.percent === null ? "~" : `(${row.percent}%)`)
      if (row.childCount > 0) parts.push(`(${row.childCount})`)
      if (row.blockedMarker) parts.push(row.blockedMarker)
      const fg = row.state === "doing" ? doingColor : undefined
      const select = () => openDialog(row.id)
      const line = parts.join(" ")
      if (!now) return <text fg={fg} onMouseDown={select}>{line}</text>
      const subLines = [row.stageLine, row.phaseLine, row.taskLine, row.feedbackLine].filter(Boolean)
      if (subLines.length === 0) return <text fg={fg} onMouseDown={select}>{line}</text>
      return (
        <box>
          <text fg={fg} onMouseDown={select}>{line}</text>
          {subLines.map((subLine) => (
            <text fg={fg} onMouseDown={select}>{subLine}</text>
          ))}
        </box>
      )
    }

    // sidebar.content: Done/Now/Next/Later top to bottom, with Now/Next/Later an
    // exclusive accordion and counted headings. Done always shows its latest
    // item (the last in the queue-ordered rows) and expands to every done item.
    ctx.ui.slot({
      append: "sidebar.content",
      render: ({ sessionID }) => {
        if (sessionID !== shownSession) {
          shownSession = sessionID
          syncUi(sessionID)
          void refresh(sessionID)
        }
        const view = model.view
        if (view.updatedAt === 0) return <text>apg status: loading…</text>
        if (view.error) return <text>{`apg status: ${view.error}`}</text>
        const open = openSection()
        const doneRows = view.sections.done.rows
        const latestDone = doneRows[doneRows.length - 1]
        return (
          <box>
            <text onMouseDown={toggleDoneOpen}>{`Done (${view.sections.done.count})`}</text>
            {doneOpen() ? doneRows.map((row) => renderRow(row)) : latestDone && renderRow(latestDone)}
            <text onMouseDown={() => setOpenSection("now")}>Now</text>
            {open === "now" && view.sections.now.rows.map((row) => renderRow(row, true))}
            <text onMouseDown={() => setOpenSection("next")}>{`Next (${view.sections.next.count})`}</text>
            {open === "next" && view.sections.next.rows.map((row) => renderRow(row))}
            <text onMouseDown={() => setOpenSection("later")}>{`Later (${view.sections.later.count})`}</text>
            {open === "later" && view.sections.later.rows.map((row) => renderRow(row))}
          </box>
        )
      },
    })

    // sidebar.footer: the context status bar. Its full width is the project's
    // hard-stop level (so a fill at `hardAtPercent` fills it), the fill is
    // coloured by the policy band (green below `lowerAtPercent`, amber to
    // `hardAtPercent` minus `hardMarginPercent`, red from there), and the label
    // is the raw window percent. An unknown reading draws an empty neutral bar
    // with no percent label.
    ctx.ui.slot({
      append: "sidebar.footer",
      render: ({ sessionID }) => {
        if (sessionID !== shownSession) {
          shownSession = sessionID
          syncUi(sessionID)
          void refresh(sessionID)
        }
        const view = model.view
        if (view.updatedAt === 0) return <text>apg …</text>
        const barWidth = 10
        const percent = view.contextFill.percent
        if (percent === null || !Number.isFinite(percent)) {
          return <text fg={contextColor.neutral}>{"░".repeat(barWidth)}</text>
        }
        const policy = view.contextPolicy
        const hardStop = policy.hardAtPercent > 0 ? policy.hardAtPercent : 100
        const filled = Math.min(barWidth, Math.max(0, Math.round((percent / hardStop) * barWidth)))
        const color =
          percent < policy.lowerAtPercent
            ? contextColor.green
            : percent < policy.hardAtPercent - policy.hardMarginPercent
              ? contextColor.amber
              : contextColor.red
        return (
          <text>
            {filled > 0 && <span style={{ fg: color }}>{"█".repeat(filled)}</span>}
            {filled < barWidth && (
              <span style={{ fg: contextColor.neutral }}>{"░".repeat(barWidth - filled)}</span>
            )}
            <span style={{ fg: color }}>{` ${percent}%`}</span>
          </text>
        )
      },
    })

    return () => {
      for (const unsubscribe of unsubscribes) unsubscribe()
      clearInterval(timer)
    }
  },
})
