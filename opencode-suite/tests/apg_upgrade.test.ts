// Unit test for `parseUpgradeAdvice` (`opencode-suite/tools/apg_upgrade.ts`):
// it selects `advice: `-prefixed trimmed stdout lines and maps the stable
// `agent-builder` / `migration-agent` names. Pure string parsing — no
// subprocess, no filesystem — so plain `bun test` runs it.
import { test, expect } from "bun:test"

import { parseUpgradeAdvice } from "../tools/apg_upgrade.ts"

/// Surrounding `apg upgrade` human output is ignored, and lines are trimmed
/// (spaces and CRLF), so only the advice lines decide the mapping.
function parses_upgrade_advice_into_the_follow_up_agents(): void {
  expect(
    parseUpgradeAdvice(
      [
        "apg upgrade: healed the layout 0.22.0 -> 0.23.0 and committed it.",
        "advice: agent-builder",
        "advice: migration-agent",
        "apg upgrade: done.",
      ].join("\n"),
    ),
  ).toEqual({ agentBuilder: true, migrationAgent: true })

  expect(parseUpgradeAdvice("  advice: agent-builder  \r\nadvice: migration-agent\r\n")).toEqual({
    agentBuilder: true,
    migrationAgent: true,
  })

  expect(parseUpgradeAdvice("apg upgrade: done.\nadvice: agent-builder\n")).toEqual({
    agentBuilder: true,
    migrationAgent: false,
  })

  // A same-version no-op carries no advice: nothing to dispatch.
  expect(parseUpgradeAdvice("apg upgrade: layout already at 0.23.0; no-op.\n")).toEqual({
    agentBuilder: false,
    migrationAgent: false,
  })
}

test("parses upgrade advice into the follow-up agents", parses_upgrade_advice_into_the_follow_up_agents)
