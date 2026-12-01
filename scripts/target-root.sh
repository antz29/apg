#!/bin/sh
#
# scripts/target-root.sh — sourced helper carrying a checkout's ONE cargo
# target root, so every worktree of a checkout shares one build tree.
#
# `checkout_target_dir` prints, and returns 0 for:
#   - an exported, non-empty CARGO_TARGET_DIR, verbatim; else
#   - <main checkout>/target, the main checkout root derived from
#     `git rev-parse --git-common-dir` (which names the main checkout's .git
#     even from a linked worktree).
# Source it — `. scripts/target-root.sh` — never execute it.
checkout_target_dir() {
  if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    printf '%s\n' "$CARGO_TARGET_DIR"
    return 0
  fi
  _apg_common=$(git rev-parse --git-common-dir) || return 1
  _apg_root=$(cd "$(dirname "$_apg_common")" && pwd) || return 1
  printf '%s/target\n' "$_apg_root"
}
