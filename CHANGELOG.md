# Changelog

All notable changes to apg are recorded here, newest version first. Versions are
`X.Y.Z`.

A release that changes the durable-spec model or its validation contract adds an
**`### Migration`** subsection to its version: a bullet list of the tasks a
layout must perform to move to the new state, naming its code-ref reconciliation
and validation steps (reconciling `details` and `implemented-by` code references
in `apg/layers`, then validating with `apg spec lint` and `apg scan`).
`apg upgrade` slices those sections for the
`(old layout version, running binary version]` range and writes them into the
repo's `apg/migration-guide.md`, which the **migration-agent** reads and works.

## v0.40.0

Minor release: the write-through per-language fact-store scan pipeline (claim-driven `--list-globs` claims, per-stream record/file-map/trigger targeting, only target streams spawn, per-language fact-set replacement, full graph assembly from the store and bulk load with the delta/splice path and per-file target machinery deleted), the durable-spec requirements tier reconciled with the scan RFC, the session write path applying only the delta records and the write gate refusing from the digest-free write-path snapshot with no tree re-ingest or pending-queue drain per write, the closing-session e2e idle flake fixed, and the `theme` backlog kind.

- **Write-through per-language fact-store scan (`scan-write-through-factstore`, `theme-language-factstore-scan`).** Every installed scanner's `--list-globs` claim (`globs`, `residual`, `triggers`, `version`) is the single claim authority; the core keeps no per-language taxonomy. Each scan builds the filtered snapshot, compares each stream's current file map and trigger baseline and its stored record (`apg_version`, `scanner_version`, `git_sha`, `config_digest`, `scanned_at`, `file_map`) in `<git-common-dir>/apg/facts.db`, and spawns only the target streams (grouped by scanner artifact; `--force` discards `db.lbug` and targets every in-play stream). Each clean target stream's record and fact set are written through in one transaction; a failed stream writes nothing, keeps its last successful record and fact set, and the scan exits non-zero naming it (`stale facts kept`), retried on the next scan; a skipped stream's stored facts are used as-is. Every scan then ingests every stored stream's fact set plus the durable `apg/layers/**` authored tail, finalizes the graph, and rebuilds `db.lbug` by the full bulk load. The delta/splice assembly (`src/splice/**`, `ingest_delta_with_tail`, `effective_targets`, the whole-base gate), the per-file fact-store probe loops, the per-file units store and the signature-cascade/overload-peer target state (`extra_cascade_targets`, `State`), the previous-database read and the scan-time DB freshness fast path are deleted; the store format is bumped (an old store is dropped and rebuilt empty on open, zero backwards compatibility).
- **Requirements tier reconciled with the scan RFC (`scan-rfc-requirements-reconciliation`).** The durable requirements tier now states the write-through scan model (one store-driven scan path, claim authority and validation, per-stream record fields and triggers, scan-history row, uninstalled-scanner handling, failure/divergence behaviour); the cache-era requirements that blessed the unchanged-tree fast path, the DB freshness verification in `cmd_scan` and the previous-database `db_has_pending_state` read are restated or removed.
- **Session write path and write gate (`session-write-applies-only-the-delta`, `write-gate-stops-reingesting-the-tree`).** The session write path builds its record set from the written nodes only — `delta_records_for_nodes` (`src/layers/tree.rs`) emits each supplied node plus its out-edges and one edge record per `in_edges` entry (restoring an unchanged neighbour's in-edge a `DETACH DELETE` dropped) — and merges only that delta instead of re-ingesting the whole authored node set and merging every record. The write gate (`require_write_gates_with`, `src/layers/write.rs`) no longer drains the pending queue through `durable_barrier` and no longer computes the tree-authored digest (`ingest_tree` over every node file and every planned code FQN on every `apg node`/`apg edge`): `refusal_message` renders from the digest-free write-path snapshot (`freshness_snapshot` — the content key plus the DB probes), and `durable_barrier` remains only `write_project`'s durable-synchronous return.
- **e2e stabilisation (`closing-session-e2e-default-idle-flake`).** `spec_lock_holder_and_closing_session_complete_without_deadlock` closes the branch session before waiting for its socket to unlink, so a test-process stamp query cannot lazily spawn a default-idle session behind the 20 s wait.
- **`theme` backlog kind (`add-theme-backlog-kind`).** `apg init` and `apg upgrade` seed `apg/types/theme.md` (`merge: true`, `emoji: 📁`) beside `feature`, `defect`, `chore` and `spike`; the repo's own `apg/types/theme.md` and `theme-*` backlog items carry the kind.
- **Version.** `Cargo.toml`, `Cargo.lock`, the `RELEASE_VERSION` const in `tests/main_e2e.rs` and the README pins move to `0.40.0` / the `0.40.x` line.

This release changes the durable-spec validation contract — the write gate refuses on the digest-free write-path snapshot (the content key plus the DB probes, with no `durable_barrier` drain and no tree-authored-digest `ingest_tree` per write) and a session write applies only the delta records — so its entry carries a `### Migration` subsection; `apg upgrade` slices it into `apg/migration-guide.md` for a layout upgrading from v0.39.0 and prints `advice: migration-agent`.

**Known limitations (accepted).** No `defect`-kind backlog item sits in `now` or `doing`. Deferred `defect` items in the backlog queue's `next` state (the user's explicit deferral, recorded by queue state; to be worked in a patch after the release):

- `scan-rfc-deviation-followups` — post-merge RFC-vs-main review follow-ups: scan-history row consumption/removal, per-language spawn-failure handling, stale pipeline comments, legacy `<store>/facts/` retirement removal.
- `stale-staleness-line-doc-recorded-scan-label` — the `staleness_line` doc omits the `authored ingest` companion on the recorded-scan arm.
- `apg-scan-tool-description-retired-force-wording` — the `apg_scan` suite tool description still carries the retired pre-write-through wording.
- `requirements-root-coverage-template-contradicts-validator` — the requirements writer/reviewer templates' root-coverage rule contradicts the binary's Requirement rooting rule.
- `parallel-plan-writes-lose-tasks` — concurrent `apg plan` writes lose successes.
- `review-stamp-records-review-occurred` — reviewer templates teach `review:*` stamps as a green verdict and withhold them on blocking feedback.
- `ignore-scan-e2e-plan-task-add-reads-undrained-node-files` — the ignore-scan e2e plan task add reads undrained non-durable node files from disk and refuses its `implements` target.
- `stale-ingest-doc-comments-after-code-ref-tolerance` — doc comments remain stale after `ingest_nodes` stopped running `validate_code_refs`.
- `migration-agent-grant-lacks-worktree-layers-edit` — the `migration-agent` template lacks worktree `apg/layers/**` edit/read grants.
- `e2e-timing-thresholds-flake-under-pool-load` — e2e timing assertions lack a load margin under the runner's default pool.
- `stale-e2e-module-invocation-comments` — `mod e2e` doc comments in 13 root e2e crates name the retired `cargo test tests::e2e::` invocation.
- `boundary-e2e-sidebar-refresh-timeout-flake` — the opencode-suite boundary e2e sidebar persistence test can time out at the default 10 s `waitUntil` under gate load.
- `uninstalled-scanner-stale-record-retained` — an uninstalled scanner's stored record and fact set stay in the graph and are not reported stale.
- `hermetic-e2e-excludes-name-deleted-cache-e2e` — the hermetic e2e exclude list still names deleted `cache_e2e` entries.
- `go-frontend-discovers-nested-modules-under-root-module` — Go frontend module discovery misses a nested `go.mod` module under a root module (no `go.work`).
- `session-close-response-lost-before-exit` — the session's `close` response can be lost before the session process exits.
- `stale-purity-doc-claims-after-delete-path-canonicalisation` — doc comments still claim filesystem-free purity on helpers that canonicalise paths.
- `restricted-scan-scaffolding-files-rel-mismatch` — scaffolding `files` map keys use repo-relative instead of scan-root-relative identities on a restricted scan root.
- `pyfrontend-ensure-artifact-dir-doc-global-cache-key` — stale doc wording on `rust.pyfrontend.ensure_artifact_dir`.
- `boundary-e2e-cold-scan-timeout` — the opencode-suite boundary e2e's first scan case has no explicit bun timeout and can red on bun's default 5000 ms timeout.
- `artifacts-e2e-projection-rollback-expects-authored-digest-refusal` — the artifacts e2e projection-rollback test still expects the retired authored-digest stale refusal.
- `stale-coverage-gap-doc-details-claim` — the `CoverageGap` doc still describes only the `implemented-by` arm after the `details` deletion-drift arm landed.
- `stale-plan-rm-doc-spec-lock-claim` — the `plan_rm` doc still claims every arm takes the spec lock.
- `durable-parallel-writes-lose-successes-and-refuse-stale` — the durable edge/node write path loses parallel writes and reports a spurious stale-graph refusal.
- `parallel-review-adds-collide-feedback-ids` — concurrent `apg review add` calls collide on feedback ids and one is refused with a spurious stale-graph refusal.
- `factstore-dead-const-and-retired-doc-residue` — the unused `SCAFFOLDING_FILE` const and retired "content-addressed"/"stored units" doc wording remain.
- `stale-docs-retired-per-invocation-session-surface` — doc comments still describe the retired per-invocation session write surface.
- `parity-e2e-doc-cites-deleted-present-languages` — the `tests/parity_e2e.rs` doc comment cites the deleted `present_languages`.
- `trigger-map-and-force-spec-wording-drift` — pre-merge RFC review follow-up: trigger-map and `--force` spec wording drift.
- `review-write-stamp-log-open-fails` — a review transition dies when the stamp log is momentarily held by another handle.
- `frontend-scanner-version-placeholders` — frontend `--list-globs` `version` values are placeholders, so a per-scanner upgrade is not detectable.
- `navigator-manual-commands-cwd-dependent` — navigator manual steps can hand out cwd-dependent multi-line shell blocks.
- `note-details-edge-atomic-add` — a Note's required `details` edge is a separate mutation, so a note can commit with zero `details` edges.
- `cobollib-spec-names-deleted-incremental-language` — `src/cobollib/SPEC.md` still lists the deleted `src/incremental/language.rs`.
- `backlog-write-index-rederive-race` — concurrent backlog mutations can read a partially written item file during index re-derivation.
- `dead-language-spawn-selector-and-doc-claims` — pre-merge RFC review follow-up: the dead language spawn selector and doc claims.
- `flow-lacks-note-reconciliation-before-claimed-code-deletion` — the implementation flow lacks a pre-commit note-reconciliation step for code claimed by a durable Note `details` edge.

### Migration

- **Reconcile `details` and `implemented-by` code references (a layout at v0.39.0).** The v0.40.0 write-path changes evaluate the stale-graph refusal on the digest-free write-path snapshot (the content key plus the DB probes) and apply only the delta records on a session write; no node-file format change requires rewriting layers. In `apg/layers`, find every `details` and `implemented-by` target that resolves to no node in the scanned graph and reconcile it: delete notes and edges whose target is absent, and re-point renamed code FQNs to their current identities.
- **Validate the reconciled layout.** Run `apg spec lint`, then `apg scan`, on the reconciled `apg/layers` layout.

## v0.39.0

Minor release: the per-worktree live session (`apg session serve --worktree <path>` over a Unix socket, lazy start, write-then-durable mutations, `--durable` durable barrier across CLI and suite tools), tolerant `details`/`implemented-by` code claims with the `details` deletion-drift arm at plan verify and the `authored ingest` freshness label, canonicalised session delete paths, a per-worktree spec-lock probe, branch-DB-less plan-store writes, the e2e runner's pinned-scale stabilisation, and the pure decision-seam retiering of freshness, stamp/plan-store, layer-write and backlog cores.

- **Per-worktree live session (`restore-required-worktree-session`).** Database access goes through one long-lived `apg session serve --worktree <path>` process per worktree (a hidden subcommand titled `apg-session <project>`) holding the worktree `apg/.trans/db.lbug` connection over the Unix-domain socket `/tmp/apg_<root-hash>_<project-hash>_<seed>.sock`; a session client is handle-free. The session starts lazily under the blocking `apg/.trans/session.lock` (one elected spawner, stale-socket sweep), queues every client request onto one shared queue dispatched in order on the one held connection, and closes on idle expiry (default 300 s, `APG_SESSION_IDLE_TIMEOUT_SECS`) after draining queued requests and pending durable writes. `apg node`/`apg edge` writes apply to the session's held database at once and queue their durable step (node files under `apg/layers/**`, one git commit, Scan-row refresh) in apply order; `--durable` (and the suite tools' `durable` input) makes a write return after its own durable step, and is a read-side barrier on `apg query`, `apg scan`, `apg project start|sync|merge|delete|data`, the `apg plan` mutators/stamp/verify/render and the `apg review` commands. A non-force scan over an existing `db.lbug` routes through the session as an exclusive `rebuild-scan` request (first scan and `--force` in-process, `--force` closing the session first), and `apg project merge`, `sync` and `delete` close the session under `session.lock` before their rebuild/removal. `session.lock` is always taken before `specs.lock`. The retired per-invocation session surface (`Session::open_for_write`, `WriteGuard`, `Session::write_through`) is gone; there is still no `apg session start|save|end|abort` and no `apg_session` tool.
- **Durable-spec code-claim tolerance and `details` coverage (`note-details-drift-deadlocks-worktree`).** `ingest_tree`/`ingest_nodes` no longer refuses a gone `implemented-by` or `details` code target: the claim edge is emitted and the graph finalizer drops it with a diagnostic naming the source node, the edge kind and the missing target. The write path's code-ref drift check covers only the written nodes' out edges, so an untouched dangling claim in the base no longer blocks a change that drops it, while a write introducing one is still refused. Plan verify's coverage check gains the `details` deletion-drift arm: a plan task `deletes` of code a surviving Note `details` edge still names is refused, naming the Note FQN and the deleted code FQN. Freshness adds the `authored ingest` differing label when the tree authored-ingest probe errors (so a scan of the checkout cannot succeed); refusal messages then omit the `apg scan` remedy suffix.
- **Session and lock fixes (`session-write-delete-path-not-canonicalised`, `in-process-e2e-tests-share-process-scoped-spec-lock-probe`).** Session write delete paths and the layout root are canonicalised (`canonical_allow_missing`) so a symlinked or alias root spelling matches the same node-file identity across validation, the applied durable node set and the queued durable step; the session server's transient-write arm also canonicalises its root and client path through its seam. The `specs.lock` probe is per-worktree (`spec_lock_held(apg_root)`): a `specs.lock` held for another worktree no longer refuses this worktree's session start or rebuild guard, and a lock-order refusal attaches only for the same worktree.
- **Plan store without a branch database (`e2e-db-less-plan-store-save-needs-a-branch-db`).** `FsStoreIo.write` writes the bucket JSONL directly — change-only, atomic sibling temp + rename — when the worktree has no branch `db.lbug`, waiting on the startup lock first for a `--force` rebuild's transient discard window; when `db.lbug` exists the write goes through the durable reingest funnel. That funnel now refuses a missing branch database up front with a named refusal naming the project and path. The `write_scan_meta_keyed` fixture closes the worktree's live session through `RebuildGuard` before opening a present database and fails loudly on an open failure.
- **Test-tier retiering (pure decision seams).** `retier-freshness-probe-seam` evaluates the freshness facts/snapshot/verdict over injected probes and pinned one-table render matrices; `retier-plan-store-stamp-content-seam` makes the stamp content source and plan-store `StoreIo` injectable with pure stamp/plan-store decision tables; `retier-layers-node-write-seam` makes the layer-write and node-write decisions pure over injected code universes and a write sink and covers the review-command decisions; `retier-backlog-core-and-cli` extracts the backlog verb, mode-switch and merge decisions (`merge_backlog_item` is now a pure decision, its I/O in the driver). These are behaviour-preserving refactors that move coverage from the e2e crates to unit/int tests alongside the modules.
- **e2e gate stabilisation and checkout-root resolution (`build-stabalisation`, `e2e-save-store-refuses-stale-authored-digest-in-lifecycle-fixtures`, `e2e-project-cmd-in-process-db-open-lock-conflict`, `node-cmd-e2e-details-claim-in-process-open-lock-conflict`, `e2e-reused-test-binary-embeds-worktree-manifest-dir`).** The e2e runner's pinned-scale serial list gains the incremental delta-scaling scenario; `WALL_BOUND_MS` is 30 s, the pinned-scale warm no-op ceiling is the human-gate 60 s budget, and the one-file rescan wall limit is 120 s. Because worktrees share one cargo target root, e2e test binaries built in another checkout could embed that worktree's compile-time `env!("CARGO_MANIFEST_DIR")`; `apg::testutil::invoking_checkout_root()` (walks up from `current_dir()` to the root crate directory under `CWD_LOCK`) replaces the compile-time path in the AGENTS.md `include_str!` assertions and the root-crate e2e tests, the COBOL crate's e2e files carry per-file `invoking_checkout_root` helpers (crate marker `Cargo.toml` + `src/lexer.rs`), and `tests/testutil_e2e.rs` adds a pinning e2e test that spawns the current executable from a scratch root. Lifecycle fixtures that open in-process databases hold the rebuild guard / close the session, and the session transient-write arm canonicalises roots through its I/O seam.
- **Version.** `Cargo.toml`, `Cargo.lock`, the `RELEASE_VERSION` const in `tests/main_e2e.rs` and the README pins move to `0.39.0` / the `0.39.x` line.

This release changes the durable-spec validation contract — ingestion tolerates gone `implemented-by`/`details` code targets, the write-path code-ref check is scoped to the written nodes' out edges, and plan verify refuses a `deletes` of code a surviving Note `details` edge claims — so its entry carries a `### Migration` subsection; `apg upgrade` slices it into `apg/migration-guide.md` for a layout upgrading from v0.38.4 and prints `advice: migration-agent`.

**Known limitations (accepted).** No `defect`-kind backlog item sits in `now` or `doing`. Deferred `defect` items in the backlog queue's `next` state (the user's explicit deferral, recorded by queue state):

- `stale-coverage-gap-doc-details-claim` — the `CoverageGap` doc still describes only the `implemented-by` arm after the `details` deletion-drift arm landed.
- `backlog-write-index-rederive-race` — concurrent backlog mutations can read a partially written item file during index re-derivation.
- `stale-docs-retired-per-invocation-session-surface` — doc comments still describe the retired per-invocation session write surface.
- `e2e-timing-thresholds-flake-under-pool-load` — three e2e timing assertions lack a load margin under the runner's default pool.
- `stale-staleness-line-doc-recorded-scan-label` — the `staleness_line` doc omits the `authored ingest` companion on the recorded-scan arm.
- `navigator-manual-commands-cwd-dependent` — navigator manual steps can hand out cwd-dependent multi-line shell blocks.
- `flow-lacks-note-reconciliation-before-claimed-code-deletion` — the implementation flow lacks a pre-commit note-reconciliation step for code claimed by a durable Note `details` edge.
- `stale-ingest-doc-comments-after-code-ref-tolerance` — doc comments remain stale after `ingest_nodes` stopped running `validate_code_refs`.
- `stale-purity-doc-claims-after-delete-path-canonicalisation` — doc comments still claim filesystem-free purity on helpers that canonicalise paths.
- `migration-agent-grant-lacks-worktree-layers-edit` — the `migration-agent` template lacks worktree `apg/layers/**` edit/read grants.
- `review-stamp-records-review-occurred` — reviewer templates teach `review:*` stamps as a green verdict and withhold them on blocking feedback.
- `note-details-edge-atomic-add` — a Note's required `details` edge is a separate mutation, so a note can commit with zero `details` edges.
- `stale-plan-rm-doc-spec-lock-claim` — the `plan_rm` doc still claims every arm takes the spec lock.

