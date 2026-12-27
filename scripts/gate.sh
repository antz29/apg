#!/usr/bin/env bash
#
# scripts/gate.sh — the repo done-gate as ONE command.
#
# WHY THIS EXISTS
# The agent permission grants are deny-by-default and forbid chaining, so the
# gate (fmt -> clippy -> build -> test) would otherwise be N separate
# calls with nothing enforcing that all of them ran. A cargo alias cannot wrap
# a sequence: an alias value is a cargo subcommand, and arbitrary-command
# aliases are an unimplemented proposal (rust-lang/cargo#6575). `make`/`just`
# would add a tool dependency this repo does not need.
#
# OWNERSHIP
# The gate is granted run-only as an exact bash pattern to the scaffolded
# agents — they may RUN it but not edit it. `build-implementer` owns
# `scripts/**` and is the one agent that may change a step, so the sequence
# cannot be rewritten beneath any other agent that is running it.
#
# USAGE
#   scripts/gate.sh          # actionlint, Formula ruby -c, shell -n, fmt --check,
#                            # build budget, clippy, build, test --lib, suite deps,
#                            # suite tsc --noEmit, bun test, node --test
#   scripts/gate.sh --e2e    # ... then the e2e tier's HERMETIC selection: the
#                            #     per-binary runner scripts/test-e2e.sh skipping
#                            #     every scenario that needs a per-language
#                            #     frontend or the pinned-scale rescan, AND the
#                            #     opencode-suite boundary e2e (scratch /tmp
#                            #     repos only, never a real project)
#   scripts/gate.sh --e2e-full
#                            # ... then the COMPLETE e2e tier: the same runner
#                            #     with NO --exclude (the real-frontend
#                            #     acceptance scans and the pinned-scale rescan
#                            #     included), AND the opencode-suite boundary e2e
#   scripts/gate.sh --reclaim
#                            # the manual form of the build-budget reclaim: remove
#                            #     the checkout's derived build trees (the main
#                            #     checkout's target/ plus the eight src/<lib>/target
#                            #     roots), refusing when the caller exported
#                            #     CARGO_TARGET_DIR
#   scripts/gate.sh --reclaim --selftest
#                            # the same removal against a throwaway tree under
#                            #     the gitignored apg/.scratch/reclaim-selftest/
#
# BUILD BUDGET (the default, --e2e and --e2e-full run all include it)
# Before the first compiling cargo step (`cargo clippy`) the gate measures the
# checkout's derived build trees — the same reclaim set: the main checkout's
# target/ plus the eight src/{rustlib,structlib,pylib,cobollib,pslib,agentlib,
# terraformlib,biceplib}/target roots — and, when that output exceeds the
# budget, reclaims it
# automatically through the same path as `--reclaim`, then continues. The
# budget defaults to 10 GiB (10737418240 bytes) and is overridden only through
# the environment variable APG_GATE_BUILD_BUDGET (a byte size: a plain integer
# or a K/M/G binary suffix); there is no CLI flag. A non-empty invalid value
# fails the gate closed, with a named error, before any build step. An exported
# non-empty CARGO_TARGET_DIR still means an explicitly pointed target root: the
# automatic step then does nothing and `--reclaim` refuses with a named error,
# so nothing is deleted. `--reclaim` is the manual form of the same removal
# path — not the only way it runs.
#
# E2E SELECTION (why --e2e excludes what it excludes)
# Hermetic means the built `apg` binary alone: its bundled structural scanner
# (`structfrontend`), its bundled agent frontend (`agentfrontend`),
# `touch_db`/`scan_checkout` payload fixtures, git, node/plan/review/artifacts
# and the suite boundary e2e. A scenario is therefore excluded from `--e2e`
# when it needs one of the ten per-language frontends (`gofrontend`,
# `javafrontend`, `cppfrontend`, `rustfrontend`, `tsfrontend`,
# `csharpfrontend`, `pyfrontend`, `cobolfrontend`, `sqlfrontend`,
# `psfrontend`) — a fixture carrying that language's sources (every installed
# frontend runs on the flagless whole-base scan) — or when it is the pinned-scale
# 50k-file one-file-rescan acceptance. HERMETIC_E2E_EXCLUDES below holds one
# entry per scenario, never a glob: an unclassified NEW test therefore runs
# in BOTH modes until it is classified there.
#
# Every run, green or red, ends with a summary: one line per step of the run's
# mode, in order — passed, failed, skipped (by its own condition), or not run.
#
# Two steps reach file types no cargo/JS suite parses: `actionlint` validates
# every `.github/workflows/*.yml`, and `ruby -c` syntax-checks each
# `Formula/*.rb` (per file). `ruby` is a system interpreter, so that step hard-
# fails. `actionlint` is a dev-machine tool (e.g. /opt/homebrew/bin/actionlint),
# NOT a repo dependency, so an absent `actionlint` SKIPS the workflow step with
# a loud warning rather than blocking every agent's gate; install it to get the
# check. The step runs with `-shellcheck=` because actionlint's shellcheck
# integration depends on another ambient binary, so the same tree would pass or
# fail per machine; the workflow structure, expressions and YAML are what this
# gate validates (embedded-script style stays a review concern). The shell
# step parses (`-n`, never executes) `install.sh` and every `scripts/*.sh` with
# the shell its first-line shebang names — `sh` for `#!/bin/sh`, `bash` for a
# bash shebang — and fails on any other shebang, naming the file. The
# `opencode-suite/node_modules` bootstrap checks every dependency
# `opencode-suite/package.json` declares (`dependencies` and `devDependencies`)
# for presence under `opencode-suite/node_modules` and installs from the
# committed `opencode-suite/bun.lock` (`--frozen-lockfile`) when any declared
# dependency is missing — the cold path of a fresh worktree and a partial
# `node_modules` alike — and skips the install when all are present, so
# gate-time network exposure is bounded to an absent or incomplete tree. The
# type-check step then runs the suite-local `tsc --noEmit -p tsconfig.json`
# (typescript 5.9.3 from `opencode-suite/node_modules`, never bunx/npx or
# src/tslib's).
#
# `cargo test --lib` here is the repo's DEFAULT suite: the lib target's unit+int
# tiers only, seconds-fast. It links no test target under `tests/`, so the e2e
# crates are never built by the default step; `cargo clippy --all-targets` above
# is unchanged and still type-checks every target, and `--e2e` runs
# `scripts/test-e2e.sh` (or `cargo test-e2e` on its own). The runner builds
# every `*_e2e` binary once and runs each as its own process under a bounded
# pool: E2E_JOBS concurrent binaries (default min(8, CPU cores)) at
# E2E_THREADS libtest threads each (default 4, the documented `cargo test-e2e`
# alias value), heavy binaries (splice_e2e) capped lower; many concurrent
# `db.lbug` opens have been observed to flake with LadybugDB `Mmap ... failed`.
set -euo pipefail

