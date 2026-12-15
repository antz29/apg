/** @jsxImportSource @opentui/solid */
// The apg status TUI part: a live session-sidebar view of the main checkout's
// backlog queue and the current project's plan health. `apg init` installs this
// file as the plugin directory `plugins/apg_status/tui.tsx`, so the opencode
// host compiles the JSX with its OWN Solid/OpenTUI instances (never a bundled
// copy), which is what keeps the sidebar repainting.
import { Plugin } from "@opencode/plugin/tui"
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

/** The five backlog states, in queue order (`apg backlog list`'s `state` column). */
const BUCKETS = ["later", "next", "now", "doing", "done"] as const

/**
 * Builds the sidebar view for one session's directory: the five backlog bucket
 * counts from the MAIN checkout's queue (`apg backlog list`) plus the current
 * project's plan health from its branch graph — per-phase task progress, the
 * feedback tally, and the unrealized planned-node count.
 *
 * Verify health is read from that data, never assumed: `blocked` while any
 * feedback item is open/actioned or any planned code node is still unrealized
 * (the plan's own verify gate refuses both), `ready` once the branch has a plan
 * with nothing pending, and `unknown` where there is no change-set in scope
 * (e.g. the main checkout). The slots render the one cached view; `updatedAt` 0
 * means not loaded.
 */
export async function buildSidebarModel(input: {
  sessionID: string
  directory: string
}): Promise<{
  project: string
  buckets: { later: number; next: number; now: number; doing: number; done: number }
  phases: { number: number; title: string; status: string; complete: boolean; tasks: number; done: number }[]
  plan: { phases: number; tasks: number; done: number }
  feedback: { open: number; actioned: number; resolved: number }
  planned: number
  verify: "ready" | "blocked" | "unknown"
  error: string
  updatedAt: number
}> {
  const { sessionID, directory } = input
  const model = {
    project: "",
    buckets: { later: 0, next: 0, now: 0, doing: 0, done: 0 },
    phases: [] as { number: number; title: string; status: string; complete: boolean; tasks: number; done: number }[],
    plan: { phases: 0, tasks: 0, done: 0 },
    feedback: { open: 0, actioned: 0, resolved: 0 },
    planned: 0,
    verify: "unknown" as "ready" | "blocked" | "unknown",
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
  if (listedLines[0]?.trimEnd() !== "id\tkind\tstate\tblocked\treason\tbody") {
    model.error = listed
  } else {
    for (const row of listedLines) {
      const state = row.split("\t")[2]
      if (state && (BUCKETS as readonly string[]).includes(state)) {
        model.buckets[state as (typeof BUCKETS)[number]] += 1
      }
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
  const taskByPhase = new Map<number, { tasks: number; done: number }>()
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
          const tally = taskByPhase.get(key) ?? { tasks: 0, done: 0 }
          tally.tasks += 1
          if (status === "done" || status === "cancelled") tally.done += 1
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
  model.updatedAt = Date.now()
  return model
}

export default Plugin.define({
  id: "apg.status",
  setup(ctx) {
    // One cached view in ephemeral storage memory: survives plugin reloads and
    // is shared by both slots.
    const [model, setModel] = ctx.storage.memory<{ view: Awaited<ReturnType<typeof buildSidebarModel>> }>("apg.status", {
      initial: {
        view: {
          project: "",
          buckets: { later: 0, next: 0, now: 0, doing: 0, done: 0 },
          phases: [],
          plan: { phases: 0, tasks: 0, done: 0 },
          feedback: { open: 0, actioned: 0, resolved: 0 },
          planned: 0,
          verify: "unknown",
          error: "",
          updatedAt: 0,
        },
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
      const directory = ctx.data.session.get(sessionID)?.location.directory
      if (!directory) return
      const switching = sessionID !== cachedSession
      if (refreshing || (!switching && Date.now() - refreshedAt < 2000)) return
      refreshing = true
      try {
        const view = await buildSidebarModel({ sessionID, directory })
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

    // sidebar.content: the five backlog buckets, the project's per-phase plan
    // progress, and verify/feedback health.
    ctx.ui.slot({
      append: "sidebar.content",
      render: ({ sessionID }) => {
        if (sessionID !== shownSession) {
          shownSession = sessionID
          void refresh(sessionID)
        }
        const view = model.view
        if (view.updatedAt === 0) return <text>apg status: loading…</text>
        if (view.error) return <text>{`apg status: ${view.error}`}</text>
        const completePhases = view.phases.filter((phase) => phase.complete).length
        return (
          <box>
            <text>{`apg · ${view.project}`}</text>
            <text>{`later ${view.buckets.later} · next ${view.buckets.next} · now ${view.buckets.now}`}</text>
            <text>{`doing ${view.buckets.doing} · done ${view.buckets.done}`}</text>
            <text>{`plan ${completePhases}/${view.plan.phases} phases complete · ${view.plan.done}/${view.plan.tasks} tasks`}</text>
            {view.phases.map((phase) => (
              <text>{`  phase ${phase.number} ${phase.done}/${phase.tasks}${phase.complete ? " ✓" : ""}`}</text>
            ))}
            <text>{`verify ${view.verify} · ${view.planned} planned left`}</text>
            <text>{`feedback ${view.feedback.open} open · ${view.feedback.actioned} actioned · ${view.feedback.resolved} resolved`}</text>
          </box>
        )
      },
    })

    // sidebar.footer: the one-line summary.
    ctx.ui.slot({
      append: "sidebar.footer",
      render: ({ sessionID }) => {
        if (sessionID !== shownSession) {
          shownSession = sessionID
          void refresh(sessionID)
        }
        const view = model.view
        if (view.updatedAt === 0) return <text>apg …</text>
        return (
          <text>{`apg · next ${view.buckets.next} · doing ${view.buckets.doing} · plan ${view.plan.done}/${view.plan.tasks} · ${view.verify}`}</text>
        )
      },
    })

    return () => {
      for (const unsubscribe of unsubscribes) unsubscribe()
      clearInterval(timer)
    }
  },
})