### Migration

- **Reconcile `details` and `implemented-by` code references (a layout at v0.38.4).** The v0.39.0 validation changes make ingestion tolerate a gone `implemented-by` or `details` code target (the claim edge is dropped with a diagnostic naming the source node, edge kind and missing target), scope the write-path code-ref check to the written nodes' out edges, and refuse a plan task `deletes` of code a surviving Note `details` edge still claims. No node-file format change requires rewriting layers. In `apg/layers`, find every `details` and `implemented-by` target that resolves to no node in the scanned graph and reconcile it: delete notes and edges whose target is absent, and re-point renamed code FQNs to their current identities.
- **Validate the reconciled layout.** Run `apg spec lint`, then `apg scan`, on the reconciled `apg/layers` layout.

## v0.38.4

Patch release: the backlog queue's single-piece-flow lifecycle (one active
`doing` slot with a blocked sub-state, terminal `done`, abandonment and explicit
requeue on project delete, archive/prune retention, compact `done` reads), the
navigator's defect-filing and task-size guidance with the `defects.md` tracker
retired in favour of the queue, the authored-layer predecessor gate and the
cross-tier stamp-sha fix, the feedback-sha contract fix, the staged-flow stage in
project data with the status-sidebar accordion/dialog redesign, the gate's
declared-dependency bootstrap, and the release-agent's tag-SHA read.

- **Backlog lifecycle (`doing-substate-and-single-active-guard`,
  `done-is-terminal`, `abandon-on-delete-and-retire-release`,
  `requeue-option-on-project-delete`).** `doing` carries the sub-state
  `active`/`blocked` with `apg backlog block`/`unblock`, and each checkout
  holds at most one `doing.active` item (`apg project start` refuses while
  another is active). `done` is terminal — `apg backlog move` and `promote`
  refuse a `done` source, naming the item and the two paths of keeping it
  finished or adding a new item. `apg project delete <name>` now abandons its
  linked `doing` item to `done` with reason `dropped` (the old `release()` and
  the item's stored `bucket` field are retired); the explicit
  `--requeue <now|next|later>` option removes the worktree, branch and registry
  row while returning the item to the named pre-start bucket, re-claimable via
  `apg project start <id>`.
- **Queue retention and reads (`prune-and-archive-done`,
  `compact-done-reads`).** `apg backlog archive <id>…` moves each named `done`
  item to `apg/backlog/archive/<id>.md`, staged as an index rename in durable
  mode and refused in local mode. `apg backlog prune` selects done items by
  explicit ids, `--keep-done <n>` or `--reason merged|dropped`; it is a dry run
  without `--yes`, and applying it archives (durable) or deletes (local), strips
  each pruned id from every remaining dependent's `depends-on`, and refreshes
  the index once. `apg backlog list` and `board` render `done` items compactly
  by default, with `--full`/`--all` for the full body; the suite tools and the
  status sidebar match the same rendering. New `apg_backlog_archive` and
  `apg_backlog_prune` suite tools.
- **Navigator process and the retired tracker
  (`navigator-files-found-defects-to-next`,
  `navigator-task-size-and-decomposition`, `retire-defects-md-tracker`,
  `feedback-parallel-spec-plan`, `plan-authoring-shared-file-churn`).** The
  navigator files each defect it finds in the managed codebase as one `defect`
  backlog item — `now` with a dependency when it blocks the active change-set,
  `next` otherwise — and applies the smallest-independent-slice cut at intake.
  Spec/plan feedback targeting distinct nodes or phases may be dispatched in
  parallel; code feedback stays one-at-a-time. `apg/.scratch/defects.md` is
  retired: the backlog queue is the durable defect record, and a `defect` item
  in `now` or `doing` blocks a release unless the user moves or defers it. The
  plan-writer and plan-review templates carry the shared-file sha-coupling
  guidance.
- **Durable-spec write path (`cross-tier-edge-write-stales-predecessor-tier-stamp`,
  `predecessor-gate-blocks-cross-tier-node-rm`).** A later-tier in-edge write
  (a domain `driven-by` into an already-reviewed requirement) no longer moves
  the predecessor tier's content sha and stales its stamps, so a domain writer
  can add its cross-tier edges in one round. The write-path predecessor-stamp
  gate derives its required predecessor reviews from the layers a mutation
  authors (`Change.authored_layers`) rather than every node file it rewrites,
  so an earlier-tier `apg node rm` whose incident-edge cleanup touches a
  referencing later-tier file no longer demands that later tier's stamp; a
  genuine later-tier write still requires it.
- **Feedback sha contract (`feedback-sha-recheck-on-moved-target`).** A
  resolved Feedback item is terminal at the content sha that resolved it and is
  not re-blocked when its target's content moves later; a plan-family feedback
  target's sha hashes the plan definition (a task's definition for a task
  target; the phase definition and its tasks for a phase target), not the
  phase's touched code files or the solution layer.
- **Project data and status sidebar (`stage-in-project-data`,
  `status-sidebar-accordion-and-dialog`).** The project-data read carries the
  project's derived canonical staged-flow stage (number 1–9 plus name) or no
  stage when there is no plan data. The status sidebar is redesigned into an
  accordion queue view: a `Done (N)` heading showing the latest completed item
  until expanded, `Now`/`Next`/`Later` accordions (Next open by default),
  top-level-only rows with direct-child counts and dependency-aware blocked
  cells, the `doing` item first and highlighted, per-row progress, a details
  dialog, and the context-budget status bar in the footer in place of the old
  footer.
- **Gate and release tooling (`gate-bootstrap-predicate-misses-opentui-solid`,
  `release-agent-cannot-read-the-tag-oid`).** The gate's `opencode-suite`
  bootstrap now checks every dependency `opencode-suite/package.json` declares
  against `node_modules` (missing any declared dependency runs
  `bun install --frozen-lockfile`) instead of two sentinel paths.
  `scripts/release.sh` prints the annotated tag's object SHA and the commit it
  targets, and the release-agent records both from tool output.
- **Version.** `Cargo.toml`, `Cargo.lock` and the `RELEASE_VERSION` const move
  to `0.38.4`; the README pins stay on the `0.38.x` line.

This release changes the durable-spec validation contract — the write-path
predecessor-stamp gate derives the required predecessor reviews from the layers
a mutation authors rather than every node file it rewrites, and a later-tier
in-edge write no longer moves a predecessor tier's content sha — so its entry
carries a `### Migration` subsection; `apg upgrade` slices it into
`apg/migration-guide.md` for a layout upgrading from v0.38.3 and prints
`advice: migration-agent`. A checkout advances its layout through the normal
post-install `apg upgrade`.

**Known limitations (accepted).** `restore-required-worktree-session`
(`kind: defect`, `state: doing`) — a paused project still in flight; the release
proceeds by explicit user decision (2026-12-20). Deferred `defect` items in the
backlog queue's `next` state (the user's explicit deferral):
`e2e-scratch-serial-list-incremental-delta`,
`e2e-timing-thresholds-flake-under-pool-load`,
`e2e-pty-and-cache-timing-fixes`.

### Migration

- **Reconcile `details` and `implemented-by` code references (a layout at
  v0.38.3).** The v0.38.4 validation changes make the write-path
  predecessor-stamp gate derive the required predecessor reviews from the
  layers a mutation authors (the added, updated or removed node's own layer, or
  both endpoint layers of an edge write) rather than every node file the
  mutation rewrites, and stop a later-tier in-edge write from moving a
  predecessor tier's content sha. No node-file format change requires rewriting
  layers. In `apg/layers`, find every `details` and `implemented-by` target
  that resolves to no node in the scanned graph and reconcile it: delete notes
  and edges whose target is absent, and re-point renamed code FQNs to their
  current identities.
- **Validate the reconciled layout.** Run `apg spec lint`, then `apg scan`, on
  the reconciled `apg/layers` layout.

## v0.38.3

Patch release: the change-set stage-order law reconciled with the tiered spec
pipeline, the phase-completion predicate stated with all four conditions across
every prose surface, the context-budget policy parser now refusing a hard margin
that leaves the pause band unreachable, and doc-comment corrections across the
context-budget, stamp, feedback-target and parity-test surfaces.

- **Stage-order law reconciliation (`stages-law-reconciliation`, spec-only).**
  The global constraint `global.constraint.change-set-stages-are-ordered` and
  the requirement `requirements.requirement.stage-order-runs-without-a-skip`
  now state the tiered spec-pipeline order and ownership: the spec stage's
  delta-triggered constraints tier first (`review:global`, only when the branch
  delta touches `apg/layers/global/**`), then the requirements, domain and
  solution tiers (each written by its own writer and reviewed by its own
  reviewer), then the plan stage (`review:plan-skeleton`, per-phase
  `review:plan-phase-<n>`, `review:plan-holistic`), then implementation phase by
  phase, each phase closed by its `review:implementation-phase-<n>` — no stage
  or tier before its predecessor's review is green.
- **Completion predicate prose
  (`completion-prose-omits-the-zero-task-condition`).** Every prose surface —
  AGENTS.md, SCHEMA.md, the distributed agent prompts, the durable spec nodes,
  and the source doc comments (`src/graph.rs`, `src/pipeline.rs`,
  `src/scan.rs`, `src/schema.rs`, `src/artifacts/stamp/gate.rs`,
  `src/ingest/mod.rs`, `src/splice/seed.rs`, `src/plan_cmd/store.rs`,
  `src/plan_cmd/status.rs`, `src/stamp_cmd.rs`, `src/testutil.rs`) — names all
  four phase-completion conditions: a non-empty task set, every task `done` or
  `cancelled`, a valid `review:implementation-phase-<n>` stamp, and zero open
  Feedback reviewing the phase or its tasks, with the derived latch invariant
  stated beside them.
- **Context-budget hard margin (`context-hard-margin-band-inversion`).**
  `parseContextPolicy` in `opencode-suite/lib/context_budget.ts` now refuses a
  `context` section whose `hardAtPercent` minus `hardMarginPercent` is at or
  below `pauseAtPercent` (the pause band would be unreachable), falling back
  to the inert malformed-policy result; unit and boundary tests cover the
  refusal and the reachable band.
- **Context-budget comments
  (`context-budget-retired-vocabulary-in-comments`).** The `context_budget.ts`
  module header and `clampMaxTokens` doc comment (and the matching test
  comments) describe the current hooks, live fill arithmetic and generic
  cost-reservation clamp instead of retired vocabulary; no behaviour change.
- **Doc-comment corrections.** `src/artifacts/stamp/mod.rs`'s module doc names
  what the fold derives — each stamp name's latest effective `(sha, signer)`
  and each feedback item's derived status with its trusted resolve sha
  (`stamp-module-doc-says-open-feedback`);
  `src/artifacts/stamp/relevant_set.rs`'s feedback-target-paths doc states the
  target classes and non-empty predicate, and that a plan-family target
  delegates to `stamp_sha` rather than folding a path set
  (`feedback-target-paths-doc-describes-a-fold-it-no-longer-performs`);
  `tests/parity_e2e.rs`'s `seed_plan` comment names the current plans-tier
  transient file and `Record::PlannedNode` placeholder
  (`parity-doc-comment-names-retired-plan-spelling`).
- **Version.** `Cargo.toml`, `Cargo.lock` and the `RELEASE_VERSION` const move
  to `0.38.3`; the README pins stay on the `0.38.x` line.

This release changes the durable-spec validation contract — the write-path
predecessor-stamp gate now derives the required predecessor reviews from the
layers a mutation authors rather than every node file it rewrites — so its
entry carries a `### Migration` subsection; `apg upgrade` slices it into
`apg/migration-guide.md` for a layout upgrading from v0.38.2 and prints
`advice: migration-agent`. A checkout advances its layout through the normal
post-install `apg upgrade`.

**Known limitations (accepted).** `apg/.scratch/defects.md` is absent on this
checkout (an absent tracker means no open item); no accepted item is recorded.

### Migration

- **Reconcile `details` and `implemented-by` code references (a layout at
  v0.38.2).** The v0.38.3 validation change makes the write-path
  predecessor-stamp gate derive the required predecessor reviews from the
  layers a mutation authors (the added, updated or removed node's own layer, or
  both endpoint layers of an edge write) rather than every node file the
  mutation rewrites, so a requirements-tier `apg node rm` no longer demands
  `review:requirements` for an incident-edge cleanup rewrite of a referencing
  domain file. No node-file format change requires rewriting layers. In
  `apg/layers`, find every `details` and `implemented-by` target that resolves
  to no node in the scanned graph and reconcile it: delete notes and edges
  whose target is absent, and re-point renamed code FQNs to their current
  identities.
- **Validate the reconciled layout.** Run `apg spec lint`, then `apg scan`, on
  the reconciled `apg/layers` layout.

## v0.38.2

Patch release: the `### Migration` subsection the v0.38.1 `details`-edge
validation-contract change requires, a release guard that fails the release gate
when a validation-contract change omits it, the matching rule-wording updates,
the migration-agent's self-committing contract, and the `0.38.2` version bump.

- **Release migration section (`release-omits-migration-section-for-details-validation`).**
  The `## v0.38.2` entry carries a `### Migration` subsection covering the
  v0.38.1 `details`-edge validation change: it names finding and reconciling
  every `details` and `implemented-by` target in `apg/layers` that resolves to
  no node in the scanned graph — deleting notes and edges whose target is
  absent and re-pointing renamed code FQNs — and the `apg spec lint` then
  `apg scan` validation for a layout at v0.38.0 or v0.38.1. `apg upgrade` from
  either layout slices it into `apg/migration-guide.md` and prints
  `advice: migration-agent`.
- **Release migration guard.** A new e2e test in `tests/main_e2e.rs` fails the
  release gate when the diff since the previous release tag touches the
  durable-spec validation contract (`src/layers/code_refs.rs`, `catalog.rs`,
  `validate.rs`, `write.rs`, `tree.rs` and `src/spec_lint.rs`) and the newest
  CHANGELOG entry carries no `### Migration` subsection.
- **Rule wording.** The CHANGELOG header migration rule and AGENTS.md release
  step 2 now require a `### Migration` subsection for a release that changes
  the durable-spec model **or its validation contract**, naming the code-ref
  reconciliation and validation steps.
- **Migration-agent self-commit (`migration-agent-leaves-its-layers-fix-uncommitted`).**
  The migration-agent template, the navigator template, the permission guide,
  README and AGENTS.md state that the agent rewrites `apg/layers/**`,
  validates with `apg_spec_lint` and a green `apg_scan`, and commits the
  reconciled change itself as one commit, leaving no uncommitted diff; the
  template's shell grant admits `git add *` and `git commit *`.
- **Coverage.** A unit test pins the shipped CHANGELOG's v0.38.2 slicing for
  layouts at v0.38.0 and v0.38.1, and the upgrade-advice e2e asserts the
  `advice: agent-builder` then `advice: migration-agent` output for both.
- **Version.** `Cargo.toml`, `Cargo.lock` and the `RELEASE_VERSION` const move to
  `0.38.2`; the README pins stay on the `0.38.x` line.

**Known limitations (accepted).** `apg/.scratch/defects.md` is absent on this
checkout (an absent tracker means no open item); no accepted item is recorded.

### Migration

- **Reconcile `details` and `implemented-by` code references (a layout at
  v0.38.0 or v0.38.1).** The v0.38.1 `details`-edge validation change checks
  `details` and `implemented-by` targets against the scanned graph. In
  `apg/layers`, find every `details` and `implemented-by` target that resolves
  to no node in the scanned graph and reconcile it: delete notes and edges
  whose target is absent, and re-point renamed code FQNs to their current
  identities.
- **Validate the reconciled layout.** Run `apg spec lint`, then `apg scan`, on
  the reconciled `apg/layers` layout.

## v0.38.1

Patch release: seven defect fixes and prose corrections across the verify gate,
the plan completion latch, the Feedback surface, the agent prompts, and the
restart guidance.

- **Agent prose corrections (`agent-prose-omits-operational-facts`).** The
  navigator template names the quick-verify commands (`git diff HEAD~1 HEAD
  --stat`, `git status --short`) and reads Feedback ownership from the declaring
  agent's edit-grant glob; the agent-builder template states the prompt
  body-cap rule; the prompt caps and `CORPUS_CAP` are re-pinned.
- **Completion latch (`completion-latch-lands-only-on-the-next-plan-write`).**
  A completing `review:implementation-phase-<n>` stamp now persists the
  phase's one-way completion latch immediately, with no intervening plan write;
  e2e and TypeScript boundary coverage updated.
- **Dangling code-ref edges (`dangling-code-ref-edge-accepted`).** A
  dangling-code-ref edge is accepted instead of rejected.
- **Stale feedback targets (`stale-feedback-target-cannot-be-resolved-under-a-restricted-scan`).**
  A stale feedback target cannot be resolved under a restricted scan.
- **Feedback add (`review-add-refuses-targets-without-a-relevant-set`).**
  Review add refuses targets without a relevant set.
- **Absolute-code-path feedback targets (`feedback-target-sha-panics-on-an-absolute-code-path`).**
  Feedback targeting a code path given as an absolute path no longer panics
  when computing the target sha.
- **Restart guidance (`restart-opencode-guidance-is-stale`).** The stale
  restart-opencode guidance is corrected.

This release changes no durable-spec model — no durable layer, layer node type,
edge kind or cardinality — so no `### Migration` subsection is emitted and
`apg upgrade` slices an empty migration range. The layout version stays on the
`0.x` line; a checkout advances its layout through the normal post-install
`apg upgrade` (or `apg init` on a fresh tree) and needs no manual migration.

**Known limitations (accepted).** `apg/.scratch/defects.md` is absent on this
checkout (an absent tracker means no open item); no accepted item is recorded.

## v0.38.0

Minor release: the **plan model rework** (implicit per-worktree plan, grouped
plan CLI, derived and latched phase completion, terminal phases, boundary
preconditions), the **stamp and feedback audit family** (append-only stamp
store, content-sha relevant sets, the stamp tool and gate, feedback sha
freshness), the **read-only graph grants** and **spec-tier writer/reviewer
agents**, the **context-budget advisory message**, the **opencode plugin
2.5.1 pin**, the dangling-half edge-add commit fix, and the **`apg plan
complete` retirement**. Landed across the twenty change-sets merged between
v0.37.0 and this release.

**Plan model (`plan-model`, `plan-store`, `plan-drop-satisfies`,
`plan-derived-completion`, `plan-terminal-phase`, `plan-verbs`,
`boundary-preconditions`, `phase-pre-start-review`).** The plan became implicit
per worktree: the `Plan` record and its plan-level adds/removes and `satisfies`
links are gone, and the plan is identified by its project, held in the
per-worktree split store (`phase-<n>.jsonl`, `tasks-<n>.jsonl`,
`planned.jsonl`, `progress.jsonl`). The CLI is grouped by entity —
`phase`/`task`/`planned` `add|update|rm`, `task status`, `stamp`, `verify`,
`render` — and the plan-level `add`/`update`/`rm`/`start`/`done`/`cancel`/`note`/
`review` spellings are refused by name. A task carries exactly one
`implements` Component and a four-state status (`planned`, `started`, `done`,
`cancelled`) with exactly four legal moves and terminal `done`/`cancelled`.
Phase completion is **derived and latched**: every task terminal, a valid
`review:implementation-phase-<n>` stamp (the implementation-phase review
stamp's content sha over the phase definition) and zero open Feedback
reviewing the phase or its tasks — reported by the plan readers and the verify
gate's green summary, and terminal once latched (`completion: Some(true)`,
never cleared). Stage-boundary and phase-pre-start preconditions gate the
mutating verbs and the stamp issuance, and review feedback is scoped to the
reviewed target.