cd "$(dirname "$0")/.."

# The caller's CARGO_TARGET_DIR, captured before the gate resolves and exports
# its own: `--reclaim`'s predicate is about what the caller pointed at, never
# the build tree the gate itself uses.
CALLER_TARGET_DIR="${CARGO_TARGET_DIR:-}"

# --- reclaim: remove the checkout's derived build trees ----------------------
#
# `cargo build` writes one target root per checkout — the main checkout's
# target/, plus the eight standalone crates' crate-local roots — and nothing
# cleans it. `--reclaim` removes only those default-derived roots. The pinned
# predicate: it refuses, with a named error and nothing deleted, when the
# CALLER exported a non-empty CARGO_TARGET_DIR — an explicitly pointed target
# root is never auto-reclaimed — and it takes no root argument and makes no
# inside/outside-the-checkout comparison. The tracked tree, apg/layers/** and
# apg/.trans are never touched.

# The main checkout root, from `git rev-parse --git-common-dir` (which names
# the main checkout's .git even from a linked worktree).
reclaim_root() {
  local common
  common=$(git rev-parse --git-common-dir) || return 1
  (cd "$(dirname "$common")" && pwd)
}

# The derived build trees of a checkout root, one per line: its target/ plus
# the eight standalone crates' crate-local roots.
reclaim_paths() {
  printf '%s\n' "$1/target"
  for crate in rustlib structlib pylib cobollib pslib agentlib terraformlib biceplib; do
    printf '%s/src/%s/target\n' "$1" "$crate"
  done
}

# Remove every derived build tree of a checkout root — the one code path plain
# `--reclaim` and `--selftest` both run.
reclaim_remove() {
  local path
  reclaim_paths "$1" | while IFS= read -r path; do
    rm -rf -- "$path"
  done
}