**Stamp and feedback audit trail (`stamp-store`, `stamp-sha`, `stamp-tool`,
`stamp-gate`, `feedback-sha`, `feedback-stamp-store-scope`).** An append-only,
monotonic-sequence stamped change-set log at the tracked log path records stamp
and feedback events, staged into the squashed merge and excluded from the scan
freshness key. Each stamp names a deterministic content sha (the relevant-set
digest over branch code paths, spec names cumulative, plan phase/holistic
sets), computed from the working tree via the content-identity core. The
`apg_stamp` suite tool issues a signed stamp attributed to the calling agent
and prints the content sha it recorded. The verify gate runs the stamp gate:
it refuses on each missing and each stale required stamp name (the three spec
tiers' `lint:`/`review:` names, `review:global` when the global layer is
touched, and while a phase lacks the `completion` latch the plan-skeleton,
plan-holistic and per-phase names) beside the unresolved-Feedback arm; Feedback
records the sha it was filed against, and feedback on an outdated sha is
re-checked and blocks the gate while unresolved.

**Context-budget advisory (`context-budget-advisory-message`).** The opencode
`apg_context` plugin now appends one fixed `role: "system"` advisory line per
request to the request's message tail (three fixed band texts, the
`lowerAtPercent` 30 and `hardMarginPercent` 5 policy keys, pure
`advisoryLine(fill, policy)`), and the idle hook steers compaction only at or
over the hard threshold; the old nudge/hysteresis/watchdog/enforce surface and
`belowRearm`/`replaceMode`/`handover.scratch` are retired (every retired config
key is still tolerated as an unknown key). The navigator prompt's
`### Task-boundary context check` was rewritten and the body caps re-pinned.

**Agents and suite (`spec-tier-agents`, `read-only-graph-grants`,
`pin-opencode-plugin-2-5-line`).** The distributed `spec-writer`/`spec-review`
agents split into the ordered tier writer/reviewer agents —
`requirements-writer`/`requirements-reviewer`, `domain-writer`/
`domain-reviewer`, `solution-writer`/`solution-reviewer`, and
`constraints-writer`/`constraints-reviewer` — with the tier stage order and the
tier-edge ownership rules stated in the prompts and durable spec. The agent
roster's read-only graph grants are uniform across the suite. The
`@opencode/plugin` suite pin moves to the exact `2.5.1` line.

**Edge pairing and plan-complete retirement
(`edge-add-commits-a-dangling-half`, `plan-complete-retirement`).** `apg edge
add` now pairs the assembled node set after the commit so a dangling half is
not left behind. `apg plan complete` is retired end to end: the
`apg_plan_complete` suite tool file, its `src/install.rs` embed, its registry
entry and count pin, the binary `plan_complete`/`plan_complete_at`, the
dispatch's retired-spelling token, the e2e tests and call sites, and every
shipped prose mention; `apg_plan_note` stays installed and banned. The stale
`implemented-by` claim on the deleted tool file and the orphaned note were
reconciled in the same change-set.

**Verification.** The release gate `scripts/gate.sh --e2e-full` is run at this
release HEAD; it exercises the release-version guards that read the version
surfaces from disk, the complete cargo e2e tier (real-frontend acceptance scans
included), the suite type check, `bun test`, `node --test`, and the
opencode-suite boundary e2e.

**No durable-spec model change — no migration required.** The release changes
the transient plan and feedback model, the stamp log and tooling, and the agent
prompts, but adds no durable layer, layer node type, edge kind or cardinality,
so no `### Migration` subsection is emitted and `apg upgrade` slices an empty
migration range. The layout version stays on the `0.x` line; a checkout
advances its layout through the normal post-install `apg upgrade` (or
`apg init` on a fresh tree) and needs no manual migration.

**Known limitations (accepted).** `apg/.scratch/defects.md` is absent on this
checkout (an absent tracker means no open item). The limitations below are the
accepted items recorded at the change-sets' merge gates:

- **Two unprobed host properties of the context-budget advisory** — both need a
  live `opencode` build to probe (no agent has that grant): (a) whether
  opencode's `wrappedSystemUpdate` lowers a plugin-appended `role: "system"`
  message to in-order XML-wrapped user text; (b) where the resolved
  `CachePolicy` breakpoint lands relative to the appended line.
- **The context-budget advisory's cache-cost bound is one cache miss per band
  crossing, not per session** — the band mapping is deliberately stateless.
- **The navigator's `Task-boundary context check` guidance** still tells the
  navigator that `apg_context` `action=status` has no lower or hard-margin band
  (it returns `ok`/`over-pause`/`over-hard`/`unknown`); the band comes from the
  appended advisory line.
- **This repo's own generated consumer agent `.opencode/agents/implementer.md`
  (line 646) still names `apg_plan_complete`** — `.opencode/agents/**` is
  regenerated out of band by `agent-builder` after the release; no shipped
  template names the tool any more.
- **`tests/main_e2e.rs` doc comments (≈2195–2200) and the banned-spelling list
  (2363) still mention `apg plan complete`** as a retired-spelling negative pin
  (test-only, passes).
- **`src/artifacts/db.rs:56` still uses "plan complete loading both plan and
  spec"** as a worked lock-acquisition example in an internal doc comment.
- **`implementation.note.suite-roster-count-not-cross-checked`** records that
  the suite roster count in `opencode-suite/lib/apg.test.ts` is a
  hand-maintained literal not cross-checked against `src/install.rs`'s embed
  list.

## v0.37.0

Minor release: **scan performance**, **backlog-queue hardening** (item kinds,
`depends-on` dependencies, rank ordering, claims and completion reasons), a
**contention-safe backlog index**, the **`apg init` / `apg upgrade` split**,
plan and review tooling, spec-wording enforcement, and the **D23 fix** (no dead
`apg/backlog/**` scan-ignore entry). Landed across the twenty-two change-sets
merged between v0.36.0 and this release.

**Scan performance (`scan-speed`).** Frontend spawns now run through a bounded
**pool**: each scan phase drives one batch of frontends at a time, the batch
bound is machine-derived (`APG_FRONTEND_POOL` overrides it), and each
language's spool stays in language order regardless of the order the batch's
workers finished in. An unchanged tree takes a **fast path** that reuses
`db.lbug` with zero frontend spawns, and the delta splice path and shared fact
store carry the incremental case. On the pinned 50k-file fixture a one-file
re-scan moved from roughly 76 s to roughly 38 s (the change-set's
measurement). The e2e tier pins a one-file re-scan acceptance test under the
value threshold, a 2 s unchanged-tree warm ceiling, and a row-for-row,
every-table equivalence check between the incremental graph and a `--force`
rebuild of the same tree.

**Backlog queue hardening.** Each item carries a **`kind`** naming the stem of a
tracked `apg/types/<stem>.md` definition, whose fenced front matter carries
`merge: true|false`; lint flags a missing or undefined kind. Items name
**`depends-on`** ids — a dependency whose item is missing or not `done` blocks
the item, lint reports the blockage, and a list that would close a cycle is
refused. Ordering is the per-state **`rank`** (state, then rank, then the id as
a deterministic tiebreak), never file mtime, and the derived index records the
item-content key it was built from instead of trusting its own modification
timestamp. The redundant `project` front-matter field is gone (a legacy line
still parses and is ignored). `apg project start <id>` **requires and claims**
the item — the positional name is both the project name and the item id, moved
to `doing` with one local commit in durable mode — so `doing` is claim-only
(lint flags a `doing` item with no live project) and `done` requires a recorded
**reason** (lint flags a reasonless `done` item). `apg project merge` writes the
completion as `done` with `reason: merged` (staged into the single squashed
commit in durable mode; written after the post-rebuild guard in local mode),
refuses a linked item whose kind is absent, unlisted or `merge: false`, and
refuses a missing linked item with a named fix instead of proceeding silently.
The status sidebar shows the five backlog buckets, and the suite can complete an
item with a reason (`apg_backlog_complete` and `apg backlog complete <id>
--merged|--dropped`).

**Backlog index contention (`backlog-parallel-update-index-open-failure`).** The
derived index is opened under a new `BacklogLock` — an advisory `flock` on
`apg/.trans/backlog.lock` beside the index, with a 10 s wait budget
(`APG_BACKLOG_INDEX_LOCK_BUDGET_MS` overrides it). A competing opener past the
budget gets a typed `BacklogContention` refusal naming the lock path, the
competing invocation, the wait, the budget and that the call is retryable; the
open is funnelled through the private `open_gated` seam, and the dead read-only
open path and the `BacklogDb` wrapper are gone.

**`apg init` vs `apg upgrade` (`init-vs-upgrade-split`).** The two commands now
have disjoint jobs. `apg init` is the fresh-layout entry point: an existing
`apg/config.json` (parseable or not) is refused **before any write**, naming
`apg upgrade` as the layout-advancing command, while an `apg/` directory without
a config is a partial layout it heals. `apg upgrade` advances an existing layout
to the binary's version, commits the healed layout once, and prints its
follow-up advice (agent-builder, plus migration-agent when a migration section
was sliced).

**Plan and review tooling.** Phase and task listings sort **numerically**
(`task-9` before `task-10`). Plan review became a recorded, inspectable fact:
`apg plan review` records a green review of a phase, the review record survives
a rebuild and resolves the worktree store, and the `apg_plan_phases` tool prints
each phase's recorded review state and its derived stage position (plan →
implement → implementation review). The navigator and plan-writer prompts state
the stage order, and the suite's boundary pins cover it.

**Agents and prompts.** The distributed `conflict-resolver` template now states
the project binding with the pinned `apg project claim <name>` literal, so a
conflict-resolution rebase can complete; the navigator's permission allowlist
gains `notify_phone`.

**Spec wording.** The tier-1-3 timeless-wording rule (R1/R5 — future/obligation
or time-relative prose; inline-code spans, plain negation and layer-scoped
constraints exempt) is one severity throughout: a blocking `apg spec lint`
violation that the `apg node add`/`update` write hooks share, so lint and the
write path refuse with the same finding (there is no warning tier — a sound spec
prints exactly `no violations`). The note-prose guidance now also says a note
states the invariant, not a mutable measurement: a quoted count, threshold,
version or line number is flagged.

**D23 — no dead backlog scan-ignore entry.** `apg init` and `apg project start`'s
layout self-heal no longer write an `apg/backlog/**` entry into the user-owned
`apg/config.json` scan `ignore` list (`BACKLOG_IGNORE_GLOB` and its append are
removed). Backlog markdown is kept out of every scan by the tool-owned `apg/`
layout exclusion — the ingestor's `under_apg_layout` blacklist and the
structural walk's prune of the top-level `apg/` directory — and no `ignore` rule
is involved; AGENTS.md's *Scan exclusion (both modes)* now says so. This
repository's own committed `apg/config.json` still carries the pre-fix entry, a
no-op the binary no longer writes and a heal preserves by design.

**Verification.** The release gate `scripts/gate.sh --e2e-full` is run at this
release HEAD; it exercises the release-version guards that read the version
surfaces from disk, the complete cargo e2e tier (real-frontend acceptance scans
included), the suite type check, `bun test`, `node --test`, and the
opencode-suite boundary e2e.

**No durable-spec model change — no migration required.** The release adds
durable-spec *content* but no layer, node type, edge kind or cardinality, so no
`### Migration` subsection is emitted and `apg upgrade` slices an empty
migration range. The layout version stays on the `0.x` line; a checkout advances
its layout through the normal post-install `apg upgrade` (or `apg init` on a
fresh tree) and needs no manual migration.

**Known limitations (accepted).** `apg/.scratch/defects.md` was reviewed before
this cut: **no `Open` item remains** — D23 (the dead backlog scan-ignore entry)
was fixed on main by `d23-backlog-ignore` (`f151df318`) plus the layout-scaffold
follow-ups (`64a15f222`, `ddc519ff3`) and this release gate is its verification.
The items below are the tracker's accepted / out-of-scope entries, plus the
known limitation carried forward from the v0.36.0 entry, with their reasons:

- **Rust-frontend macro-argument call extraction** — needs macro expansion in the
  rust-analyzer-based frontend; belongs to a rust-frontend change-set.
- **Scan-performance programme** (02 double ingest, 04/09 status walks, 11 Java
  O(all), 12 whole-DB copy, 13 universe materialisation; 03/05/06/07/08
  unreverified) — performance, not stability; a measured programme of its own,
  not a patch release.
- **B3 git-out-of-shell** — the only Wave-B item still feature/design with no
  code (move git out of the agent shell grants into binary verbs). U2 context
  budget shipped in v0.34.0, B2 conflict resolution in v0.35.0, B1 backlog board
  in v0.36.0.
- **LadybugDB 0.22.3 rel-group mis-bind workaround** — external engine defect;
  keep the predicate per
  `implementation.note.seed-authored-digest-labels-pinned-workaround` until a
  future engine fixes endpoint binding.
- **Implementation-note limits (stability-adjacent)** — accepted with upgrade
  conditions recorded: `freshness-five-read-only-opens`,
  `freshness-facts-reads-extra-handles`,
  `freshness-read-failure-omits-transient-terminal-kind`,
  `contention-reachable-only-via-real-unreadable-db`,
  `merge-rollback-reset-failure-leaves-landed`,
  `merge-strength-opens-branch-db-under-spec-lock`,
  `scratch-guard-join-has-no-timeout`, `inverse-hold-flock-inode-identity`,
  `kill-write-pre-commit-only`, `registry-write-fails-init`,
  `record-reproduces-language-modules-vacuity-and-misses`,
  `real-scan-force-is-production-default-only`,
  `rebuild-frontends-may-not-force-recompile`.
- **Backlog-subsystem limits (v0.36.0)** — accepted with upgrade conditions
  recorded: `backlog-index-staleness-limits` (an out-of-band deletion of a
  non-newest item lingers until the next rebuild; a strict `>` can miss an edit
  in the same one-second tick as the last rebuild),
  `backlog-load-dir-limits` (a missing `apg/backlog` reads as an empty queue;
  `load_dir` is id-ordered, not rank-ordered),
  `backlog-sparse-rank-exhaustion` (an exact-boundary move renumbers the
  destination bucket), `backlog-promote-to-done-reason` (a bare `doing→done`
  promotion leaves `reason: None`, which lint flags),
  `backlog-merge-body-complexity` (O(n·m) LCS over item bodies),
  `backlog-claim-push-and-fixture-coverage` (the claim's "never push" and the
  self-heal path are covered by scratch-repo fixtures, not a configured remote).
- **`registry_merge_removes_the_project_row` has no `implemented-by`
  claimant** — completeness, not a defect (the model requires uniqueness, not
  mandatory coverage).
- **Build budget candidate (3), incremental retention** (`CARGO_INCREMENTAL=0`
  in the gate / pruning `target/debug/incremental`) — not adopted:
  `incremental/` lives inside the target root, so `--reclaim` removes it
  wholesale; disabling incremental would slow every gate run to save a small
  share of the tree, and choosing "disable" over "prune" without a measurement
  is an unmeasured policy call. Revisit in a measured build-performance
  change-set.
- **Terminal presence-probe failure keeps the `CONTENDED` verdict label**
  (D3-adjacent asymmetry) — after D3 the snapshot-read arm names a terminal
  read's cause with no contention label, while `staleness_line`'s `db_presence`
  `Err` branch still prints `CONTENDED (database … unreadable: cause)`. The probe
  has no retry machinery, so the label is the verdict category, and
  `tests/git_e2e.rs` pins that line; revisit only if the two lines must read
  identically.
- **`terraformfrontend` accepts and ignores `--cache-dir` / `--cache-key`** — the
  shared fact store owns caching; the flags are pinned in the frontend hand-off
  for uniformity and carry no per-frontend state.
- **The Bicep parser discards the resource-typed param/output type text** — only
  the literal type string is unmodelled; the type's *reference* is still drawn
  and pinned e2e.
- **Decorated declaration spans start at the first decorator (both Terraform and
  Bicep crates)** — the requirements pin 1-based inclusive lines and raw byte
  offsets, never the keyword line.
- **Bare dotfile names (`.tf`, `.tfvars`, `.bicep`, …) are matched by the root
  detector but declined by the frontends** — `Path::extension()` is `None` for a
  dotfile, and claiming it would double-claim against the structural `misc`
  stream; shared with every sibling frontend.
- **A narrow `--targets` set would mis-retarget a dropped root-module Struct** —
  unreachable under the whole-stream widening the incremental path uses; revisit
  only if per-file `--targets` scanning is exposed.
- **`.json` module targets and `--targets` filtering are e2e-only** —
  `scan::facts`/`retain` are private and the `.json` module probe is real I/O, so
  both are covered in the crate and root e2e tiers.
- **`install_panic_hook` has no direct test** — ten lines of diagnostic glue
  whose observable contract is pinned end-to-end in both e2e suites.
- **Rust-frontend edge fidelity in the Terraform/Bicep crates' own sources** —
  pre-existing rust-frontend resolution quirks with zero requirement impact
  (missing `Calls` edge and `unknown` unresolved calls); belongs to a
  rust-frontend change-set.
- **Host-side `experimental.idle` acceptance has no automated live-host
  regression** — the idle watchdog's live admission is observed at opencode
  2.4.3, but the boundary e2e pins plugin/hook registration only; a host that
  ignores the hook degrades the guard to cooperative. Revisit when the host's
  hook behaviour can be exercised end to end.
- **D13 / D15 — falsified dotted-FQN authoring slips** — the ingestor correctly
  pruned the dangling `creates`/`details` edges; the fix is plan/edge
  re-authoring at the rendered FQN, not a code change.
- **D6 item 1** — the shared-store/incremental scenario's hermetic-selection
  exclusion is correct today (it cold-scans a Go fixture and re-spawns
  `gofrontend`).

## v0.36.0

Minor release: **the main-checkout backlog queue** (B1), a **reduced —
breaking — scan CLI**, **frontend options moved into `apg/config.json`** (D22,
new [`SCANNER.md`](SCANNER.md)), **generalised distributed agent templates**
(D21), and a **docs/suite-parity release-readiness** pass. Landed across the
`backlog-board`, `scan-filter-reduction`, `scan-frontend-options` (D22),
`d21-template-genericity` (D21) and `release-readiness` change-sets.

**Breaking change — the scan CLI is flagless.** `apg scan` is now
`apg scan [dir] [--no-progress] [--force]`. The `--language`, `--exclude-path`
and `--module` flags and the positional blacklist are removed: every installed
frontend runs over the whole scan root, narrowed only by the built-in prunes
(`.gitignore`, `.git`, `target`, `node_modules`, `.worktrees`, the top-level
`apg/` layout) and the committed `apg/config.json` `ignore` list. Any script
that passed those flags must move its selection into the config `ignore` list
(or a per-frontend option, below). `--no-progress` and `--force` are unchanged:
`--force` is still a true rebuild that bypasses both reuse paths without
touching the fact store or `apg/layers/**`.

**Built-in-only `code_type` classification.** Code-type classification is now
built-in-only: the config no longer defines `default`/`types`/`structural`, and
a legacy config that still carries them is accepted but ignored and classified
by the same built-in rules (`src`, `test`, `generated`, `external`, plus `docs`
for Markdown/agent files and `config` for the structural streams).