# The `--selftest` branch: self-provision a throwaway checkout tree under the
# gitignored apg/.scratch/reclaim-selftest/, prove the refusal and the removal
# against it, and leave the real checkout root untouched.
reclaim_selftest() {
  local scratch="$PWD/apg/.scratch/reclaim-selftest" refusal dirty result holder stalepid
  printf 'reclaim selftest: scratch root %s\n' "$scratch"

  # Repopulate the scratch checkout's derived build trees from nothing: the
  # target/, frontend staging, e2e-log and eight crate roots a real build leaves.
  selftest_populate() {
    local c
    rm -rf -- "$scratch"
    mkdir -p "$scratch/target/debug/frontends" "$scratch/target/release/frontends" "$scratch/target/e2e-logs"
    : >"$scratch/target/debug/frontends/probe"
    : >"$scratch/target/e2e-logs/probe"
    for c in rustlib structlib pylib cobollib pslib agentlib terraformlib biceplib; do
      mkdir -p "$scratch/src/$c/target"
      : >"$scratch/src/$c/target/probe"
    done
  }

  # `du -sk` counts allocated blocks, so zero-byte probes measure 0 KiB and can
  # never exceed a tiny budget: write real payload so an over-budget run is
  # genuinely over the ceiling.
  selftest_payload() {
    local c
    dd if=/dev/zero of="$scratch/target/debug/frontends/payload" bs=1024 count=64 2>/dev/null
    for c in rustlib structlib pylib cobollib pslib agentlib terraformlib biceplib; do
      dd if=/dev/zero of="$scratch/src/$c/target/payload" bs=1024 count=4 2>/dev/null
    done
  }

  # Before any rm: every resolved path must sit under the scratch root.
  selftest_assert_under() {
    local p
    while IFS= read -r p; do
      case "$p" in
        "$scratch"/*) ;;
        *)
          printf 'reclaim selftest: FAIL — resolved path %s is outside %s\n' "$p" "$scratch" >&2
          return 1
          ;;
      esac
    done < <(reclaim_paths "$scratch")
  }

  selftest_assert_gone() {
    local p
    while IFS= read -r p; do
      [ ! -e "$p" ] || {
        printf 'reclaim selftest: FAIL — %s: %s survived the reclaim\n' "$1" "$p" >&2
        return 1
      }
    done < <(reclaim_paths "$scratch")
  }

  selftest_assert_present() {
    local p
    while IFS= read -r p; do
      [ -e "$p" ] || {
        printf 'reclaim selftest: FAIL — %s: %s was deleted\n' "$1" "$p" >&2
        return 1
      }
    done < <(reclaim_paths "$scratch")
  }

  selftest_populate
  selftest_assert_under

  # Point the identical reclaim code path at the scratch checkout, so no bug in
  # this self-test can reach the real checkout root.
  reclaim_root() { printf '%s\n' "$scratch"; }

  # The pinned refusal, against the still-populated scratch tree: a
  # caller-exported CARGO_TARGET_DIR deletes nothing.
  CALLER_TARGET_DIR="$scratch/target"
  if refusal=$(reclaim 2>&1); then
    printf 'reclaim selftest: FAIL — the exported-CARGO_TARGET_DIR refusal did not fire\n' >&2
    return 1
  fi
  CALLER_TARGET_DIR=
  [ -d "$scratch/target/debug/frontends" ] || {
    printf 'reclaim selftest: FAIL — the refused run deleted the scratch tree\n' >&2
    return 1
  }
  printf 'reclaim selftest: refused as expected: %s\n' "$refusal"

  # The real removal, over the scratch tree.
  reclaim
  selftest_assert_gone "plain reclaim"

  # 1. Over budget: a tiny valid budget auto-reclaims every scratch build path.
  selftest_populate
  selftest_payload
  selftest_assert_under
  CALLER_TARGET_DIR=
  APG_GATE_BUILD_BUDGET=1K
  if ! enforce_build_budget "$scratch"; then
    printf 'reclaim selftest: FAIL — the over-budget run returned non-zero\n' >&2
    return 1
  fi
  selftest_assert_gone "over-budget auto-reclaim"
  printf 'reclaim selftest: PASS — over-budget auto-reclaim removed every scratch build path\n'

  # 2. The critical-section lock is released after that run.
  [ ! -e "$scratch/apg/.trans/build-budget.lock" ] || {
    printf 'reclaim selftest: FAIL — the build-budget lock survived the auto-reclaim\n' >&2
    return 1
  }
  printf 'reclaim selftest: PASS — the build-budget lock is absent after the auto-reclaim\n'

  # 3a. A live foreign holder: the lock is held across measure and reclaim, so
  #     the run refuses with the named error and deletes nothing.
  selftest_populate
  selftest_payload
  selftest_assert_under
  APG_GATE_BUILD_BUDGET=1K
  sleep 30 &
  holder=$!
  mkdir -p "$scratch/apg/.trans/build-budget.lock"
  printf '%s\n' "$holder" >"$scratch/apg/.trans/build-budget.lock/pid"
  if ! result=$(enforce_build_budget "$scratch" 2>&1); then
    case "$result" in
      *"held by live pid $holder"*) ;;
      *)
        kill "$holder" 2>/dev/null || true
        wait "$holder" 2>/dev/null || true
        rm -rf -- "$scratch/apg/.trans/build-budget.lock"
        printf 'reclaim selftest: FAIL — the live-holder refusal did not name pid %s: %s\n' "$holder" "$result" >&2
        return 1
        ;;
    esac
  else
    kill "$holder" 2>/dev/null || true
    wait "$holder" 2>/dev/null || true
    rm -rf -- "$scratch/apg/.trans/build-budget.lock"
    printf 'reclaim selftest: FAIL — a live foreign lock holder was not refused\n' >&2
    return 1
  fi
  kill "$holder" 2>/dev/null || true
  wait "$holder" 2>/dev/null || true
  rm -rf -- "$scratch/apg/.trans/build-budget.lock"
  selftest_assert_present "live-holder refusal"
  printf 'reclaim selftest: PASS — live foreign lock holder %s refused the run and deleted nothing\n' "$holder"

  # 3b. A stale holder (dead PID): the lock is broken and the paths reclaimed.
  selftest_populate
  selftest_payload
  selftest_assert_under
  APG_GATE_BUILD_BUDGET=1K
  sh -c 'exit 0' &
  stalepid=$!
  wait "$stalepid" 2>/dev/null || true
  mkdir -p "$scratch/apg/.trans/build-budget.lock"
  printf '%s\n' "$stalepid" >"$scratch/apg/.trans/build-budget.lock/pid"
  if ! enforce_build_budget "$scratch"; then
    printf 'reclaim selftest: FAIL — a stale lock holder was not broken\n' >&2
    return 1
  fi
  selftest_assert_gone "stale-holder reclaim"
  [ ! -e "$scratch/apg/.trans/build-budget.lock" ] || {
    printf 'reclaim selftest: FAIL — the broken stale lock was left behind\n' >&2
    return 1
  }
  printf 'reclaim selftest: PASS — stale lock holder %s was broken and the paths reclaimed\n' "$stalepid"

  # 4. Under budget: the run leaves every scratch build path intact.
  selftest_populate
  selftest_payload
  selftest_assert_under
  APG_GATE_BUILD_BUDGET=8000000000G
  if ! enforce_build_budget "$scratch"; then
    printf 'reclaim selftest: FAIL — the under-budget run returned non-zero\n' >&2
    return 1
  fi
  selftest_assert_present "under-budget run"
  printf 'reclaim selftest: PASS — under-budget run left every scratch build path intact\n'

  # 5. Invalid APG_GATE_BUILD_BUDGET: fail closed, measure and delete nothing.
  selftest_populate
  selftest_payload
  selftest_assert_under
  APG_GATE_BUILD_BUDGET=1.5G
  if result=$(enforce_build_budget "$scratch" 2>&1); then
    printf 'reclaim selftest: FAIL — an invalid APG_GATE_BUILD_BUDGET did not fail closed\n' >&2
    return 1
  fi
  case "$result" in
    *"is not a byte size"*) ;;
    *)
      printf 'reclaim selftest: FAIL — the invalid-budget refusal did not name the value: %s\n' "$result" >&2
      return 1
      ;;
  esac
  selftest_assert_present "invalid-budget refusal"
  printf 'reclaim selftest: PASS — invalid APG_GATE_BUILD_BUDGET failed closed and deleted nothing\n'

  # 6. Exported CARGO_TARGET_DIR: the enforce path refuses and deletes nothing.
  selftest_populate
  selftest_payload
  selftest_assert_under
  APG_GATE_BUILD_BUDGET=1K
  CALLER_TARGET_DIR="$scratch/target"
  if ! enforce_build_budget "$scratch"; then
    CALLER_TARGET_DIR=
    printf 'reclaim selftest: FAIL — the exported-target enforce path returned non-zero\n' >&2
    return 1
  fi
  CALLER_TARGET_DIR=
  selftest_assert_present "exported-target refusal"
  printf 'reclaim selftest: PASS — exported CARGO_TARGET_DIR refused the enforce path and deleted nothing\n'

  APG_GATE_BUILD_BUDGET=
  CALLER_TARGET_DIR=

  # The tracked tree (git status --porcelain), the durable layers and the scan
  # fact store stay untouched.
  dirty=$(git status --porcelain -- apg/.scratch apg/layers apg/.trans)
  if [ -n "$dirty" ]; then
    printf 'reclaim selftest: FAIL — the selftest dirtied the tracked tree:\n%s\n' "$dirty" >&2
    return 1
  fi
  rm -rf -- "$scratch"

  printf 'reclaim selftest: PASS\n'
}

reclaim() {
  local root
  case "${1:-}" in
    '') ;;
    --selftest)
      reclaim_selftest
      return
      ;;
    *)
      printf 'gate: --reclaim accepts no argument (got %s)\n' "$1" >&2
      return 2
      ;;
  esac
  if [ -n "$CALLER_TARGET_DIR" ]; then
    printf 'gate: refusing to reclaim build trees: CARGO_TARGET_DIR is exported and non-empty (%s) — an explicitly pointed target root is never auto-reclaimed; unset it to reclaim the default checkout root\n' "$CALLER_TARGET_DIR" >&2
    return 1
  fi
  root=$(reclaim_root) || return 1
  reclaim_remove "$root"
}

# --- build budget: the pre-build disk ceiling -------------------------------
#
# The first compiling step stops before it starts when the derived build tree
# exceeds the budget, so a runaway target/ cannot silently fill the disk. The
# budget is bytes: 10 GiB by default, overridable only through
# APG_GATE_BUILD_BUDGET — a plain integer or a binary K/M/G suffix, either
# case. A non-empty value that is not a byte size fails closed (a named error
# and a non-zero return) rather than falling back to the default, so the caller
# stops before any build step. There is deliberately no CLI flag, and
# CARGO_TARGET_DIR is not a config surface.
build_budget() {
  local raw digits mult max
  raw=${APG_GATE_BUILD_BUDGET:-}
  if [ -z "$raw" ]; then
    printf '%s\n' 10737418240
    return 0
  fi
  case "$raw" in
    *[kK]) digits=${raw%?}; mult=1024; max=9007199254740991 ;;
    *[mM]) digits=${raw%?}; mult=1048576; max=8796093022207 ;;
    *[gG]) digits=${raw%?}; mult=1073741824; max=8589934591 ;;
    *) digits=$raw; mult=1; max=9223372036854775807 ;;
  esac
  case "$digits" in
    '' | *[!0-9]*) digits= ;;
  esac
  # Leading zeros are legal but must not inflate the length-based overflow guard.
  while [ "${digits#0}" != "$digits" ]; do digits=${digits#0}; done
  if [ -z "$digits" ]; then
    printf 'gate: APG_GATE_BUILD_BUDGET=%s is not a byte size (expected a positive integer, optionally with a K/M/G binary suffix)\n' "$raw" >&2
    return 1
  fi
  if [ "${#digits}" -gt "${#max}" ] || { [ "${#digits}" -eq "${#max}" ] && [ "$digits" \> "$max" ]; }; then
    printf 'gate: APG_GATE_BUILD_BUDGET=%s is out of range (the byte count overflows a 64-bit integer)\n' "$raw" >&2
    return 1
  fi
  printf '%s\n' "$((10#$digits * mult))"
}

# The derived build tree's total size in bytes: the reclaim_paths set summed
# with a portable `du -sk` (KiB x 1024), a missing path counting as zero so a
# first-ever build reads as under budget. An empty root is a zero-byte set.
build_used_bytes() {
  local root=${1:-} path kib total=0
  if [ -z "$root" ]; then
    printf '0\n'
    return 0
  fi
  while IFS= read -r path; do
    [ -e "$path" ] || continue
    kib=$(du -sk "$path" 2>/dev/null) || kib=
    kib=${kib%%[!0-9]*}
    total=$((total + ${kib:-0} * 1024))
  done < <(reclaim_paths "$root")
  printf '%s\n' "$total"
}

# Take the cross-process lock that serialises the build-budget measure+reclaim
# critical section, under the checkout root's gitignored apg/.trans/ (shared by
# every worktree, never the tracked tree). The lock is an atomically-`mkdir`ed
# directory holding the acquiring shell's PID: portable, because flock(1) is
# absent on macOS. Contention is resolved by the recorded PID — this same shell
# re-enters successfully, a dead holder's stale lock is removed and retried, and
# a live holder is waited on for a few seconds before a named error — so no
# invocation can deadlock or spin forever. Returns 0 on acquisition, non-zero
# (with the sole diagnostic) on failure.
build_budget_lock() {
  local root lock parent pid waited=0 empty=0
  root=${1:-}
  if [ -z "$root" ]; then
    printf 'gate: build_budget_lock needs the checkout root\n' >&2
    return 1
  fi
  lock="$root/apg/.trans/build-budget.lock"
  parent=${lock%/*}
  mkdir -p "$parent" || {
    printf 'gate: cannot create the build-budget lock directory %s\n' "$parent" >&2
    return 1
  }
  while :; do
    if mkdir "$lock" 2>/dev/null; then
      printf '%s\n' "$$" >"$lock/pid"
      return 0
    fi
    pid=
    if [ -f "$lock/pid" ]; then
      IFS= read -r pid <"$lock/pid" || pid=
    fi
    if [ "$pid" = "$$" ]; then
      # Re-entrant: this shell already holds the lock; never block on itself.
      return 0
    fi
    if [ -z "$pid" ]; then
      # The acquirer has not written its PID yet; give it a moment, then treat a
      # still-empty lock as stale.
      if [ "$empty" -lt 5 ]; then
        empty=$((empty + 1))
        sleep 0.1
        continue
      fi
      rm -rf -- "$lock" 2>/dev/null || true
      waited=$((waited + 1))
    elif kill -0 "$pid" 2>/dev/null; then
      # A live foreign holder: wait a bounded few seconds, then fail loudly.
      if [ "$waited" -ge 50 ]; then
        printf 'gate: build-budget lock at %s is held by live pid %s; giving up after 5s\n' "$lock" "$pid" >&2
        return 1
      fi
      waited=$((waited + 1))
      sleep 0.1
      continue
    else
      # The holder is gone: a dead PID cannot be released, so drop the stale
      # lock and retry.
      rm -rf -- "$lock" 2>/dev/null || true
      waited=$((waited + 1))
    fi
    if [ "$waited" -ge 100 ]; then
      printf 'gate: build-budget lock at %s could not be acquired: a stale lock keeps reappearing\n' "$lock" >&2
      return 1
    fi
  done
}

# Release the build-budget lock held by THIS shell. The lock records the
# acquiring shell's PID in its pid file; only that shell may remove it, so a
# foreign or already-gone lock is left alone. Never fatal: a missing lock, a
# missing pid file or another process's pid all return success, so cleanup
# cannot fail the gate.
build_budget_unlock() {
  local root=${1:-} lock pid
  [ -n "$root" ] || return 0
  lock="$root/apg/.trans/build-budget.lock"
  [ -d "$lock" ] || return 0
  pid=
  if [ -f "$lock/pid" ]; then
    IFS= read -r pid <"$lock/pid" || pid=
  fi
  [ "$pid" = "$$" ] || return 0
  rm -rf -- "$lock" 2>/dev/null || true
  return 0
}

# The pre-build budget check, given the checkout root: refuse an explicitly
# pointed target root, take the build-budget lock, measure the derived build
# trees and, when they exceed the budget, reclaim them through the one existing
# reclaim path (which re-resolves the root and re-checks the predicate) and
# carry on. An under-budget or absent set is a no-op. A lock or budget failure
# returns non-zero before any build (fail closed). The lock is released on every
# return path here; the EXIT trap is only a second safety net.
enforce_build_budget() {
  local root=${1:-} budget used
  if [ -n "$CALLER_TARGET_DIR" ]; then
    return 0
  fi
  build_budget_lock "$root" || {
    build_budget_unlock "$root"
    return 1
  }
  budget=$(build_budget) || {
    build_budget_unlock "$root"
    return 1
  }
  used=$(build_used_bytes "$root") || {
    build_budget_unlock "$root"
    return 1
  }
  if [ "$used" -gt "$budget" ]; then
    printf "gate: derived build trees hold %s bytes, over the %s-byte build budget — reclaiming the checkout's derived build trees\n" "$used" "$budget"
    reclaim || {
      build_budget_unlock "$root"
      return 1
    }
  fi
  build_budget_unlock "$root"
  return 0
}

# The declared dependencies `opencode-suite/package.json` names (`dependencies`
# and `devDependencies`) that are absent from `opencode-suite/node_modules`,
# comma-separated on one line; empty when every declared dependency is present.
# The bootstrap step installs from `opencode-suite/bun.lock` iff this is
# non-empty, so a partial `node_modules` is never mistaken for a complete one.
suite_missing_deps() {
  node -e '
    const fs = require("fs");
    const pkg = JSON.parse(fs.readFileSync("opencode-suite/package.json", "utf8"));
    const declared = Object.keys({ ...pkg.dependencies, ...pkg.devDependencies });
    const missing = declared.filter((name) => !fs.existsSync("opencode-suite/node_modules/" + name));
    if (missing.length) console.log(missing.join(", "));
  '
}

# The run's mode: no argument is the default gate, `--e2e` appends the hermetic
# e2e selection, `--e2e-full` the complete one, and `--reclaim` removes the
# checkout's derived build trees instead of running the gate. Any other mode is
# refused.
MODE="${1:-}"
case "$MODE" in
  --reclaim)
    reclaim "${2:-}"
    exit
    ;;
  '' | --e2e | --e2e-full) ;;
  *)
    printf 'gate: unknown mode: %s (expected --e2e, --e2e-full or --reclaim)\n' "$MODE" >&2
    exit 2
    ;;
esac

# One target root per checkout: an exported CARGO_TARGET_DIR, else the main
# checkout's target/, so BIN, the cargo steps and the e2e runner all write and
# read the same build tree instead of a worktree-local one.
. scripts/target-root.sh
CARGO_TARGET_DIR=$(checkout_target_dir)
export CARGO_TARGET_DIR

BIN="$CARGO_TARGET_DIR/debug/apg"

# The run's full ordered step list, declared up front so the end-of-run summary
# can name every step — including the ones an earlier failure left not run.
STEPS=(
  "actionlint   (.github/workflows/*.yml)"
  "ruby -c   (Formula/*.rb)"
  "shell -n   (install.sh, scripts/*.sh; by shebang)"
  "cargo fmt --check   (cargo fmt fixes)"
  "build budget   (auto-reclaim when the checkout's build output exceeds APG_GATE_BUILD_BUDGET)"
  "cargo clippy --all-targets -- -D warnings"
  "cargo build"
  "cargo test --lib   (default suite: unit+int)"
  "opencode-suite deps   (bootstrap from bun.lock when any package.json dependency is missing)"
  "tsc --noEmit   (opencode-suite: suite-local typescript)"
  "bun test   (opencode-suite: bun)"
  "node --test   (src/tslib: node)"
)
if [ -n "$MODE" ]; then
  if [ "$MODE" = "--e2e" ]; then selection="hermetic"; else selection="full"; fi
  STEPS+=(
    "bash scripts/test-e2e.sh   (e2e: $selection; E2E_JOBS binaries x ${E2E_THREADS:-4} threads)"
    "bun test e2e   (opencode-suite boundary; candidate $BIN)"
  )
fi
OUTCOME=()
cur=-1

# Starting a step means the previous one passed (set -e exits on any failure).
step() {
  cur=$((cur + 1))
  printf '\n=== %s ===\n' "${STEPS[$cur]}"
}
skipped() { OUTCOME[cur]="skipped ($1)"; }

# EXIT trap: the step running at exit failed iff the exit status is non-zero;
# every step after it was not run. Re-exits with the original status.
summary() {
  local rc=$1 i outcome
  # Every exit path releases only this shell's build-budget lock; `rc` already
  # holds the status, and `|| true` keeps cleanup from changing it.
  build_budget_unlock "$(reclaim_root 2>/dev/null)" 2>/dev/null || true
  printf '\n=== gate summary ===\n'
  for i in "${!STEPS[@]}"; do
    if [ "$i" -lt "$cur" ]; then
      outcome=${OUTCOME[i]:-passed}
    elif [ "$i" -eq "$cur" ]; then
      if [ "$rc" -eq 0 ]; then outcome=${OUTCOME[i]:-passed}; else outcome="failed (exit $rc)"; fi
    else
      outcome="not run"
    fi
    printf '  %-34s %s\n' "$outcome" "${STEPS[$i]}"
  done
  exit "$rc"
}
trap 'summary "$?"' EXIT

step
if command -v actionlint >/dev/null 2>&1; then
  actionlint -shellcheck= .github/workflows/*.yml
else
  printf 'actionlint not installed — SKIPPING workflow validation (brew install actionlint)\n'
  skipped "actionlint not installed"
fi

step
for formula in Formula/*.rb; do
  ruby -c "$formula"
done

step
for f in install.sh scripts/*.sh; do
  IFS= read -r shebang <"$f" || shebang=
  case "$shebang" in
    '#!/bin/sh') sh -n "$f" ;;
    '#!/bin/bash' | '#!/usr/bin/env bash') bash -n "$f" ;;
    *)
      printf '%s: unsupported shebang %s — no syntax checker\n' "$f" "${shebang:-(none)}" >&2
      exit 1
      ;;
  esac
done

step
cargo fmt --check

step
enforce_build_budget "$(reclaim_root)"

step
cargo clippy --all-targets -- -D warnings

step
cargo build

step
cargo test --lib

step
missing_deps=$(suite_missing_deps)
if [ -z "$missing_deps" ]; then
  printf 'opencode-suite/node_modules has every package.json-declared dependency — skipping install\n'
  skipped "present"
else
  printf 'opencode-suite/node_modules is missing declared dependencies (%s) — installing from bun.lock\n' "$missing_deps"
  (cd opencode-suite && bun install --frozen-lockfile)
  OUTCOME[cur]="bootstrapped"
fi

step
(cd opencode-suite && node_modules/.bin/tsc --noEmit -p tsconfig.json)

step
(cd opencode-suite && bun test)

step
(cd src/tslib && node --test)

# The hermetic selection's exclusions (`--e2e` only; `--e2e-full` passes none).
# Each entry is `<binary>[:<libtest-name-substring>]` for scripts/test-e2e.sh.
# One entry per scenario — no prefix globs — so a newly added test joins BOTH
# modes until it is classified here (see the header's E2E SELECTION note).
HERMETIC_E2E_EXCLUDES=(
  # The seven per-language acceptance binaries: every scenario in each spawns
  # that language's frontend (cobol/cpp/csharp/ps/sql/terraform/bicep
  # respectively).
  cobol_scan_e2e
  cpp_scan_e2e
  csharp_scan_e2e
  ps_scan_e2e
  sql_scan_e2e
  terraform_scan_e2e
  bicep_scan_e2e

  # ignore_scan_e2e — every scenario spawns the real Go frontend (plus the
  # bundled structural and agent frontends) over a scratch repo.
  ignore_scan_e2e

  # main_e2e — Go fixtures: each scan spawns gofrontend.
  main_e2e:acceptance_scratch_repo_real_init_scan_burst_read_your_writes_and_session
  main_e2e:acceptance_scan_freshness_fast_path_noop_and_content_edit_fallback
  main_e2e:acceptance_scan_emits_per_phase_timing_report_with_fast_path_skip_marker
  main_e2e:forced_scan_bypasses_the_fast_path_and_the_warm_cache_on_an_unchanged_tree
  main_e2e:scan_is_checkout_independent_and_query_stays_stored
  main_e2e:scan_hygiene_excludes_git_target_and_gitignored_trees
  main_e2e:acceptance_targeted_rescan_equivalence_leaf_body_signature_rename
  main_e2e:acceptance_incremental_universe_includes_reused_facts_newer_than_local_export
  main_e2e:acceptance_cross_worktree_cache_sharing_exactness
  main_e2e:mid_sequence_dml_failure_falls_back_to_the_full_load
  main_e2e:scan_then_immediate_plan_verify_treats_the_branch_graph_as_fresh
  main_e2e:post_scan_non_session_bookkeeping_mutations_treat_the_graph_as_fresh
  main_e2e:zero_target_incremental_scan_keeps_the_agent_roster_without_duplicates
  main_e2e:delta_scan_readout_distinguishes_run_from_database_total
  # ... plus the scans that pair gofrontend with another frontend: the
  # structural claim (go+md, md+go) and the mixed Go+Python single graph.
  main_e2e:structural_scan_emits_file_node_per_tracked_file
  main_e2e:acceptance_markdown_scratch_modules_sections_and_code_types
  main_e2e:acceptance_python_mixed_language_single_graph

  # main_e2e — Java fixtures (spawned javafrontend).
  main_e2e:java_targeted_scan_is_edge_exact_against_a_full_scan
  main_e2e:java_first_targeted_scan_after_a_seeded_full_scan_compiles_no_unchanged_package
  main_e2e:java_default_package_identity_end_to_end

  # main_e2e — Rust fixtures (spawned rustfrontend) for the Cargo-project and
  # planned-node-realization scans.
  main_e2e:rust_all_manifest_discovery_nested_workspace_and_exclusions
  main_e2e:rust_nested_fqn_clean_and_unshadowed
  main_e2e:rust_default_libbin_crate_roots_are_distinct
  main_e2e:rust_multitarget_crate_fqns_are_stable
  main_e2e:planned_node_of_every_kind_realizes_on_a_full_scan
  main_e2e:planned_node_in_a_separate_cargo_project_realizes_like_the_root_crate
  main_e2e:planned_node_realizes_when_its_file_is_reused
  main_e2e:rust_edit_spawns_only_the_rust_frontend

  # main_e2e — TypeScript fixtures (spawned tsfrontend).
  main_e2e:js_only_repo_accepts_all_four_js_extensions
  main_e2e:mixed_js_ts_repo_resolves_both_directions
  main_e2e:dynamic_js_yields_only_categorised_unresolved
  main_e2e:self_scan_of_ported_tslib_produces_symbols

  # main_e2e — Python fixtures (spawned pyfrontend).
  main_e2e:acceptance_python_scratch_modules_files_and_code_types
  main_e2e:acceptance_python_resolution_and_unresolved_classification
  main_e2e:acceptance_python_incremental_graph_equivalence
  main_e2e:acceptance_python_environment_model_and_external_resolution
  main_e2e:python_language_plumbing_detection_and_availability
  main_e2e:delta_scan_reports_dropped_authored_details_and_implemented_by_edges

  # main_e2e — the pinned-scale acceptance (>50k tracked files, a 60 s
  # one-file-rescan bound): hermetic in language terms, but deliberately the
  # heavy scenario the full selection alone runs.
  main_e2e:acceptance_one_file_rescan_stays_under_the_value_threshold
  main_e2e:acceptance_cold_forced_scan_stays_under_the_value_threshold

  # splice_e2e — Rust, rust+agent, cobol, sql and ps fixture scans.
  splice_e2e:planned_node_realizes_on_the_splice_for_every_kind
  splice_e2e:realization_keeps_every_incident_edge_on_the_real_node
  splice_e2e:still_planned_node_keeps_its_node_and_edges_across_a_scan
  splice_e2e:copy_uses_edge_survives_a_splice_rescan
  splice_e2e:copy_uses_edge_survives_a_warm_full_load_reassembly
  splice_e2e:sql_uses_edge_properties_survive_splice_and_warm_reassembly
  splice_e2e:delta_cross_cut_reference_publishes_a_resolved_calls_edge
  splice_e2e:delta_retains_authored_code_target_edges_without_a_full_load
  splice_e2e:deleted_agent_definition_rescan_matches_a_full_rebuild
  splice_e2e:ps_function_to_struct_label_change_splices_like_a_full_rebuild
  splice_e2e:ps_struct_to_module_label_change_splices_like_a_full_rebuild

  # project_cmd_e2e — the three real-CLI scans/merges over Go fixtures.
  project_cmd_e2e:warm_cache_project_start_spawns_no_frontend_and_equals_a_full_scan
  project_cmd_e2e:merge_spec_only_lands_authored_rows_in_main_db
  project_cmd_e2e:project_start_and_merge_from_the_main_cli_succeed

  # The remaining real-scan scenarios over Go / md+go / rust fixtures.
  cache_e2e:cross_worktree_cached_reuse_is_repo_relative
  ingest_e2e:splice_path_is_taken_and_equals_a_full_rebuild
  plan_cmd_e2e:apply_gate_realizes_a_planned_node_in_a_separate_crate
  artifacts_e2e:forced_scan_discards_the_derived_index_and_rebuilds_it_from_scratch
  artifacts_e2e:pre_scan_write_node_lands_for_the_cold_scan_while_write_project_refuses
  progress_e2e:piped_stderr_carries_no_progress
  progress_e2e:pty_scan_keeps_progress_out_of_the_frontend_log
  progress_e2e:no_progress_flag_is_accepted_and_silent
  progress_e2e:fresh_fast_path_is_progress_silent
  progress_e2e:pty_scan_streams_one_symbol_per_node_and_a_matching_summary

  # The shared-store / incremental-reuse scenarios: each cold-scans a scratch
  # Go fixture with a real `apg scan`, so it spawns gofrontend (the D1
  # module-scaffolding pair — splice_e2e:module_scaffolding_survives_a_partial_
  # scan_that_skips_a_language and cache_e2e:module_scaffolding_covers_
  # intermediates_descendants_and_round_trips — is in-memory/temp-dir only and
  # deliberately stays in the hermetic selection).
  cache_e2e:one_store_file_shared_by_every_worktree
  cache_e2e:concurrent_writers_wait_then_fail_with_the_named_contention_error
  cache_e2e:wrong_format_marker_rebuilds_the_store_on_open
  cache_e2e:corrupt_facts_db_is_rebuilt_on_open
  cache_e2e:legacy_fact_directory_is_retired_once_and_the_toolchain_cache_survives
  cache_e2e:each_worktree_keeps_its_rows_and_units_reuse_on_the_oid_alone
  cache_e2e:scan_writes_its_intent_then_clears_it_after_the_record_commit
  incremental_e2e:incomplete_record_is_not_trusted_by_a_reuse_scan
  incremental_e2e:incomplete_record_promotes_its_language_into_the_target_set
  incremental_e2e:fresh_worktree_warm_assembles_from_the_shared_scan_row_with_zero_frontends
  incremental_e2e:changed_tree_scan_spawns_only_target_languages
  incremental_e2e:scanner_run_language_fact_set_equals_a_full_scan_and_drops_superseded_entries
  incremental_e2e:scanner_run_language_fact_set_replacement_spares_other_languages
  incremental_e2e:incremental_scan_equals_force_scan_on_every_table
  incremental_e2e:prepare_targets_a_language_without_a_complete_fact_set
  splice_e2e:full_load_fallback_publishes_the_tree_authored_digest
  splice_e2e:authored_digest_fallback_and_splice_paths_match_a_force_rebuild
  splice_e2e:forced_scan_heals_a_poisoned_scaffolding_record
  splice_e2e:reuse_paths_match_a_force_rebuild_on_every_code_table
  splice_e2e:splice_is_taken_on_a_large_unresolved_fixture
  main_e2e:renamed_away_target_edge_is_dropped_and_the_scan_graph_stays_closed
  main_e2e:whole_tree_scan_prunes_feedback_for_a_deleted_target
  main_e2e:whole_tree_forced_scan_prunes_feedback_for_a_deleted_target
  main_e2e:restricted_scan_prunes_feedback_for_a_deleted_target
  main_e2e:rename_prunes_feedback_on_the_old_fqn_only
  project_cmd_e2e:project_start_seeds_fact_rows_so_the_worktree_first_scan_is_incremental
)

if [ -n "$MODE" ]; then
  # The runner is committed 100644 (no chmod here), so run it through bash. It
  # owns the libtest `e2e:: --ignored` opt-in and the per-binary pool; the
  # E2E_THREADS/E2E_JOBS overrides pass through (unset E2E_THREADS defaults to
  # 4 threads, unset or empty E2E_JOBS to the runner's min(8, cores) binaries).
  step
  export E2E_THREADS="${E2E_THREADS:-4}" E2E_JOBS="${E2E_JOBS:-}"
  E2E_ARGS=()
  if [ "$MODE" = "--e2e" ]; then
    for entry in "${HERMETIC_E2E_EXCLUDES[@]}"; do
      E2E_ARGS+=(--exclude "$entry")
    done
  fi
  # bash 3.2 + `set -u`: expand the flag list only when it is non-empty, so the
  # full selection invokes the runner with no arguments at all.
  bash scripts/test-e2e.sh ${E2E_ARGS[@]+"${E2E_ARGS[@]}"}

  # The suite e2e is opt-in via APG_SUITE_E2E=1 (the boundary cases self-skip
  # otherwise), and every agent's shell grant is deny-by-default exact patterns
  # — an env-prefixed `bun test …` matches no allow rule, so this granted gate
  # command is the runnable entry point. The candidate is the debug build the
  # `cargo build` step above just produced; scenarios use scratch /tmp repos
  # only (global.constraint.no-real-project-test).
  step
  (cd opencode-suite && APG_SUITE_E2E=1 APG_BINARY="$BIN" bun test tests/boundary.e2e.test.ts)
fi

printf '\n=== gate GREEN ===\n'