**Frontend options in `apg/config.json` (D22).** The core scan CLI carries no
frontend-specific flag. Each scanner reads its own `frontends.<id>` object
through the `APG_CONFIG` environment variable (that object's JSON text, `{}`
when absent); the core names no frontend property, never re-parses an option,
and the stale `pylib` `--no-build-scripts` no-op tolerance is gone. The example
`build-scripts`/`dialect`/`copy-path` options now live there, and the new
`SCANNER.md` documents the scanner interface — invocation, the `APG_CONFIG`
channel, the JSONL stream, stderr and exit status — so a frontend can be built
and hosted independently.

**Backlog queue (B1).** The main checkout gains a prioritisation queue: one
`apg/backlog/<id>.md` item file per entry (the file name is the identity),
ordered by a per-state rank across five states (`later`, `next`, `now`, `doing`,
`done`) and served through the disposable `apg/.trans/backlog.db` index, which
is re-derived from the item files on every read so a pulled or hand-edited item
appears without a manual rebuild. The queue is authored through
`apg backlog add|move|rm|update|promote|complete` beside `sync`/`rebuild`/`lint`,
and the suite ships `apg_backlog` (board/list) plus `apg_backlog_add`,
`apg_backlog_move`, `apg_backlog_update`, `apg_backlog_rm` and
`apg_backlog_promote`, granted to the navigator. A committed `durable` flag
selects durable (tracked) or local (gitignored) mode; both modes exclude
`apg/backlog/**` from scanning, and the freshness key is backlog-blind so a
backlog-only commit leaves the graph fresh. `apg init` (and `apg project start`'s
self-heal) heals the layout additively — the `durable` flag, the
`apg/backlog/**` ignore glob, the local `.gitignore` entry, the whole tracked
set switched in one step, and the `apg/backlog/** merge=apg-durable-node`
`.gitattributes` binding registered to the same merge driver as `apg/layers/**`.
The project lifecycle integrates with the queue: `apg project start --claim
<item-id>` claims an item into `doing` (one local commit in durable mode) before
the worktree is cut, `apg project delete` releases it to its stored pre-claim
bucket, and `apg project merge` lands it as `done` with `reason: merged` inside
the single squashed merge commit. The suite's `apg_project` tool forwards
`claim` on `start`.

**Template genericity (D21).** The distributed agent templates no longer leak
this repository's build/gate specifics into every project: the navigator's
gate/build paragraph and tracked-file inventory, the three writers' shared
ownership paragraph, and agent-builder's unlabelled example fragments were
generalised or explicitly framed, while agent-builder's guarded parts, the
navigator frontmatter/allowlist and the pinned prose were preserved. The
regression pin
`install::tests::unit::distributed_agent_templates_carry_no_unframed_repo_specific_marker`
guards the corpus, and the durable spec gains
`requirements.requirement.prompt-corpus-repo-generic` /
`solution.constraint.prompt-corpus-repo-generic`.

**Docs and suite parity (release-readiness).** `AGENTS.md`, `README.md` and the
navigator template were reconciled with the shipped behaviour: built-in-only
`code_type`, the complete suite-tool lists, the Rust `tests.rs` test marker, and
the config `version`/`context` keys. The navigator's six `apg_backlog*` grants
and their usage line landed, and the D18 pin now also covers them;
`apg_project start --claim` gained its suite forwarding, description and
bun/boundary tests.

**Verification.** The release gate `scripts/gate.sh --e2e-full` is run at this
release HEAD; it exercises the release-version guards that read the version
surfaces from disk, the complete cargo e2e tier (real-frontend acceptance scans
included), the suite type check, `bun test`, `node --test`, and the
opencode-suite boundary e2e. It is also the verification step recorded for D21
and D22.

**No durable-spec model change — no migration required.** The release adds
durable-spec *content* but no layer, node type or edge kind. The backlog is a
file store plus config and tools — not a spec layer — so no `### Migration`
subsection is emitted and `apg init` re-slices an empty migration range. The
layout additions (the `durable` flag, the `apg/backlog/**` ignore glob and merge
binding, and the local `.gitignore` entry) are healed additively by the normal
post-install `apg init`; a checkout that runs it needs no manual migration.

**Known limitations (accepted).** `apg/.scratch/defects.md` was reviewed before
this cut: **no `Open` item remains** — D21 (`342dc6bf6`) and D22 (`fd450e84b`)
are fixed, and this release gate is their verification. The items below are the
tracker's accepted / out-of-scope entries, carried with their reasons:

- **Rust-frontend macro-argument call extraction** — needs macro expansion in the
  rust-analyzer-based frontend; belongs to a rust-frontend change-set.
- **Scan-performance programme** (02 double ingest, 04/09 status walks, 11 Java
  O(all), 12 whole-DB copy, 13 universe materialisation; 03/05/06/07/08
  unreverified) — performance, not stability; a measured programme of its own,
  not a patch release.
- **B3 git-out-of-shell** — the only Wave-B item still feature/design with no
  code (move git out of the agent shell grants into binary verbs). U2 context
  budget shipped in v0.34.0, B2 conflict resolution in v0.35.0, B1 backlog board
  in this release.
- **LadybugDB 0.22.3 rel-group mis-bind workaround** — external engine defect;
  keep the predicate per
  `implementation.note.seed-authored-digest-labels-pinned-workaround` until a
  future engine fixes endpoint binding.
- **Implementation-note limits (stability-adjacent)** — accepted with upgrade
  conditions recorded: `freshness-five-read-only-opens`,
  `freshness-facts-reads-extra-handles`,
  `freshness-read-failure-omits-transient-terminal-kind`,
  `contention-reachable-only-via-real-unreadable-db`,
  `merge-rollback-reset-failure-leaves-landed`,
  `merge-strength-opens-branch-db-under-spec-lock`,
  `scratch-guard-join-has-no-timeout`, `inverse-hold-flock-inode-identity`,
  `kill-write-pre-commit-only`, `registry-write-fails-init`,
  `record-reproduces-language-modules-vacuity-and-misses`,
  `real-scan-force-is-production-default-only`,
  `rebuild-frontends-may-not-force-recompile`, plus the carried
  `seed-reanchor-state-only` / `seed-reanchor-skips-fact-store-record`.
- **Backlog-subsystem limits (new in v0.36.0)** — accepted with upgrade
  conditions recorded: `backlog-index-staleness-limits` (an out-of-band
  deletion of a non-newest item lingers until the next rebuild; a strict `>`
  can miss an edit in the same one-second tick as the last rebuild),
  `backlog-load-dir-limits` (a missing `apg/backlog` reads as an empty queue;
  `load_dir` is id-ordered, not rank-ordered),
  `backlog-sparse-rank-exhaustion` (an exact-boundary move renumbers the
  destination bucket), `backlog-promote-to-done-reason` (a bare `doing→done`
  promotion leaves `reason: None`, which lint flags),
  `backlog-merge-body-complexity` (O(n·m) LCS over item bodies),
  `backlog-claim-push-and-fixture-coverage` (the claim's "never push" and the
  self-heal path are covered by scratch-repo fixtures, not a configured remote).
- **`registry_merge_removes_the_project_row` has no `implemented-by`
  claimant** — completeness, not a defect (the model requires uniqueness, not
  mandatory coverage).
- **Build budget candidate (3), incremental retention** (`CARGO_INCREMENTAL=0`
  in the gate / pruning `target/debug/incremental`) — not adopted:
  `incremental/` lives inside the target root, so `--reclaim` removes it
  wholesale; disabling incremental would slow every gate run to save a small
  share of the tree, and choosing "disable" over "prune" without a measurement
  is an unmeasured policy call. Revisit in a measured build-performance
  change-set.
- **Terminal presence-probe failure keeps the `CONTENDED` verdict label**
  (D3-adjacent asymmetry) — after D3 the snapshot-read arm names a terminal
  read's cause with no contention label, while `staleness_line`'s `db_presence`
  `Err` branch still prints `CONTENDED (database … unreadable: cause)`. The probe
  has no retry machinery, so the label is the verdict category, and
  `tests/git_e2e.rs` pins that line; revisit only if the two lines must read
  identically.
- **`terraformfrontend` accepts and ignores `--cache-dir` / `--cache-key`** — the
  shared fact store owns caching; the flags are pinned in the frontend hand-off
  for uniformity and carry no per-frontend state.
- **The Bicep parser discards the resource-typed param/output type text** — only
  the literal type string is unmodelled; the type's *reference* is still drawn
  and pinned e2e.
- **Decorated declaration spans start at the first decorator (both Terraform and
  Bicep crates)** — the requirements pin 1-based inclusive lines and raw byte
  offsets, never the keyword line.
- **Bare dotfile names (`.tf`, `.tfvars`, `.bicep`, …) are matched by the root
  detector but declined by the frontends** — `Path::extension()` is `None` for a
  dotfile, and claiming it would double-claim against the structural `misc`
  stream; shared with every sibling frontend.
- **A narrow `--targets` set would mis-retarget a dropped root-module Struct** —
  unreachable under the whole-stream widening the incremental path uses; revisit
  only if per-file `--targets` scanning is exposed.
- **`.json` module targets and `--targets` filtering are e2e-only** —
  `scan::facts`/`retain` are private and the `.json` module probe is real I/O, so
  both are covered in the crate and root e2e tiers.
- **`install_panic_hook` has no direct test** — ten lines of diagnostic glue
  whose observable contract is pinned end-to-end in both e2e suites.
- **Rust-frontend edge fidelity in the Terraform/Bicep crates' own sources** —
  pre-existing rust-frontend resolution quirks with zero requirement impact
  (missing `Calls` edge and `unknown` unresolved calls); belongs to a
  rust-frontend change-set.
- **Host-side `experimental.idle` acceptance has no automated live-host
  regression** — the idle watchdog's live admission is observed at opencode
  2.4.3, but the boundary e2e pins plugin/hook registration only; a host that
  ignores the hook degrades the guard to cooperative. Revisit when the host's
  hook behaviour can be exercised end to end.
- **D13 / D15 — falsified dotted-FQN authoring slips** — the ingestor correctly
  pruned the dangling `creates`/`details` edges; the fix is plan/edge
  re-authoring at the rendered FQN, not a code change.
- **D6 item 1** — the shared-store/incremental scenario's hermetic-selection
  exclusion is correct today (it cold-scans a Go fixture and re-spawns
  `gofrontend`).

## v0.35.0

Minor release: **structural conflict resolution for the durable spec** (with the
tenth distributed agent `conflict-resolver`), **an additive `ignore` list for
scan hygiene**, **squashed single-commit project merging with an
`apg project sync` pre-pass**, the **navigator `apg_context` grant**, and the
**context-budget watchdog's per-1%-band re-admission**. Landed across the
`conflict-resolution`, scan-hygiene (`ignore`), `navigator-context-grant` (D18),
`release-blockers` (D19/D20), `squash-merge` and `merge-sync-residuals`
change-sets.

**Spec conflict resolution.** `apg spec merge-driver` is a three-way merge driver
for `apg/layers/**` node files: it merges base/ours/theirs, validates the result
with the same per-node and per-out-edge validators as the write path, and writes
it canonically — a conflicting field or an invalid result exits non-zero and
leaves the path conflicted rather than landing a bad node file. `apg init` (and
`apg project start`'s self-heal) binds `apg/layers/**` to it in `.gitattributes`
(idempotent and additive), registering the repo-local command
`apg spec merge-driver %O %A %B`. `apg spec conflicts` prints each unmerged node
file with its base/ours/theirs stages, and every graph read refuses while the
tree is unmerged, naming the same report. `apg spec resolve <fqn>` resolves one
conflicted file: it starts from a chosen side, replaces named body/properties/
edges with the chosen stage's value, validates the node, runs a
resolution-scoped lint over the tree, and stages the canonical file (or restores
it and refuses on a real violation) without committing. The new tenth
distributed agent, `conflict-resolver`, works this surface; `apg init` ships it
alongside the other nine and it is rostered in the navigator allowlist,
permissions and docs.

**Scan hygiene: the config `ignore` list.** `apg/config.json` gains an optional
additive `ignore` key using the gitignore pattern grammar (blank/comment lines
and `!` negation included). It expands into concrete exclude paths, is applied to
every structural stream and to path-less module identities, and is carried on the
frontend argv's exclude tail, so a config-ignored tree scans the same as a
deleted one and composes with narrower `--exclude-path`/`--module` exclusions.
The list is part of the cache key and reuse identity, so changing it invalidates
recorded reuse, and it narrows feedback pruning. README documents the key; e2e
covers every stream and the merge rebuild.

**Squashed project merge and `apg project sync`.** `apg project merge` now lands
exactly one squashed commit (single parent = the pre-merge default-branch tip,
tree = the merged tree) — never a fast-forward and never a two-parent merge
commit — and refuses a redundant landing whose tree already equals the target.
A behind project branch is brought current first: the new `apg project sync`
rebases it onto the default branch inside its own worktree, then re-scans and
re-verifies the branch graph; an already-current branch is a no-op and a
conflicted or failed rebase is aborted with a named refusal, leaving the branch,
worktree and default branch unchanged and the project retryable. `merge` runs
that sync before its verify gate and squashed landing. The suite's `apg_project`
tool gains `sync`, and README/AGENTS/navigator docs describe the flow.

**Navigator `apg_context` grant (D18).** The navigator's permission allowlist now
grants `apg_context` (the context-budget tool), so the handover-as-checkpoint
path the watchdog relies on is callable. A derive-based unit pin
(`navigator_template_grants_every_suite_tool_its_instructions_invoke`) fails if
any suite tool the navigator body invokes loses its last-match `allow`/`ask`
grant, and the durable spec gains
`solution.constraint.prompt-grants-cover-invoked-suite-tools`.

**Context-budget watchdog re-admission.** The idle watchdog now re-admits the
handover instruction once per 1% band of context fill and resets its band when
fill drops below the pause threshold, instead of issuing the instruction only
once per crossing.

**Release-blocker fixes (D19/D20).** The `conflict-resolver` template now
carries the pinned `apg project claim` binding literal, and `apg project start`'s
merge-driver `.gitattributes` self-heal re-anchors the copied branch scan to the
self-healed HEAD (`seed-reanchor-state-only`), so a branch created on a
self-healing checkout is no longer born stale; `project_cmd_e2e` is reconciled
with the self-heal commit(s).

**Verification.** The release gate `scripts/gate.sh --e2e-full` is the complete
e2e selection and is run at this release HEAD; it exercises the release-version
guards that read the version surfaces from disk, the complete cargo e2e tier
(the real-frontend acceptance scans included), the suite type check, `bun test`,
`node --test`, and the opencode-suite boundary e2e.

**No durable-spec model change.** The release adds durable-spec *content*
(requirement/service/constraint nodes for conflict resolution, scan hygiene, the
navigator grant and the merge/sync model) but no layer, node type or edge kind is
added or changed, so no migration is required (`apg init` re-slices an empty
migration range and writes no `### Migration` steps for this release).

**Known limitations (accepted).** The tracker `apg/.scratch/defects.md` is
reviewed for every release. Every item except **D21** is closed (`Fixed` /
`Fixed (verified)`); D13, D15 and D6 item 1 are accepted non-defects. D21 is the
one `Open` item, accounted for here (recorded, not fixed in this release):

- **D21 — the distributed `codebase-navigator` template leaks apg-repo
  build/gate specifics (Open; potential defect, extent unverified).** The shipped
  template hard-codes this repo's `cargo test --lib|unit|int|e2e` invocations,
  `scripts/gate.sh`, `--e2e`, `build-implementer`, and `src/structlib`/
  `src/pylib` although it installs into every project. A broad audit of all
  shipped templates and suite-tool prompts is required to draw the line between
  apg-suite product text and this repo's build/commands/agent roster before any
  fix; no fix is made in this release.
- **Host-side `experimental.idle` acceptance has no automated live-host
  regression.** The idle watchdog's live admission is observed at opencode
  2.4.3, but the boundary e2e pins plugin/hook registration only; a host that
  ignores the hook degrades the guard to cooperative. Revisit when the host's
  hook behaviour can be exercised end to end.
- **Rust-frontend macro-argument call extraction** — needs macro expansion in the
  rust-analyzer-based frontend; belongs to a rust-frontend change-set.
- **Scan-performance programme** (02 double ingest, 04/09 status walks, 11 Java
  O(all), 12 whole-DB copy, 13 universe materialisation; 03/05/06/07/08
  unreverified) — performance, not stability; a measured programme of its own,
  not a patch release.
- **B1 backlog board; B3 git-out-of-shell** — features/design with no code yet;
  not defects. (U2 context budget was delivered in v0.34.0; B2 conflict
  resolution is delivered in this release.)
- **LadybugDB 0.22.3 rel-group mis-bind workaround** — external engine defect;
  keep the predicate per
  `implementation.note.seed-authored-digest-labels-pinned-workaround` until a
  future engine fixes endpoint binding.
- **Implementation-note limits (stability-adjacent)** — accepted with upgrade
  conditions recorded: `freshness-five-read-only-opens`,
  `freshness-facts-reads-extra-handles`,
  `freshness-read-failure-omits-transient-terminal-kind`,
  `contention-reachable-only-via-real-unreadable-db`,
  `merge-rollback-reset-failure-leaves-landed`,
  `merge-strength-opens-branch-db-under-spec-lock`,
  `scratch-guard-join-has-no-timeout`, `inverse-hold-flock-inode-identity`,
  `kill-write-pre-commit-only`, `registry-write-fails-init`,
  `record-reproduces-language-modules-vacuity-and-misses`,
  `real-scan-force-is-production-default-only`,
  `rebuild-frontends-may-not-force-recompile`,
  `seed-reanchor-skips-fact-store-record`.
- **`registry_merge_removes_the_project_row` has no `implemented-by`
  claimant** — completeness, not a defect (the model requires uniqueness, not
  mandatory coverage).
- **Build budget candidate (3), incremental retention** (`CARGO_INCREMENTAL=0`
  in the gate / pruning `target/debug/incremental`) — not adopted: `incremental/`
  lives inside the target root, so `--reclaim` removes it wholesale; disabling
  incremental would slow every gate run to save a small share of the tree, and
  choosing "disable" over "prune" without a measurement is an unmeasured policy
  call. Revisit in a measured build-performance change-set.
- **Terminal presence-probe failure keeps the `CONTENDED` verdict label**
  (D3-adjacent asymmetry) — after D3 the snapshot-read arm names a terminal
  read's cause with no contention label, while `staleness_line`'s `db_presence`
  `Err` branch still prints `CONTENDED (database … unreadable: cause)`. The probe
  has no retry machinery, so the label is the verdict category, and
  `tests/git_e2e.rs` pins that line; revisit only if the two lines must read
  identically.
- **`terraformfrontend` accepts and ignores `--cache-dir` / `--cache-key`** — the
  shared fact store owns caching; the flags are pinned in the frontend hand-off
  for uniformity and carry no per-frontend state.
- **The Bicep parser discards the resource-typed param/output type text** — only
  the literal type string is unmodelled; the type's *reference* is still drawn
  and pinned e2e.
- **Decorated declaration spans start at the first decorator (both Terraform and
  Bicep crates)** — the requirements pin 1-based inclusive lines and raw byte
  offsets, never the keyword line.
- **Bare dotfile names (`.tf`, `.tfvars`, `.bicep`, …) are matched by the root
  detector but declined by the frontends** — `Path::extension()` is `None` for a
  dotfile, and claiming it would double-claim against the structural `misc`
  stream; shared with every sibling frontend.
- **A narrow `--targets` set would mis-retarget a dropped root-module Struct** —
  unreachable under the whole-stream widening the incremental path uses; revisit
  only if per-file `--targets` scanning is exposed.
- **`.json` module targets and `--targets` filtering are e2e-only** —
  `scan::facts`/`retain` are private and the `.json` module probe is real I/O, so
  both are covered in the crate and root e2e tiers.
- **`install_panic_hook` has no direct test** — ten lines of diagnostic glue
  whose observable contract is pinned end-to-end in both e2e suites.
- **Rust-frontend edge fidelity in the Terraform/Bicep crates' own sources** —
  pre-existing rust-frontend resolution quirks with zero requirement impact
  (missing `Calls` edge and `unknown` unresolved calls); belongs to a
  rust-frontend change-set.
- **D13 / D15 — falsified dotted-FQN authoring slips** — the ingestor correctly
  pruned the dangling `creates`/`details` edges; the fix is plan/edge
  re-authoring at the rendered FQN, not a code change.
- **D6 item 1** — the shared-store/incremental scenario's hermetic-selection
  exclusion is correct today (it cold-scans a Go fixture and re-spawns
  `gofrontend`).

## v0.34.1

Patch release: **`apg init` now ships every suite library its plugins import**,
so the `apg_context` context-budget plugin loads on a fresh install. Shipped as a
fix change-set merged to main at `9ac703b69` (`apg spec lint` clean and
`apg plan verify` green before merge).

**The installer ships every imported lib.** `src/install.rs` gained a `SUITE_LIBS`
manifest (`apg.ts` and `context_budget.ts`) beside `SUITE_TOOLS`, and
`install_suite` installs every listed lib next to the plugins. v0.34.0 shipped
`plugins/apg_context.ts`, which imports `../lib/context_budget.ts`, without that
lib, so opencode discarded the plugin and silently lost the context-budget tool
and guard on fresh 0.34.0 installs.

**Fail loud on a missing import.** A parameterised helper
`missing_suite_lib_imports(tools, libs)` scans each shipped tool for
`../lib/<name>` imports, and `apg init` prints one non-fatal named warning per
plugin whose imported lib is not shipped — so a future tool/lib mismatch is
reported rather than silently dropping the plugin.

**Invariant test and count reconciliation.** A new pure unit test
`install::tests::unit::every_suite_tool_lib_import_is_a_shipped_lib` pins that
every shipped tool's `../lib/<name>` import resolves to a shipped lib. The two
`tests/main_e2e.rs` init suite-file count pins were reconciled to count the
tools + every shipped lib + the guide (`54b439ffd`, `9ac703b69`).

**Verification.** The release gate `scripts/gate.sh --e2e-full` is green:
`cargo test --lib` 330/330, suite 154 pass / 19 skip / 0 fail, `node --test`
15/15, the complete e2e selection 28/28 binaries, and the opencode-suite
boundary e2e 19/19.

**No durable-spec model change.** The change-set touches durable-spec *content*
(requirements/solution nodes), not the model: no layer, node type or edge kind
was added or changed, so no migration is required (`apg init` re-slices an empty
migration range and writes no `### Migration` steps for this release).

**Known limitations (accepted).** No `Open` item remains in
`apg/.scratch/defects.md` — D1–D17 are `Fixed (verified)`. The only non-defect
acceptances recorded inside those sections remain the falsified dotted-FQN
authoring slips D13/D15 (the ingestor correctly pruned the dangling edges; no
code fix) and D6 item 1 (its hermetic-selection exclusion is correct today). The
following items are accepted / out of scope for this release:

- **Rust-frontend macro-argument call extraction** — needs macro expansion in the
  rust-analyzer-based frontend; belongs to a rust-frontend change-set.
- **Scan-performance programme** (02 double ingest, 04/09 status walks, 11 Java
  O(all), 12 whole-DB copy, 13 universe materialisation; 03/05/06/07/08
  unreverified) — performance, not stability; a measured programme of its own,
  not a patch release.
- **B1 backlog board; B2 conflict resolution; B3 git-out-of-shell** —
  features/design with no code yet; not defects (U2 context budget was delivered
  in v0.34.0).
- **LadybugDB 0.22.3 rel-group mis-bind workaround** — external engine defect;
  keep the predicate per
  `implementation.note.seed-authored-digest-labels-pinned-workaround` until a
  future engine fixes endpoint binding.
- **Implementation-note limits (stability-adjacent)** — accepted with upgrade
  conditions recorded: `freshness-five-read-only-opens`,
  `freshness-facts-reads-extra-handles`,
  `freshness-read-failure-omits-transient-terminal-kind`,
  `contention-reachable-only-via-real-unreadable-db`,
  `merge-rollback-reset-failure-leaves-landed`,
  `merge-strength-opens-branch-db-under-spec-lock`,
  `scratch-guard-join-has-no-timeout`, `inverse-hold-flock-inode-identity`,
  `kill-write-pre-commit-only`, `registry-write-fails-init`,
  `record-reproduces-language-modules-vacuity-and-misses`,
  `real-scan-force-is-production-default-only`,
  `rebuild-frontends-may-not-force-recompile`.
- **`registry_merge_removes_the_project_row` has no `implemented-by`
  claimant** — completeness, not a defect (the model requires uniqueness, not
  mandatory coverage).
- **Build budget candidate (3), incremental retention** (`CARGO_INCREMENTAL=0`
  in the gate / pruning `target/debug/incremental`) — not adopted: `incremental/`
  lives inside the target root, so `--reclaim` removes it wholesale; disabling
  incremental would slow every gate run to save a small share of the tree, and
  choosing "disable" over "prune" without a measurement is an unmeasured policy
  call. Revisit in a measured build-performance change-set.
- **Terminal presence-probe failure keeps the `CONTENDED` verdict label**
  (D3-adjacent asymmetry) — after D3 the snapshot-read arm names a terminal
  read's cause with no contention label, while `staleness_line`'s `db_presence`
  `Err` branch still prints `CONTENDED (database … unreadable: cause)`. The probe
  has no retry machinery, so the label is the verdict category, and
  `tests/git_e2e.rs` pins that line; revisit only if the two lines must read
  identically.
- **`terraformfrontend` accepts and ignores `--cache-dir` / `--cache-key`** — the
  shared fact store owns caching; the flags are pinned in the frontend hand-off
  for uniformity and carry no per-frontend state.
- **The Bicep parser discards the resource-typed param/output type text** — only
  the literal type string is unmodelled; the type's *reference* is still drawn
  and pinned e2e.
- **Decorated declaration spans start at the first decorator (both Terraform and
  Bicep crates)** — the requirements pin 1-based inclusive lines and raw byte
  offsets, never the keyword line.
- **Bare dotfile names (`.tf`, `.tfvars`, `.bicep`, …) are matched by the root
  detector but declined by the frontends** — `Path::extension()` is `None` for a
  dotfile, and claiming it would double-claim against the structural `misc`
  stream; shared with every sibling frontend.
- **A narrow `--targets` set would mis-retarget a dropped root-module Struct** —
  unreachable under the whole-stream widening the incremental path uses; revisit
  only if per-file `--targets` scanning is exposed.
- **`.json` module targets and `--targets` filtering are e2e-only** —
  `scan::facts`/`retain` are private and the `.json` module probe is real I/O, so
  both are covered in the crate and root e2e tiers.
- **`install_panic_hook` has no direct test** — ten lines of diagnostic glue
  whose observable contract is pinned end-to-end in both e2e suites.
- **Rust-frontend edge fidelity in the Terraform/Bicep crates' own sources** —
  pre-existing rust-frontend resolution quirks with zero requirement impact
  (missing `Calls` edge and `unknown` unresolved calls); belongs to a
  rust-frontend change-set.

## v0.34.0

Minor release: the **navigator context-budget guard**, shipped as change-set
`navigator-context-budget` (merged to main as a fast-forward at `7b34871dd`;
20 tasks across five phases, stage-9 reviews green, all 13 Feedback resolved,
`apg plan verify` green).

**Pure budget library.** New `opencode-suite/lib/context_budget.ts` holds the
whole decision surface as pure, testable functions: token-fill arithmetic over a
session's messages and the model's context limit, the policy parser for the
`context` config section, threshold/hysteresis banding (a nudge rearms only
below a lower boundary), a stable nudge text, the `maxTokens` clamp, the
effective-policy report, handover validation and resume-text rendering, and the
enforcement levels with a bounded watchdog and its interrupt decision. A
malformed or absent `context` section leaves the guard inert at default
thresholds instead of failing a session.

**`apg_context` tool.** New `opencode-suite/tools/apg_context.ts` exposes the
guard as the `apg_context` tool (`status`, `policy`, `handover`) and registers
exactly three hooks — `context`, `compaction` and `experimental.idle` — so the
fill is measured at each step, the compaction boundary is observed, and the idle
watchdog can interrupt a runaway session. `apg init` ships it (with the library)
through `SUITE_TOOLS` in `src/install.rs`, so a fresh install carries the plugin;
the shipped-source checks pin the shipped tool set
(`install::tests::unit::suite_tools_ship_the_context_budget_plugin`).

**Configuration and protocol.** `apg/config.json` gains a `context` section
(pause/rearm thresholds, enforcement level, handover policy, `maxTokens`), and
`opencode-suite/agents/codebase-navigator.md` documents the navigator's
task-boundary protocol: check the budget, write a handover at the boundary, and
resume from it. The Rust proofs live in `tests/version_gate_e2e.rs` and
`src/classify/tests.rs` (the new section cannot alter code classification).

**Verification.** `opencode-suite/tests/context_budget.test.ts` pins the pure
library; `opencode-suite/tests/boundary.e2e.test.ts` gains opt-in real-I/O cases
(`APG_SUITE_E2E=1`) for the tool against a scratch checkout. The release gate
`scripts/gate.sh --e2e-full` is green: `cargo test --lib` 329/329, suite 154
pass / 19 skip / 0 fail, `node --test` 15/15, the complete e2e selection 28/28
binaries, and the opencode-suite boundary e2e 19/19.

**No durable-spec model change.** No layer, node type or edge kind was added or
changed, so no migration is required (`apg init` re-slices an empty migration
range and writes no `### Migration` steps for this release).

**Known limitations (accepted).** No `Open` item remains in
`apg/.scratch/defects.md` — D1–D17 are `Fixed (verified)`. The only non-defect
acceptances recorded inside those sections remain the falsified dotted-FQN
authoring slips D13/D15 (the ingestor correctly pruned the dangling edges; no
code fix) and D6 item 1 (its hermetic-selection exclusion is correct today). The
following items are accepted / out of scope for this release:

- **Rust-frontend macro-argument call extraction** — needs macro expansion in the
  rust-analyzer-based frontend; belongs to a rust-frontend change-set.
- **Scan-performance programme** (02 double ingest, 04/09 status walks, 11 Java
  O(all), 12 whole-DB copy, 13 universe materialisation; 03/05/06/07/08
  unreverified) — performance, not stability; a measured programme of its own,
  not a patch release.
- **U2 context budget; B1 backlog board; B2 conflict resolution; B3
  git-out-of-shell** — features/design with no code yet; not defects. The U2
  context-budget feature is **delivered by this release's `apg_context`**; the
  tracker row is superseded for U2 and only B1/B2/B3 remain unimplemented.
- **LadybugDB 0.22.3 rel-group mis-bind workaround** — external engine defect;
  keep the predicate per
  `implementation.note.seed-authored-digest-labels-pinned-workaround` until a
  future engine fixes endpoint binding.
- **Implementation-note limits (stability-adjacent)** — accepted with upgrade
  conditions recorded: `freshness-five-read-only-opens`,
  `freshness-facts-reads-extra-handles`,
  `freshness-read-failure-omits-transient-terminal-kind`,
  `contention-reachable-only-via-real-unreadable-db`,
  `merge-rollback-reset-failure-leaves-landed`,
  `merge-strength-opens-branch-db-under-spec-lock`,
  `scratch-guard-join-has-no-timeout`, `inverse-hold-flock-inode-identity`,
  `kill-write-pre-commit-only`, `registry-write-fails-init`,
  `record-reproduces-language-modules-vacuity-and-misses`,
  `real-scan-force-is-production-default-only`,
  `rebuild-frontends-may-not-force-recompile`.
- **`registry_merge_removes_the_project_row` has no `implemented-by`
  claimant** — completeness, not a defect (the model requires uniqueness, not
  mandatory coverage).
- **Build budget candidate (3), incremental retention** (`CARGO_INCREMENTAL=0`
  in the gate / pruning `target/debug/incremental`) — not adopted: `incremental/`
  lives inside the target root, so `--reclaim` removes it wholesale; disabling
  incremental would slow every gate run to save a small share of the tree, and
  choosing "disable" over "prune" without a measurement is an unmeasured policy
  call. Revisit in a measured build-performance change-set.
- **Terminal presence-probe failure keeps the `CONTENDED` verdict label**
  (D3-adjacent asymmetry) — after D3 the snapshot-read arm names a terminal
  read's cause with no contention label, while `staleness_line`'s `db_presence`
  `Err` branch still prints `CONTENDED (database … unreadable: cause)`. The probe
  has no retry machinery, so the label is the verdict category, and
  `tests/git_e2e.rs` pins that line; revisit only if the two lines must read
  identically.
- **`terraformfrontend` accepts and ignores `--cache-dir` / `--cache-key`** — the
  shared fact store owns caching; the flags are pinned in the frontend hand-off
  for uniformity and carry no per-frontend state.
- **The Bicep parser discards the resource-typed param/output type text** — only
  the literal type string is unmodelled; the type's *reference* is still drawn
  and pinned e2e.
- **Decorated declaration spans start at the first decorator (both Terraform and
  Bicep crates)** — the requirements pin 1-based inclusive lines and raw byte
  offsets, never the keyword line.
- **Bare dotfile names (`.tf`, `.tfvars`, `.bicep`, …) are matched by the root
  detector but declined by the frontends** — `Path::extension()` is `None` for a
  dotfile, and claiming it would double-claim against the structural `misc`
  stream; shared with every sibling frontend.
- **A narrow `--targets` set would mis-retarget a dropped root-module Struct** —
  unreachable under the whole-stream widening the incremental path uses; revisit
  only if per-file `--targets` scanning is exposed.
- **`.json` module targets and `--targets` filtering are e2e-only** —
  `scan::facts`/`retain` are private and the `.json` module probe is real I/O, so
  both are covered in the crate and root e2e tiers.
- **`install_panic_hook` has no direct test** — ten lines of diagnostic glue
  whose observable contract is pinned end-to-end in both e2e suites.
- **Rust-frontend edge fidelity in the Terraform/Bicep crates' own sources** —
  pre-existing rust-frontend resolution quirks with zero requirement impact
  (missing `Calls` edge and `unknown` unresolved calls); belongs to a
  rust-frontend change-set.

## v0.33.0

Minor release: the **Terraform** and **Bicep** frontends, and their wiring through
the build, scan, ingest, packaging and documentation surfaces. Shipped as
change-set `iac-frontends` (merged to main at `a5159b159`; 82 tasks across six
phases, stage-9 reviews green, `apg plan verify` green).

**Terraform frontend.** `src/terraformlib` is a standalone `terraformfrontend`
binary built on `hcl-edit =0.10.0` (plus `serde`/`serde_json`, no C compiler).
It is self-contained and never shells out, so it needs no tool on `PATH` at scan
time. It claims `.tf`, `.tfvars`, `.tf.json`, `.tfvars.json`, `.tofu`,
`.tofu.json`, `.tftest.hcl`, `.tofutest.hcl` and `.terraform.lock.hcl` in any
letter case (plain `.hcl`/`.json` are not claimed), pruning `.terraform`. Module
identity is the repo-relative directory — the repository root renders
`terraform.`. Block Structs cover resource/data (two labels),
variable/output/module/provider/check/run (one label) and the unlabelled block
kinds, with tfvars and lock facts, duplicate declarations kept once and
reported, newline recovery, and 1-based inclusive lines over raw byte offsets
(BOM-aware, CRLF-as-one-break). Symbol and file-dependency resolution draws
`module-source`/`override` edges to the unrooted repo-relative File FQN:
local vs registry/git/absolute module sources, override-file merging on the base
module, `tofu` shadowing of the same-base `.tf` family, unmatched overrides
dropped and reported, and unresolved categories for computed sources, missing or
escaping local paths, undeclared providers and dynamic iterators. Code type
`terraform`; opaque-id prefix `tf`.

**Bicep frontend.** `src/biceplib` is a standalone `bicepfrontend` binary with a
hand-written parser (`serde`/`serde_json` only), self-contained and tool-less at
scan time. It claims `.bicep` and `.bicepparam` in any letter case and models one
module per file (`bicep.<repo-relative path>`). Declarations cover
param/var/output/type/func/resource/module/using/extends/targetScope/extension/
assert/test, child resources (`parent::child`) and imports, plus `.bicepparam`
`using`. File edges `module`/`using`/`extends`/`import` target the unrooted
repo-relative File FQN. Duplicate declarations keep the first and report, with
newline/closer error recovery, 1-based inclusive lines over raw byte offsets
(BOM-aware), registry-vs-missing-local module-path classification, and
unresolved categories. Code type `bicep`; opaque-id prefix `bp`.

**Integration.** `build.rs` stages, dispatches and watches both crates — now
**eight** standalone crate builds, all nested under
`<checkout-root>/frontend-crates` — and both are in the default
`APG_BUILD_FRONTENDS`. `src/frontends.rs` gains detection, registry,
empty `scan_time_tools`, `honours_module_flag` and `id_prefix_for` arms;
`src/layers::LANGUAGE_ROOTS` now holds **25** ids (adding `terraform` and
`bicep`). `src/classify.rs` classifies both languages (a `.terraform` directory
is `external`), `src/incremental/language.rs` routes the new suffixes with the
whole-stream widening, and `src/structlib/src/discovery.rs` hands both trees to
their frontends and adds `.terraform` to `EXCLUDED_DIRS`. Ingest admits the six
new Struct→File `uses` kinds (`module-source`/`override` and
`module`/`using`/`extends`/`import`) and the empty root `terraform.` module; the
projection rules version is **6**.

**Packaging and docs.** New `Formula/apg-terraform.rb` and
`Formula/apg-bicep.rb` join the split formulae (13 total), with the `scanner`
caveats updated; `install.sh`, `.github/workflows/release.yml` (arm64 bottles and
the `apg-terraform-linux-*`/`apg-bicep-linux-*` packages) and `scripts/gate.sh`
(eight-crate budget/reclaim/selftest, and the hermetic excludes
`terraform_scan_e2e`/`bicep_scan_e2e`) follow. `AGENTS.md` and `README.md`
document the two frontends in the dependency-contract table, the scan usage and
the language list.

**Verification.** Observed before the merge (on the `iac-frontends` HEAD): the
root default suite `cargo test --lib` 327/327; the `terraform_scan_e2e` suite
7/7 and the `bicep_scan_e2e` suite 13/13; both `main_e2e` auto-detection cases
green; the crate tiers Terraform unit+int 55/55 plus e2e 13/13, and Bicep
unit+int 43/43 plus e2e 13/13. The release gate for this tag is
`scripts/gate.sh --e2e-full` (the complete e2e selection, both scan suites
included); its result is recorded in the release-session report.

**No durable-spec model change.** The spec gained Terraform and Bicep
requirements/domain/solution nodes, but no layer, node type or edge kind was
added or changed, so no migration is required (`apg init` re-slices an empty
migration range and writes no `### Migration` steps for this release).

**Known limitations (accepted).** No `Open` item remains in
`apg/.scratch/defects.md` — D1–D16 are `Fixed (verified)`, and the only
non-defect acceptances recorded inside those sections are the falsified
dotted-FQN authoring slips D13/D15 (the ingestor correctly pruned the dangling
edges; no code fix) and D6 item 1 (its hermetic-selection exclusion is correct
today). The following items are accepted / out of scope for this release:

- **`terraformfrontend` accepts and ignores `--cache-dir` / `--cache-key`** —
  the shared fact store owns caching; the flags are pinned in the frontend
  hand-off for uniformity and carry no per-frontend state. Revisit if a
  frontend ever needs its own cache.
- **The Bicep parser discards the resource-typed param/output type text** — only
  the literal type string is unmodelled (`Parser::typed`,
  `src/biceplib/src/parse.rs`); the type's *reference* is still drawn and pinned
  e2e. Add a `Decl` field if a requirement ever models the literal.
- **Decorated declaration spans start at the first decorator (both crates)** —
  the requirements pin 1-based inclusive lines and raw byte offsets, never the
  keyword line; the enclosing unit is the decorated declaration. Change only if
  a consumer needs the keyword line.
- **Bare dotfile names (`.tf`, `.tfvars`, `.bicep`, …) are matched by the root
  detector but declined by the frontends** — `Path::extension()` is `None` for a
  dotfile, and claiming it would double-claim against the structural `misc`
  stream. Shared with every sibling frontend; intentional and consistent across
  full and incremental scans.
- **A narrow `--targets` set would mis-retarget a dropped root-module Struct** —
  the root `terraform.` module's Struct is dropped by the module-flag filter
  before retargeting; unreachable under the whole-stream widening the incremental
  path uses. Revisit only if per-file `--targets` scanning is exposed.
- **`.json` module targets and `--targets` filtering are e2e-only** —
  `scan::facts`/`retain` are private and the `.json` module probe is real I/O
  (`root.join(path).is_file()`), which would make an int fixture e2e by the tier
  law. Both cases are covered in the crate and root e2e tiers.
- **`install_panic_hook` has no direct test** — ten lines of diagnostic glue;
  its observable contract (the failure reason as the last stderr line) is pinned
  end-to-end in both e2e suites.
- **Rust-frontend edge fidelity in the two new crates' own sources** —
  pre-existing rust-frontend resolution quirks with zero requirement impact (the
  graph has no `Calls` edge from `rust.bicepfrontend.scan.run` to
  `rust.bicepfrontend.diag.error_summary`, and `Units::default()` / `ident` are
  recorded as `unknown` unresolved calls). Belongs to a rust-frontend
  change-set; the crates' behaviour is pinned by tests.
- **Rust-frontend macro-argument call extraction** — needs macro expansion in
  the rust-analyzer-based frontend; belongs to a rust-frontend change-set.
- **Scan-performance programme** (02 double ingest, 04/09 status walks, 11 Java
  O(all), 12 whole-DB copy, 13 universe materialisation; 03/05/06/07/08
  unreverified) — performance, not stability; a measured programme of its own,
  not a release.
- **U2 context budget; B1 backlog board; B2 conflict resolution; B3
  git-out-of-shell** — features/design with no code yet; not defects.
- **LadybugDB 0.22.3 rel-group mis-bind workaround** — external engine defect;
  keep the predicate per
  `implementation.note.seed-authored-digest-labels-pinned-workaround` until a
  future engine fixes endpoint binding.
- **Implementation-note limits (stability-adjacent)** — accepted with upgrade
  conditions recorded: `freshness-five-read-only-opens`,
  `freshness-facts-reads-extra-handles`,
  `freshness-read-failure-omits-transient-terminal-kind`,
  `contention-reachable-only-via-real-unreadable-db`,
  `merge-rollback-reset-failure-leaves-landed`,
  `merge-strength-opens-branch-db-under-spec-lock`,
  `scratch-guard-join-has-no-timeout`, `inverse-hold-flock-inode-identity`,
  `kill-write-pre-commit-only`, `registry-write-fails-init`,
  `record-reproduces-language-modules-vacuity-and-misses`,
  `real-scan-force-is-production-default-only`,
  `rebuild-frontends-may-not-force-recompile`.
- **`registry_merge_removes_the_project_row` has no `implemented-by`
  claimant** — completeness, not a defect (the model requires uniqueness, not
  mandatory coverage).
- **Build budget candidate (3), incremental retention** (`CARGO_INCREMENTAL=0`
  in the gate / pruning `target/debug/incremental`) — not adopted:
  `incremental/` lives inside the target root, so `--reclaim` removes it
  wholesale; disabling incremental would slow every gate run to save a small
  share of the tree, and choosing "disable" over "prune" without a measurement
  is an unmeasured policy call. Revisit in a measured build-performance
  change-set.
- **Terminal presence-probe failure keeps the `CONTENDED` verdict label**
  (D3-adjacent asymmetry) — after D3 the snapshot-read arm names a terminal
  read's cause with no contention label, while `staleness_line`'s `db_presence`
  `Err` branch still prints `CONTENDED (database … unreadable: cause)`. The
  probe has no retry machinery, so the label is the verdict category, and
  `tests/git_e2e.rs` pins that line; revisit only if the two lines must read
  identically.

## v0.32.6

Patch release: the release-profile build deadlock that blocked v0.32.5's build.
**v0.32.5 was tagged but never published; it is superseded by v0.32.6 and its
tag is left in place.** No v0.32.5 release was ever published, so nothing is
being replaced or withdrawn.

**Release-profile deadlock (D16).** `build.rs` nested the six standalone
frontend-crate builds at the checkout's outer cargo target root, which the outer
build holds locked for its whole run (build scripts included), so
`cargo build --release` waited forever on its own parent's
`<profile>/.cargo-build-lock`. The debug gate could not see it: the outer lock
is the debug profile's and the nested builds were always `--release`, so the
collision was release-only — the defect shipped unreleased in v0.32.5 and
wedged its Linux release jobs.

The nested builds now target `<checkout-root>/frontend-crates` — still under the
checkout's one target root (so the one-target-root-per-checkout law holds) but
outside the locked profile directory. `checkout_target_dir` (`build.rs`) is the
single guarded derivation: it applies the pure
`staging::nested_target_is_disjoint` predicate and aborts the build with a named
message when the nested directory equals the outer target root or lies inside
the outer profile dir. `frontend_crates_target_dir` is the consumer-only feeder,
`frontend_artifact` resolves `<root>/frontend-crates/release/<bin>`, and the six
`--target-dir` sites follow it. The predicate is unit-tested in the default
`cargo test --lib` gate
(`frontends::staging::tests::unit::nested_target_is_disjoint_refuses_the_outer_root_and_profile_dir`).

**Docs.** AGENTS.md's target-root/dev-artifacts section and README describe the
nested `<checkout-root>/frontend-crates` location and the structural guard, and
record that no crate-local `src/<crate>/target` is written.

**Verification.** A clean `cargo build --release` on the merge HEAD
(`0af270235`) completes with no deadlock (4m07s): `release/frontends/` holds all
twelve frontends and `frontend-crates/release/` the six standalone binaries,
with no crate-local `release/` root; `scripts/gate.sh --e2e-full` is green.

**No durable-spec model change.** No model change occurred, and no migration is
required.

**Known limitations (accepted).** D1–D16 are all closed — no `Open` item remains
in `apg/.scratch/defects.md`. The only non-defect acceptances are the falsified
dotted-FQN authoring slips D13 and D15 (the ingestor correctly pruned the
dangling edges; no code fix) and D6 item 1, whose hermetic-selection exclusion is
correct today. The following are accepted / out of scope for this patch release:

- **The nested-target guard's firing has no automated test** — any
  cargo-spawning test is e2e by the tier law and the gate adds no
  release-profile step, so the structural guard plus its unit-tested predicate is
  the debug-gate protection. Recorded as
  `implementation.note.nested-build-guard-firing-is-e2e-only`.
- **Rust-frontend macro-argument call extraction** — needs macro expansion in
  the rust-analyzer-based frontend; belongs to a rust-frontend change-set.
- **Scan-performance programme** (02 double ingest, 04/09 status walks, 11 Java
  O(all), 12 whole-DB copy, 13 universe materialisation; 03/05/06/07/08
  unreverified) — performance, not stability; a measured programme of its own,
  not a patch release.
- **U2 context budget; B1 backlog board; B2 conflict resolution; B3
  git-out-of-shell** — features/design with no code yet; not defects.
- **LadybugDB 0.22.3 rel-group mis-bind workaround** — external engine defect;
  keep the predicate per
  `implementation.note.seed-authored-digest-labels-pinned-workaround` until a
  future engine fixes endpoint binding.
- **Implementation-note limits (stability-adjacent)** — accepted with upgrade
  conditions recorded: `freshness-five-read-only-opens`,
  `freshness-facts-reads-extra-handles`,
  `freshness-read-failure-omits-transient-terminal-kind`,
  `contention-reachable-only-via-real-unreadable-db`,
  `merge-rollback-reset-failure-leaves-landed`,
  `merge-strength-opens-branch-db-under-spec-lock`,
  `scratch-guard-join-has-no-timeout`, `inverse-hold-flock-inode-identity`,
  `kill-write-pre-commit-only`, `registry-write-fails-init`,
  `record-reproduces-language-modules-vacuity-and-misses`,
  `real-scan-force-is-production-default-only`,
  `rebuild-frontends-may-not-force-recompile`.
- **`registry_merge_removes_the_project_row` has no `implemented-by`
  claimant** — completeness, not a defect (the model requires uniqueness, not
  mandatory coverage).
- **Build budget candidate (3), incremental retention** (`CARGO_INCREMENTAL=0`
  in the gate / pruning `target/debug/incremental`) — not adopted:
  `incremental/` lives inside the target root, so `--reclaim` removes it
  wholesale; disabling incremental would slow every gate run to save a small
  share of the tree, and choosing "disable" over "prune" without a measurement
  is an unmeasured policy call. Revisit in a measured build-performance
  change-set.
- **Terminal presence-probe failure keeps the `CONTENDED` verdict label**
  (D3-adjacent asymmetry) — after D3 the snapshot-read arm names a terminal
  read's cause with no contention label, while `staleness_line`'s `db_presence`
  `Err` branch still prints `CONTENDED (database … unreadable: cause)`. The
  probe has no retry machinery, so the label is the verdict category, and
  `tests/git_e2e.rs` pins that line; revisit only if the two lines must read
  identically.

## v0.32.5

Patch release: the known-defect closure set (D1–D11), the automatic build-output
budget, and the two plan-authoring set-clearing fixes (D12/D14). No open defect
remains.

**Known-defect closure (D1–D11).** Landed as `known-defect-closure` (`eef45b59e`).
The plan-coverage rule keeps its "declared intent" reading — every changed spec
claim needs a task, and the `dev-build-staging` → `src/frontends/staging.rs`
ownership claim is re-declared by a no-code-change task rather than weakening
coverage. The note-truth audit reconciled or removed every falsified
implementation note it found (including the dead `db_recorded_scan_routed` read
and its note) and established the note-reconciliation-on-code-change law plus
the review checklist that enforces it. The scan preamble's `Contended` arm now
names the snapshot read's cause and no longer labels a terminal read as
contention. The unland-trigger and guarded-rebuild wording is corrected at every
doc and shipped-prompt site (README, AGENTS.md, the navigator prompt and the
`apg_project` tool description). A release known-limitations-ledger law and its
release-runbook step now require every release entry to carry this section. The
e2e-selection nit split landed without a gate edit, and the build-artifact
footprint work removed the redundant `cargo check --all-targets` gate step,
gave the checkout one shared target root (`scripts/target-root.sh` plus
`build.rs --target-dir`), added the pinned `scripts/gate.sh --reclaim` mode with
its scratch-only `--selftest`, and corrected README's gate description.

**Automatic build-output budget.** Landed as `build-budget-d12` (`7e66243fe`).
A `build budget` gate step now runs between `cargo fmt --check` and the first
compiling cargo step. It measures the main-root set — `target/` plus the six
`src/<crate>/target` roots — and, over the budget, reclaims that same set
automatically and carries on. The budget defaults to 10 GiB (10737418240
bytes) and is overridable only through `APG_GATE_BUILD_BUDGET` (a plain integer
or a `K`/`M`/`G` binary suffix); a non-empty invalid value fails the gate closed
before any build step, and there is no CLI flag. A portable `mkdir`/PID/stale
lock spans the measure and the reclaim and is released on every exit. An
unchanged exported `CARGO_TARGET_DIR` means the step does nothing and
`--reclaim` refuses, so nothing is deleted.

**Plan-authoring bridge-set clearing (D12, D14).** `apg_plan_add` now emits a
bare `--satisfies` for a present-but-empty list (`build-budget-d12`), and the
mirrored `--prereq` clear landed in `d14-prereq-clear` (`5f69ce0ea`) via
`appendPrereq`. Together they complete the three-arm phase bridge-set contract:
replace a set, clear it, or leave it unchanged. Each helper is covered by bun
tests that import the real implementation, including the `undefined` no-op arm.

**Durable spec.** The closure added the note-reconciliation-on-code-change and
release-carries-the-known-limitations-ledger laws, and the plan-authoring fixes
added `plan-phase-bridge-sets-clearable` and `plan-writer-agent`; spec lint is
clean.

**No durable-spec model change.** No model change occurred, and no migration is
required.

**Known limitations (accepted).** D1–D15 are all closed — no open defect
remains. The only non-defect acceptances are the falsified dotted-FQN authoring
slips D13 and D15 (the ingestor correctly pruned the dangling edges; no code
fix) and D6 item 1, whose hermetic-selection exclusion is correct today. The
following are accepted / out of scope for this bugfix release:

- **Rust-frontend macro-argument call extraction** — needs macro expansion in
  the rust-analyzer-based frontend; belongs to a rust-frontend change-set.
- **Scan-performance programme** (02 double ingest, 04/09 status walks, 11 Java
  O(all), 12 whole-DB copy, 13 universe materialisation; 03/05/06/07/08
  unreverified) — performance, not stability; a measured programme of its own,
  not a patch release.
- **U2 context budget; B1 backlog board; B2 conflict resolution; B3
  git-out-of-shell** — features/design with no code yet; not defects.
- **LadybugDB 0.22.3 rel-group mis-bind workaround** — external engine defect;
  keep the predicate per
  `implementation.note.seed-authored-digest-labels-pinned-workaround` until a
  future engine fixes endpoint binding.
- **Implementation-note limits (stability-adjacent)** — accepted with upgrade
  conditions recorded: `freshness-five-read-only-opens`,
  `freshness-facts-reads-extra-handles`,
  `freshness-read-failure-omits-transient-terminal-kind`,
  `contention-reachable-only-via-real-unreadable-db`,
  `merge-rollback-reset-failure-leaves-landed`,
  `merge-strength-opens-branch-db-under-spec-lock`,
  `scratch-guard-join-has-no-timeout`, `inverse-hold-flock-inode-identity`,
  `kill-write-pre-commit-only`, `registry-write-fails-init`,
  `record-reproduces-language-modules-vacuity-and-misses`,
  `real-scan-force-is-production-default-only`,
  `rebuild-frontends-may-not-force-recompile`.
- **`registry_merge_removes_the_project_row` has no `implemented-by`
  claimant** — completeness, not a defect (the model requires uniqueness, not
  mandatory coverage).
- **Build budget candidate (3), incremental retention** (`CARGO_INCREMENTAL=0`
  in the gate / pruning `target/debug/incremental`) — not adopted:
  `incremental/` lives inside the target root, so `--reclaim` removes it
  wholesale; disabling incremental would slow every gate run to save a small
  share of the tree, and choosing "disable" over "prune" without a measurement
  is an unmeasured policy call. Revisit in a measured build-performance
  change-set.
- **Terminal presence-probe failure keeps the `CONTENDED` verdict label**
  (D3-adjacent asymmetry) — after D3 the snapshot-read arm names a terminal
  read's cause with no contention label, while `staleness_line`'s `db_presence`
  `Err` branch still prints `CONTENDED (database … unreadable: cause)`. The
  probe has no retry machinery, so the label is the verdict category, and
  `tests/git_e2e.rs` pins that line; revisit only if the two lines must read
  identically.

## v0.32.4

Patch release: freshness names contention instead of a schema difference, a
post-rebuild merge guard unlands an incomplete or stale rebuild, and the delta
readout e2e pins the printed node total.

**Freshness diagnostic (R7).** `seed_authored_identity` now carries a typed
`SeedFallback`, and a pure `seed_freshness_inputs` fold routes an unreadable
branch database to a named contention instead of a schema mismatch, while a
readable schema/authored-digest mismatch keeps its differing-input labels.
In-process test opens consult a process-wide fixture-sized database config, and
`DB_GUARD` is gone from `tests/spec_lint_e2e.rs`, so its five cases run
concurrently.

**Post-rebuild merge guard.** `project_merge_at` now unlands when the rebuilt
main graph drops a Language root the branch carried, or is not fresh against the
new HEAD, checked inside the existing post-rebuild closure before rollback. Two
new e2e scenarios cover it, and the registry merge e2e now uses a real rebuild.

**Readout parity (test-side).** The delta readout e2e asserts the printed
`database total:` equals the exact node total.

**Durable spec.** Two requirements were added
(`freshness-separates-unreadable-database-from-schema-difference` and
`merge-unlands-an-incomplete-or-stale-rebuild`), with a `scan-driver` ->
readout-e2e `implemented-by` claim, and a stale implementation note was
reconciled (removed).

**No durable-spec model change.** No model change occurred, and no migration is
required.

## v0.32.3

Patch release: durable writes stay fresh under multi-pair rel groups, a large
splice no longer exhausts the buffer pool, and the spec lint e2e tier is
de-flaked.

**Durable-write freshness.** The 0.32.2 per-pair label pinning was still
insufficient: LadybugDB 0.22.3's rel-group projection could mis-bind the *from*
node across a multi-pair `Details` group after a `MERGE`, leaving the DB-side
authored digest divergent so the next durable write refused at an identical sha
with `differing: authored digest`. `seed_authored_identity` now reads every
authored pair under a from-FQN predicate, and a deterministic red-on-revert e2e
regression guards it.

**Splice buffer pool.** The delta unresolved re-resolution's `UNWIND`-column
join defeated the primary-key index and materialised
`|UnresolvedCall| × |Function|` rows, exhausting the buffer pool on a large
splice. `resolve_delta_unresolved` now probes each target by constant-literal
primary key and scopes its garbage collection to the newly real nodes —
signature unchanged, wrong-kind semantics preserved. A regression proves the
splice is still taken on a large-unresolved fixture at the 128 MiB fixture pool,
and the scenario is excluded from the hermetic `--e2e` selection only: the
complete `--e2e-full` selection still runs it.

**Spec lint e2e flake (test-side).** The full-run `spec_lint_e2e` flake,
reproducible at five or more libtest threads, came from in-process database
opens at the engine-default ~8 TiB virtual-address reservation exhausting the
64-bit user address space and being misrendered as `differing: schema`. The five
in-process cases are now serialized by a mutex in the file itself — no assertion
weakened — with the root and product upgrades deferred and recorded as durable
notes.

**Implementation notes.** Eight implementation-layer notes were added or
updated; there is no spec delta and no new requirement.

**No durable-spec model change.** No model change occurred, and no migration is
required.

## v0.32.2

Patch release: correct scan reuse across worktrees, a forced post-merge rebuild,
and durable writes that leave the graph fresh.

**Scan reuse.** A non-forced scan that reuses another worktree's shared fact set
no longer publishes a wrong Language set: `warm_prepared` rejects a
foreign/partial record and `prepare` promotes a foreign/partial reused language,
so the stream reruns and reproduces a forced rebuild's node set.

**Merge rebuild.** `apg project merge`'s post-merge main rebuild is a forced full
load, so a Language-only corrupt index cannot land; the existing
`implemented-by` guard and unland rollback remain.

**Durable-write freshness.** `seed_authored_identity` reads each authored rel
edge per declared pair with both endpoint labels pinned, working around a
LadybugDB 0.22.3 unlabelled rel-group join mis-bind, so a durable write leaves
the graph fresh for the next mutation without a forced scan.

**No durable-spec model change.** One requirement
(`durable-write-leaves-graph-fresh`) was added — a normal spec delta, not a
model change. No migration is required.

## v0.32.1

Patch release: a merge guard for spec-violating indexes, hardened `apg init`
manifest writes, and a hermetic e2e selection.

**Merge guard.** `apg project merge`'s post-merge main rebuild now validates
every `implemented-by` target of the merged layer store against main's rebuilt
code universe, and a violation takes the existing unland rollback. A merge can
no longer land a spec-violating index: the default branch is hard-reset to the
pre-merge commit, the stale main derived index is discarded, and the project
branch and worktree stay so the merge retries once the spec is fixed.

**Init manifest hardening.** `apg init` now warns and continues — leaving the
user's package manifest untouched — when the merged manifest cannot be written.
The refusal warning distinguishes an unparseable JSON manifest from a
valid-JSON document whose root is not an object.

**Hermetic e2e.** Twenty Go-frontend-spawning scenarios are excluded from the
hermetic `scripts/gate.sh --e2e` selection; the complete `--e2e-full`
selection still runs them.

**No durable-spec model change.** One requirement
(`init-survives-a-failed-manifest-write`) was added — a normal spec delta, not
a model change. No migration is required.

## v0.32.0

Minor release: feedback follows its target (a breaking change to the plan and
review feedback cycle), complete reuse scans that no longer replay a partial
graph, and an `apg init` that refreshes an existing opencode plugin install.

**Feedback follows its target (headline, breaking).** Feedback is no longer
retained past the artifact it reviews. An explicit removal — `apg node rm`,
`apg plan rm phase|task|planned`, or `apg plan rm --force` — deletes every
Feedback whose `Reviews` edge points at a removed FQN together with its
`Reviews` edges, and reports how many it removed. A whole-tree scan prunes the
Feedback of only those targets the previous whole-tree scan emitted and the new
one no longer does — a real deletion prunes, an `apg/config.json` scope
exclusion does not — while a restricted `--module` scan reports and never
prunes. The retained `global.constraint.feedback-persists-until-reviewed` law
and the requirements that encoded it are retired, and `apg plan add` no longer
raises the misleading refusal when the surviving store holds no `Plan` record.

**Complete reuse scans.** A full scan no longer reuses a fact-store record that
cannot reproduce every node its language's stream emits, which could leave a
partial graph (a main rebuild dropping C# modules, e.g. 11 → 4). A reuse scan
now rejects a warm record that cannot reproduce its language's module
components, a non-warm full scan replaces its scaffolding record before
recording, and the files of a non-reproducing record are re-emitted rather than
promoted unchanged. Module scaffolding now records a file-less module component
— the C# namespace/solution/project chain, which carries no `File` of its own —
under its language root. An e2e pins each reuse path's five code tables —
`Language`, `Module`, `File`, `Struct` and `Function` — row for row against a
`--force` rebuild of the same tree.

**`apg init` refreshes the opencode plugin.** `apg init` now updates an existing
`~/.config/opencode/package.json` instead of writing it only when absent: it
read-merge-writes the embedded `@opencode/plugin` pin into `dependencies` and
preserves every other key and dependency; an unparseable or unreadable manifest
is left intact with a warning. It re-runs `bun install` only when the installed
plugin directory is absent or its known version differs from the embedded pin
(an unknown version skips the install), and a failed install warns rather than
failing `init`. The suite's `opencode-suite/package.json`,
`opencode-suite/bun.lock` and the embedded manifest move `@opencode/plugin` from
2.0.29 to 2.4.3.

## v0.31.1

Patch release: a registry read/write split with delegated session authorisation,
deterministic structural reuse, concurrent-read safety for the project registry,
agent-template spine-query corrections, and a C++ module-identity change that
moves the repo's C++ FQNs.

**Project registry.** Registry reads and writes run on separate paths, and
`apg init` orders its registration writes so a re-init never publishes a
half-updated row. Concurrent read-only opens of the registry retry within a
bounded window instead of failing on the first collision, and exhaust as a
named refusal that names the registry; a read overlapping a write now succeeds
rather than racing it. An acceptance test proves the read-concurrency
guarantee.

**Delegated session authorisation.** The opencode suite forwards the calling
session's ancestor chain, so a delegated (child) session is authorised for a
project through its parent's ownership instead of being refused.

**Structural reuse.** Cached structural facts are reused only when every
determining input matches: the unit and scaffolding keys cover the full input
set, a missing record is promoted rather than treated as a match, and
collection is digest-addressed. The uncalled `FactStore::put_scaffolding_all`
was removed, and the unit-key test was renamed to match the key it exercises.

**Agent templates.** The `Realises` spine query in the shipped `spec-writer`,
`codebase-navigator` and `implementation-phase-reviewer` templates named an
edge direction the graph cannot satisfy; it now traverses the spine in the
direction the model stores.

**C++ module identity.** C++ module identities are path-based under the `cpp`
language root (`cpp.cpplib*` moves to `cpp.src/cpplib*`), so the repo's C++
FQNs change; see Migration.

### Migration

- **Re-scan the layout.** C++ module and member FQNs move from `cpp.cpplib*` to
  `cpp.src/cpplib*`. Run `apg scan` with the new binary so the derived graph
  carries the new identities.
- **Rewrite C++ code references in durable nodes and plans.** Any
  `implemented-by` target, note `details` target, or plan task/planned-node FQN
  naming a `cpp.*` code identity must be updated to its new path-based
  rendering; a durable reference to the old rendering is drift.

## v0.31.0

Minor release: per-invocation sessions (a breaking CLI change), a source-comment
law with a repo-wide discipline sweep, repo-gate and opencode-suite hardening, a
bounded freshness verdict with accurate refusals, and the shared redb fact
store, project registry and `--module` selection work.

**Per-invocation sessions (headline, breaking).** Sessions are now
per-invocation and read-only by default. A durable `apg node`/`apg edge`
mutation upgrades the *same* invocation: it takes the blocking worktree `flock`
first — it waits, never fails with `EAGAIN` — then performs the node-file write,
exactly one git commit, and the database projection in one critical section,
and drops back to read-only on exit. Concurrent writers queue with no lock
error and no lost update; a read that overlaps a write never observes an empty
or partial database; a write with no session is impossible by construction; and
`apg scan` / `apg project merge` need no save+end — they simply run between
writes. **Removed:** the `apg session start|save|end|abort` subcommand and the
`apg_session` suite tool, the session daemon (`src/session.rs` coordinator,
protocol, socket and forward surface), `session_cmd`,
`write_through_with_deletes`, `Session::upgrade_to_write`/`release_write`, and
the dead `ArtifactDb` pending-ledger reads. The legacy
`PendingRemoval`/`updated` schema is retained only so a database left pending by
the retired save model is detected and rebuilt. Two named Model C acceptance
tests were added (concurrent writers queue; a read during a write sees a
complete committed state) and 11 session-contract e2e suites converted.

**Comment law.** Two new durable constraints:
`global.constraint.source-comments-state-only-api-or-directive` — a source
comment states only what the code does: an API fact, or an
implementation/behaviour directive, never plans, history or reviewer notes —
and `implementation.constraint.source-limit-is-one-implementation-note`, with
six `applies-to` language edges (rust, java, cpp, go, csharp, ts), which records
a source limit as one implementation note rather than an inline `shortcut:`
comment.

**Comment-discipline sweep.** A repo-wide source-comment cleanup against that
law (P1–P6, 40 tasks), the opencode-suite prompts included, adding four new
implementation notes.

**Gate and suite hardening.** The repo gate now type-checks the opencode-suite
test sources (bootstrapping the toolchain from the committed `bun.lock`) and
enforces the suite-test type-check requirement; suite failures name the worktree
they ran against; and `findApgRoot` root resolution was repaired (the Rust
structural-guard fix included).

**Freshness refusals.** The stale-graph refusal and the scan preamble now name
every differing freshness input as `differing: …`.

**Plan-review assignment coverage.** The plan-review, plan-writer and
implementation-phase-reviewer prompts require the assigned agent's grants to
cover every target a task names.

**Scan, graph and project plumbing.** The shared fact store moved onto a redb
database at `<git-common-dir>/apg/facts.db` behind a bounded-wait external lock,
with per-worktree manifests and scan intents and reachability GC; each worktree
gets its own toolchain cache. The project registry gains `apg project claim`,
`resolve` and `reconstruct`, and `apg init`/`start`/`merge`/`delete` maintain
it. `--module` selection is documented and honoured by every frontend (resolved
against the canonicalised scan root, refused when it is not a directory) and
participates in the freshness verdict. C++ module identities are path-based
(the base module roots as `cpp`), a planned-node `modifies` is licensed by an
earlier phase's `creates`, and the gate prints a per-step summary.

No durable-spec model change.

## v0.30.0

Minor release: merge failure atomicity, scan/graph reliability fixes, a faster
test harness, plan-phase sizing guidance and docs.

**Merge failure atomicity (headline).** `apg project merge`'s post-merge main
rebuild now unlands the merge whenever the rebuild fails — a returned error
**or a panic**. The default branch is hard-reset to the pre-merge commit, the
stale main derived index (`apg/.trans/db.lbug`) is discarded, and the project
branch and worktree stay so re-running `apg project merge <name>` retries with
no manual main scan. This fixes the `project merge` panic on a zero-target
rebuild (`duplicate project node FQN: agent.<stem>`) and the split-brain where
the merge landed beside a stale graph. Duplicate code identities are admitted
once when a source repeats the same declaration, and a genuine cross-source
collision is reported naming both contributing source paths instead of
silently overwriting.

**Scan/graph reliability.** A zero-target incremental scan keeps the Agent
roster — and every task's `assigned-to` edge — from a single emitter; a reused
stream replays its `Language` root and `Module` rows; a skipped language with no
scaffolding record replays its modules; an FQN label move no longer leaves an
orphan row behind; and both the stale-DB refusal and the scan preamble name
every differing freshness input as `differing: …`.

**Test infrastructure.** The default gate is the lib-only unit+int suite; the
e2e tier runs through a per-binary runner with a hermetic (`--e2e`) and a
complete (`--e2e-full`) selection; database fixtures use a fixture-sized config
(the `APG_DB_*` overrides folded in through `system_config`) built from one
per-process schema template; development worktrees share one
`CARGO_TARGET_DIR`, with a forced frontend-rebuild switch
(`APG_REBUILD_FRONTENDS`); and the dev profile keeps its line tables.

**Plan tooling.** The plan-writer and plan-review prompts state a rough ~15-task
phase scale and add a phase-decomposition check.

**Docs.** AGENTS.md and README document the merge unlanded/retry contract and
the `differing:` freshness diagnostics.

No durable-spec model change.

## v0.29.2

Patch release: two new frontends (T-SQL and PowerShell), a project-aware C#
frontend, a general incremental-scan fix, a pinned Rust toolchain, and a
stronger repo gate.

**T-SQL frontend.** A standalone single-file `sqlfrontend` (`src/sqllib`, a
.NET `net9.0` build on `Microsoft.SqlServer.TransactSql.ScriptDom` `180.140.0`,
`TSql170Parser`) graphs T-SQL schemas under the `sql` language root. It claims
`.sql` sources in any letter case, reads `.sqlproj` membership statically
(SDK-style and legacy projects; loose directories share one loose database
scope), neutralises SQLCMD lines, splits `GO` batches with per-batch parse
recovery, and resolves `EXEC`/function calls, synonyms and object/type
references into `Uses` edges carrying a `read`/`write`/`trigger`/`type` kind
(a view and a synonym carry only `read`) and categorised unresolved targets.
Any `.sql` or `.sqlproj` change re-scans the whole `sql` stream. It is
self-contained at scan time (never runs MSBuild, `dotnet` or a database) and
ships as the new `apg-sql` formula and `apg-sql-linux-*` package.

**PowerShell frontend.** A standalone `psfrontend` (`src/pslib`, language id
`ps`) on the pinned `woodruffw-trough-tree-sitter-powershell =0.1.6` grammar
over `tree-sitter =0.26.13` claims `.ps1`/`.psm1`/`.psd1` in any letter case.
It models manifest and directory modules, one script Struct per file with its
functions, classes, enums and methods, resolves commands, calls and types
against PowerShell 7.6 built-in tables, and records dot-source/`Import-Module`
dependencies as Struct→File `Uses` edges (kinds `dot-source`/`import-module`).
A ps-touching incremental scan re-emits every ps file. It needs nothing at
scan time and ships as the new `apg-ps` formula and Linux package.

**Project-aware C# frontend.** The C# frontend now claims
`.cs`/`.csx`/`.cshtml`/`.razor`, models each `.sln` and project as a module,
compiles per project in project-reference order, resolves restored references
offline (`obj/project.assets.json`, `HintPath`/`packages/`, the NuGet global
packages folder; framework packs with embedded net9 reference assemblies as
fallback; `APG_CSHARP_DOTNET_ROOT`/`APG_CSHARP_REFASM_ROOT` root overrides),
qualifies cross-project duplicate types (`CollisionQualifier`), compiles Razor
views and components (Razor `6.0.36` beside Roslyn `4.12.0`) with `#line`-mapped
locations, and roots a namespace-less file directly under the `csharp`
Language. The structural scanner gains an `sln` stream and routes MSBuild/.NET
XML files (`.csproj`, `.props`, `.targets`, `.config`, `.resx`, …) to `xml`.

**Incremental-scan fix (every language).** A spliced scan in which an FQN moved
to a node of another label (e.g. Function→Struct, Struct→Module) no longer
leaves the old-label node behind as an orphan row until the next `--force`:
`splice::apply` now tracks seed and kept code nodes by (FQN, label), matching a
full rebuild. The splice path also carries every `Uses` edge's properties, and
cached facts apply the struct-beats-function and type-shadows-module rules
like a full load.

**Toolchain.** Rust is pinned to `1.100.0` (the repo-root `rust-toolchain.toml`
and the Linux release CI's `dtolnay/rust-toolchain@1.100.0`); pylib's e2e
harness now locates `pyfrontend` via `CARGO_BIN_EXE` because cargo 1.100.0 runs
integration tests from a different directory.

**Repo gate.** `scripts/gate.sh` ends every run with a per-step
`=== gate summary ===`, adds a shell syntax-check step (`sh -n install.sh`,
`bash -n` over `scripts/*.sh`, by shebang) and a type-check step over
`opencode-suite/tools/**` with pinned TypeScript `5.9.3` and `@types/bun`
`1.4.5`; the opencode-suite tools' inputs are now typed (type-only, no
behaviour change).

**Build and docs.** `build.rs` stages the C# and SQL frontends through one
shared helper (no behaviour change). AGENTS.md and README document the new
frontends, the C# project model, the SQL `Uses` edge kinds and the pinned
toolchain.

No durable-spec model change.

## v0.29.1

Patch release: faster and more correct incremental scans. No new features and
no user-visible interface change — no CLI flag, config key or output format
changed.

**Incremental delta splice.** A scanned target set now assembles a
**target-only delta graph** (`ingest::ingest_delta`) and lands it as splice DML
against the seed `db.lbug`, instead of re-assembling the full fact-spliced graph
in memory. Unchanged code stays in the seed and is never rewritten; the assembly
dispatch is now explicit (warm cache-fact splice, delta splice, or full scan).

**Correctness across the delta.** Cleanup recognises far endpoints that live
only in the seed (`previous.scanned` ∪ `previous.planned`); newly-real
declarations re-resolve the seed's unresolved edges; authored and Agent-roster
rows are carried so the seed's authored digest stays represented; and every
full-load fallback re-assembles the full graph from the buffered spool plus the
unchanged-file reuse plan. `State::merge_delta` merges a delta's index entries
into the persisted record.

**Tests and docs.** New unit, integration and e2e coverage pins the delta
against a full rebuild (equivalence on every table, one-file rescan under the
value threshold, partial-module re-election, planned-node realization), plus
comment and documentation fixes.

No durable-spec model change.

## v0.29.0

Minor release: a new COBOL frontend, `src/cobollib`, joins the languages `apg
scan` auto-detects and merges into the same graph as every other language, and
ships through the Homebrew tap and the Linux installer.

**COBOL frontend.** A standalone `cobolfrontend` built on a hand-written COBOL
parser graphs programs, copybooks, sections, paragraphs and data declarations;
`--language cobol` selects it explicitly. The dialect is chosen with `--std` or
`cobol.dialect` in `apg/config.json`: `cobol85` (the default), `cobol2002`,
`cobol2014` or `ibm` — `cobol2023` is refused. `--copy-path <dir>` (repeatable)
supplies copybook search directories, and a `COPY` dependency is recorded as a
Struct→File `Uses` edge (rel kind `copy`), so a copybook change reaches every
program that copies it. `.cob`, `.cbl`, `.cobol` and `.cpy` sources are claimed
in any case, and the frontend is self-contained at scan time — it needs nothing
on `PATH` and never shells out.

**Language integration.** COBOL joins the language roots, the identity/FQN
rendering, code-type classification and impact analysis, the ingest load
tables, and the splice path, so a COBOL graph merges into the same
`apg/.trans/db.lbug` as the other languages.

**Packaging and docs.** A new `apg-cobol` formula ships the frontend into
`$(brew --prefix)/share/apg/frontends`, the Linux release builds an
`apg-cobol-linux-*` tarball, and `install.sh`, `.github/workflows/release.yml`,
`scripts/release.sh`, AGENTS.md and README document the new frontend, its
dialect table and its scan-time flags.

The merge adds durable spec nodes recording the new frontend and its dialect
constraints; the durable-spec model itself is unchanged.

**Release follow-up.** Agent regeneration is the post-0.29.0 release follow-up.

No durable-spec model change.

## v0.28.4

Patch release: query-engine pinning and dialect correctness, a faster scan path,
more stable unresolved-target identities, and two guardrail fixes. No new
features.

**LadybugDB pinned to an exact engine.** `lbug` is pinned to `=0.22.3` (prebuilt
liblbug resources v0.22.3). The query dialect is documented and corrected across
AGENTS.md, README, the navigator agent and the `apg_query` tool, including the
PARQUET-reader rule, the v0.21.0 STRING-primary-key aggregate-crash floor (with a
regression test), and the Cypher grammar fixes.

**Scan performance.** The gitignore probe (`IgnoreProbe`) is built once per scan
and held for its duration (`ScanProbeGuard`); `Manifest::build` derives from the
git index plus status-reported paths (including symlink and gitlink modes); and
freshness is content-only (`is_fresh_with_state`) — a touched but byte-identical
file is fresh, and durable save shares the change identity.

**Unresolved-target identity for Rust and TypeScript.** Callee names are stable
and uncapped, a nameless callee gets a site-keyed sentinel, and the category
follows the identity.

**Guardrails.** `apg project delete` refuses while a live session owns the branch
DB, and the spec-lint wording advisories classify on whole whitespace-delimited
tokens.

**Release follow-up.** Agent regeneration is the post-0.28.3 release follow-up.

No durable-spec model change.

## v0.28.3

Patch release: the release workflow's CI substrate is pinned to an explicit
linux runner image and current action majors, so GitHub's `ubuntu-latest`
image migration cannot turn a tag build into a scheduling failure.

**Explicit linux x86_64 runner image.** The linux matrix's x86_64 leg moves from
`ubuntu-latest` to `ubuntu-24.04` for the duration of the `ubuntu-latest`
24.04→26.04 migration; the arm leg stays `ubuntu-24.04-arm`. Every job in the
workflow now resolves to a named image, including the `macos-15` bottle and
publish jobs.

**Action majors whose runtime the hosted runners provide.**
`actions/setup-go` v5 → v7, `actions/setup-node` v4 → v7, and
`actions/setup-java` v4 → v6 — three majors that declare a node24 runtime —
with `node-version 26.9.0` and `java-version 21` (temurin) unchanged. The Go
job's `cache-dependency-path` now names `src/golib/go.sum`: the repo root holds
neither `go.mod` nor `go.sum`, so the Go module's own dependency file is what
the cache key must resolve.

**Durable delta.** One solution constraint,
`solution.constraint.release-ci-substrate-pinned`, records the law — an explicit
runner image per job, action majors whose runtime the hosted runner provides,
and a Go cache key on the module's dependency file — and the
`implementation.note.workflow-shellcheck-findings-deferred` note was updated to
match the shipped workflow.

No durable-spec model change.

## v0.28.2

Patch release: the gate validates the workflow and formula files it ships and
bootstraps its own suite dependencies, the release pipeline stops relying on
Homebrew's deprecated tap-trust variable, and the agent-builder scaffold gains
two generic Build-gate rules.

**The gate validates what it ships.** `scripts/gate.sh` runs `actionlint` over
`.github/workflows/*.yml` (skipped with a warning where the dev-machine tool is
absent) and a per-file `ruby -c` over `Formula/*.rb`, so a malformed workflow or
formula fails locally instead of at tag time.

**The gate bootstraps its suite dependencies.** The `bun test` step's
`@opencode/plugin` dependency needs an untracked `opencode-suite/node_modules`;
the gate now installs it from the committed `opencode-suite/bun.lock` when the
directory is absent, so a fresh or clean worktree's gate needs no prior
`bun install`.

**Explicit tap trust in the release pipeline.** `.github/workflows/release.yml`
drops the deprecated `HOMEBREW_NO_REQUIRE_TAP_TRUST` and runs
`brew trust antz29/apg` after `brew tap` in both macOS jobs. The `publish` job
needs it specifically because `brew bottle --merge` reaches the formula trust
check with no install-time auto-trust. **This release run is the first to
exercise the `brew trust` change** — that job has no prior produced-bottle run
on this path.

**Two generic Build-gate rules in the agent-builder scaffold.**
`opencode-suite/agents/agent-builder.md` now requires an exact validation-command
grant for file types the gate does not reach, and requires that an untracked
dependency directory be bootstrapped in the gate or granted as its own exact
command. **These regenerated rules take effect only after a repo re-runs
`apg init` and then `agent-builder` on this version** — existing projects keep
their previously generated agents until they do.

**Gate prose reconciled.** `README.md` and `AGENTS.md` now describe the gate's
workflow/formula validation and suite-dependency bootstrap steps, and the apg
repo's own `apg/config.json` layout version was brought to 0.28.1 ahead of this
release.

No durable-spec model change.

## v0.28.1

Patch release: republishes the v0.28.0 content, which was tagged but never
published, on a runner image GitHub does not retire the next day, and stops
shipping a bottle checksum the publish job now writes itself.

**Why v0.28.1 exists.** `v0.28.0` was tagged and pushed on 2026-10-31 but never
published: its `Bottle (macos-14)` job was cancelled by GitHub's scheduled
macOS 14 runner brownout, and the `publish` job also ran on `macos-14` *and*
gated on `needs: [bottle, linux]`, so no asset was ever attached and
`releases/latest` remained `v0.27.0`. Because a tag-triggered run uses the
workflow file at the tag — and that file still names `macos-14` — the v0.28.0
run could not be re-run successfully. The v0.28.0 content carries forward
unchanged (see its entry below); this release ships it plus the runner fix.

**Release pipeline on `macos-15`.** `.github/workflows/release.yml` runs both
the bottle matrix and the `publish` job on `macos-15`. GitHub retires the
macOS 14 images on 2026-11-02 (actions/runner-images#13518).

**Bottle tag is `arm64_sequoia`.** A `macos-15` bottle is tagged for the Sequoia
ABI, so the release assets are `*-0.28.1.arm64_sequoia.bottle.*.tar.gz`;
`AGENTS.md`'s release-verification step now names `arm64_sequoia`.

**Checksumless bottle blocks.** All eight `Formula/*.rb` `bottle do` blocks
carry only `root_url` and `rebuild` — the stale `arm64_sonoma` checksum is
gone, since the asset it described was never built. The publish job's
`brew bottle --merge --write` writes the new `arm64_sequoia` checksums from the
build JSON, and `scripts/release.sh`'s formula-revision commit message states
that split (the revision commit writes no bottle sha256).

**COBOL frontend implementer agent.** `.opencode/agents/cobollib-implementer.md`
ships in this release — the implementer for a future `src/cobollib/` COBOL
frontend crate (hand-written parser, no external COBOL grammar or runtime). The
crate itself is not part of this release. The agent was added on the remote
(c40cd7fdc) after the v0.28.0 entry was written, so this entry records it.

No durable-spec model change.

## v0.28.0

Minor release: the derived graph is one database — `graph.jsonl` is retired —
the session database is the live working state (the in-memory node-file buffer
is gone), `apg spec lint --tier` is cumulative, `apg_plan_tasks` reports
truncated pages, and validated authoring always resolves `implemented-by`
against the scanned database.

**One derived database.** `apg/.trans/graph.jsonl` is retired: `apg scan` writes
only `db.lbug` — the graph assembled from the durable `apg/layers/**` node files
plus the scanned code — the export module and every `*_from_export` reader are
deleted, and freshness is judged from the database's own `Scan` row rather than
an export lead. `apg scan --force` now discards only the derived database and
its `wal`/`shm` sidecars, and the e2e oracle suite reads its graph state from the
database.

**The session database is the working state.** Each `apg node`/`apg edge`
mutation is applied to the worktree `db.lbug` at admission — projected so a
routed read sees it, with exactly the node files it changes marked dirty and a
deleted node's row gone with its identity on a pending-removal ledger — while
`apg/layers/**` and git stay at the last saved state. The in-memory node-file
overlay and `Context::Save` are deleted. `apg session save` writes exactly the
dirty rows at their node-file paths and removes each pending-deletion file in
one atomic write plus exactly one commit; `apg session end` refuses while the
database carries pending state (which it lists), and `apg session abort`
discards it.

**Save-boundary scope.** `apg session save` validates the dirty rows' structure
and the held model's edge pairing — never the whole model — so an unchanged
row's pre-existing violation cannot refuse an unrelated save, and the
whole-model cardinalities belong to `apg spec lint` and `apg project merge`.
Admission no longer pairs edges (pairing is enforced at the save boundary), so a
cross-endpoint write whose matching half lands in a later mutation is admitted,
and an already-absent delete path is idempotent.

**Pending-state recovery and freshness.** `apg session start` recovers a database
left with pending state or an unrecognised shape (discarding it rather than
migrating it), direct `apg query` runs the same recovery, and `is_fresh` fails
closed on pending state and shape so stale or in-flight state is never reported
fresh.

**Cumulative `apg spec lint --tier`.** The named tier is now checked together
with every tier above it, and each coverage rule runs when its supplying tier is
in scope; the cardinalities are gated on the supplying tier as well.

**Plan and suite tooling.** `apg_plan_tasks` filters task status in the
phase-prefix predicate before `ORDER BY`/`LIMIT` and reports a truncated or
zero-match page from a `LIMIT+1` probe; `apg_plan_add` forwards `--assigned-to`
when adding a task; and the shipped suite tools' descriptions are pinned to the
live SPEC §4 edge-kind vocabulary (`driven-by`, not the retired `drives`).

**Validated authoring requires a scanned database.** `apg node`/`apg edge`
resolve `implemented-by` against the worktree database's scanned/planned code
universes and refuse an absent one with its own *run `apg scan` first* error
instead of recording code refs unvalidated; e2e fixtures author pre-scan nodes
through the single-file writer and seed a minimal database where a write path
needs one.

**Planned-node realisation.** A nested package's planned nodes are realised on
the incremental splice as well as on a full scan, and separate-crate realisation
is pinned for every implementation kind.

**Documentation.** README, AGENTS.md, SCHEMA.md and the distributed agent
templates state the two-representation model (the node files are the system of
record at rest; `db.lbug` is the one derived representation), and
`opencode.json` is untracked and gitignored.

No durable-spec model change.

## v0.27.0

Minor release: `apg scan` now graphs the agent definitions apg distributes, the
plan task record is edge-modelled, planned nodes are realised on every build
path, `apg scan --force` is a true rebuild, and `apg init` installs a ninth
(researcher) agent with a gitignored `apg/.scratch/` workspace.

**Agent frontend and `Agent` nodes.** A new bundled frontend (`agentfrontend`,
`src/agentlib` — stable Rust + `serde`/`serde_json`, nothing needed on `PATH` at
scan time) graphs each definition file under `.opencode/agents/` as exactly one
`Agent` node per file, keyed by the extension-stripped file stem at its
repo-relative path and line span (`agent.<file-stem>`). It joins the scan driver
as the `agent` language id with its own non-fallback `--id-prefix`, ships in the
base `scanner` package beside `structfrontend` (formula, Linux tarball and
installer alike), and is carried through ingest, the DB projection, the
`graph.jsonl` export, the fact cache and the incremental splice fast path; the
structural scanner no longer claims `.opencode/agents/`, so the tree is claimed
exactly once. `Agent` is the identity a plan task's `assigned-to` edge names.

**Edge-modelled plan tasks.** A `Task` now carries only `title` and `status`; its
model is its edges — exactly one `assigned-to` `Agent`, an optional `implements`
`Component`, and one per-kind operation edge per operation
(`creates`/`modifies`/`deletes`/`renames`/`moves`, rendered
`module_`/`file_`/`struct_`/`function_`-prefixed) with `--target` naming a
renames/moves destination. The task-only `kind`/`tier`/`verb`/`target`/`new_fqn`
fields are retired from the wire schema, ingest, projection and export.
`apg plan add`/`update` author the edges, `apg plan render` groups tasks by their
assigned agent and prints one line per operation edge, the plan overview derives
its targets column from them, `apg_plan_tasks` reports an assigned agent missing
from the branch graph as drift, and the verify gate's coverage check reads every
operation-edge destination.

**Planned-node realisation is total.** A planned node is replaced by the real
declaration at its FQN on both build paths — full scan and incremental splice —
for all four implementation kinds, across crate boundaries, with its incident
edges re-pointed and its kind preserved; a node that is still planned survives
both paths unchanged, and the verify gate now judges realisation.

**`apg scan --force`.** A true rebuild: it discards `db.lbug` (with its
`wal`/`shm` sidecars) and `graph.jsonl` before scanning, and bypasses both reuse
paths — the unchanged-tree fast path and the shared fact store's warm cache and
incremental fact reuse — so every frontend re-runs. The store itself and
`apg/layers/**` are left untouched, and without the flag both reuse paths behave
exactly as before. The `apg_scan` suite tool exposes the same flag.

**Ninth agent, research escalation and the scratch surface.** `apg init` now
installs nine distributed agents — the read-only `researcher` joins the roster —
and scaffolds a gitignored `apg/.scratch/` (created by `apg init` and
`apg project start`, its `.gitignore` entry added exactly once) where the
researcher writes its result markdown. Spec-writer, plan-writer, spec-review and
plan-review return a RESEARCH REQUEST when research blocks them; the navigator
triages it and re-dispatches that stage fresh rather than guessing.

**Guards, locking and schema documentation.** Node/edge, plan and review
mutations run their project-context guard before resolving the session, plan
store or target, and every refusal names the current branch and the fix;
`apg init` refuses a target inside a linked worktree; `apg session start`
requires a project context; a scan holds the extended write lock across the whole
pipeline; spec freshness is judged under that lock; and `apg session end`/`abort`
wait for the server to remove its socket. A new normative `SCHEMA.md` states the
edge-kind matrix, the whole-model cardinalities, the tier-4 `Agent` class and the
edge-modelled task record; the scan `Language` vocabulary covers every structural
stream id; an implementation-layer constraint may now carry one `applies-to` edge
per Language it binds (without one it binds all of tier 4), round-tripped through
merge and the export reader; and the `apg spec lint` documentation now states it
blocks R3/R4 (R2 is enforced at write time, not linted).

No durable-spec model change.

## v0.26.0

Minor release: the distributed navigator can now dispatch the `migration-agent`,
and every distributed agent template states the shell rule explicitly.

The navigator prompt gains one `subagent` allow plus the roster/purpose prose at
three body sites, so the eight-agent roster `apg init` installs is fully
dispatchable from the navigator — including `migration-agent` for
`apg/migration-guide.md` work. Every distributed agent template now states the
shell rule: one command per call, and a chained (`&&`, `;`, `|`) or redirected
command is refused; the agent-builder template also states that the
implementer/test-implementer bodies it generates carry that rule, and
`opencode-suite/PERMISSIONS.md` records the whole-value consequence. The spec
records the corresponding requirements: the navigator prompt is a third roster
documentation surface alongside the `apg init` roster and the README, exactly
two frontmatter deltas (the `subagent` allow and the prose) are sanctioned, and
three requirements cover the shell rule and its propagation.

No durable-spec model change.

## v0.25.0

Minor release: filesystem-operation permission scoping now works from a code
writer's worktree. `fsScopeDecision` asserts every fs-operation resource — and
every `save` always-allow pattern — in opencode's main-anchored frame through one
injectable seam, so `apg_rm` / `apg_mv` / `apg_cp` match the code-writer's
worktree globs instead of being refused by the broad `*` deny. A single denial
still refuses the whole operation, and `save` patterns canonicalise their literal
prefix while preserving a glob tail. Adds unit/int/e2e regression coverage, a
real linked-worktree e2e fixture/scenario, and a repaired stale `apg_session`
e2e; `scripts/gate.sh --e2e` now also runs the opencode-suite boundary e2e (the
only agent-grant-reachable entry point). No durable-spec model change.

## v0.24.1

Patch release: the structural scanner no longer graphs the repo's own top-level
`apg/` tool-owned layout. The layout is pruned in the discovery walk, excluded
from the structural scope, and ingest drops any residual records, so a self-scan
stops treating the tool's own state as project source. Adds structlib e2e and
ingest unit coverage. No durable-spec model change.

## v0.24.0

Re-worked the durable-spec spine direction and its cardinalities. The `drives`
edge (Requirement → Service) is replaced by `driven-by` (Service → Requirement),
so spine edges point from the concrete tier toward the abstract one;
`driven-by` must now reach both ends (every Service is driven by at least one
Requirement, and every Requirement is driven by at least one Service). A
Component may now claim many code nodes, but each code node is claimed by
exactly one Component. Every Service must be realised by at least one Component;
every `role` requires `applies-to` (`container`|`component`|`both`), must be
`is-role`-ed by at least one Container/Component, and that user's level must
match; and a Person's `uses` Component must realise a Service the Actor it
represents reaches through `calls`. Group `attribute`/`root` and Container
`kind` are now unvalidated metadata, requiring no layout change.

### Migration

- **`drives` becomes `driven-by` (renamed and reversed).** Rewrite every
  `drives` node-file edge (Requirement → Service) as `driven-by`
  (Service → Requirement): rename the edge kind and swap `from`/`to`. `drives`
  is no longer an accepted edge kind.
- **Every Requirement needs a `driven-by` Service.** A Requirement with no
  Service driving it fails `save`/`scan` (requirement coverage).
- **Every Service needs a `realises` Component.** Point at least one
  `solution.component` at each realised Service.
- **Every `solution.role` needs `applies-to`.** Set it to
  `container`|`component`|`both`; each Role must be `is-role`-ed by at least one
  Container/Component, and the value must match that user's level.
- **Each code node has exactly one `implemented-by` Component.** A Component may
  claim many code nodes, but a code node claimed by two Components must be
  reduced to a single claimant.
- **Person → Actor → Service coherence.** Where a Person `uses` a Component, the
  Actor it represents must `call` — directly or through `calls` — a Service that
  Component realises.

## v0.23.2

Re-cut of v0.23.1 (same fix) with correctly-versioned bottles; the v0.23.1 bottles
were accidentally built at v0.23.0. No durable-spec model change.

## v0.23.1

Patch release: `apg init` writes the migration guide only when the layout version
actually advances, so a same-version re-init no longer overwrites a still-pending
migration guide with "no migration required". No durable-spec model change.

## v0.23.0

Re-worked the durable-spec model: the domain → solution spine runs through
`realises` (Component → Service), constraints are tier-scoped, and an event is an
`Entity` kind rather than a type of its own. A layout written by an earlier apg
does not satisfy the new cardinalities and must be migrated before `apg scan`
accepts it.

### Migration

- **`realised-by` becomes `realises` (reversed direction).** The old
  `realised-by` edge (Domain Group/Entity/Service → Solution
  System/Container/Component) is gone; the new edge is `realises`, directed
  **Component → Service**. For each realised Service, invent a
  `solution.component`, invent the `solution.container` and `solution.system`
  that contain it, and re-point every `implemented-by` edge that hung off the old
  Group/Entity/Service target onto that Component.
- **`depends-on` is removed.** A Requirement's dependency on another Requirement
  becomes `contains` decomposition (a Requirement contained by the Requirement it
  depended on).
- **`drives` targets `Service` only.** A `drives` edge whose target is a Group,
  Entity, or Value must be re-pointed at the Service that owns or represents that
  node.
- **`represents` is re-shaped; invent `domain.actor`.** `User —represents→ Entity`
  becomes `Actor —represents→ User` (invent the `domain.actor`); `Entity
  —represents→ Person` becomes `Person —represents→ Actor`.
- **`Person uses System` becomes `Person uses Component`.**
- **`Group contains Value` becomes `Entity contains Value`.**
- **An event is an `Entity`.** A separate event type becomes an `Entity` with
  `kind = event`.
- **Constraints are tier-scoped.** An `attaches-to` constraint becomes a
  tier-scoped constraint: the constraint's **layer is its scope**
  (`requirements`/`domain`/`solution`/`implementation`/`global`), `attaches-to`
  is gone, and a constraint names no node.
- **New node types `domain.actor` and `solution.role`; new edges `requires`,
  `reads`, `writes`, `is-role`, and `realises`.**
- **The whole model must satisfy the new cardinalities** before `save`/`scan`
  accepts it — for example a leaf Group needs at least one Service, an Entity
  needs at least one Value, and a Component needs exactly one `is-role` Role and
  at least one `realises`.

## v0.22.2

Patch release: no durable-spec model change.
