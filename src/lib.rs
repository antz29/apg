//! The `apg` library: the root crate's production module tree and its
//! crate-internal API. The binary (`src/main.rs`) is a thin wrapper that
//! dispatches into the library's entry point; the inline white-box tests live
//! here with the modules they exercise.
//!
//! Every module is public so integration crates and the test tiers can reach
//! the internals they exercise. `testutil` is the shared test harness and
//! compiles unconditionally as a public module.

pub mod artifacts;
pub mod backlog;
pub mod backlog_cmd;
pub mod bicep;
pub mod cache;
pub mod classify;
pub mod cleanup;
pub mod frontends;
pub mod git;
pub mod graph;
pub mod ingest;
pub mod install;
pub mod layers;
pub mod load;
pub mod logging;
pub mod node_cmd;
pub mod pipeline;
pub mod plan_cmd;
pub mod progress;
pub mod project_cmd;
pub mod ps;
pub mod query;
pub mod registry;
pub mod review_cmd;
pub mod scan;
pub mod schema;
pub mod session;
pub mod session_cmd;
pub mod snapshot;
pub mod spec_conflict;
pub mod spec_lint;
pub mod spec_merge;
pub mod specs;
pub mod stamp_cmd;
pub mod targeting;
pub mod terraform;
pub mod testutil;
pub mod timing;
pub mod version_gate;

// The cohesive submodules above are re-exported here so the crate-root surface
// every integration crate and test tier reaches (`apg::<name>`) stays at the
// root.
pub use frontends::*;
pub use install::*;
pub use logging::*;
pub use query::*;
pub use scan::*;

// The genuinely crate-only entry points, re-exported at crate visibility (they
// are reached by `src/main.rs`'s dispatch and by sibling modules as
// `crate::<name>`, never by an integration crate).
pub(crate) use install::cmd_init;
pub(crate) use install::cmd_upgrade;
pub(crate) use query::cmd_query;
pub(crate) use scan::cmd_scan;

use std::path::{Path, PathBuf};

/// The `apg --help` text. Split from [`print_help`] so the strict add|update|rm
/// surface and the unchanged `apg review` line can be asserted directly by the
/// help/dispatch acceptance test (no stdout capture).
pub fn help_text() -> String {
    "apg — program graph scanner + LadybugDB query CLI for opencode

USAGE:
  apg init [dir]              Set up apg/ (config.json carrying the binary
                              version + .trans/ + .worktrees/ + the
                              changelog-sliced migration-guide.md), scaffold the
                              repo .gitignore for the apg layout entries,
                              install/update the opencode apg tool suite + sixteen
                              distributed agents (including the conflict-resolver
                              that works a dispatched apg/layers merge conflict)
                              + the upgrade guide in ~/.config/opencode/, and warn
                              loudly about project .opencode/ files that duplicate
                              the installed suite (never deletes)
  apg upgrade [dir]           Advance an existing apg/ layout to this binary's
                              version: rewrite apg/config.json's version, slice
                              new Migration notes into apg/migration-guide.md,
                              re-install the opencode suite + agents, heal the
                              backlog layout and refresh the main registry row,
                              then make one commit on the default branch
  apg scan [dir] [options]    Scan a project write-through: each stream is
                               targeted (its frontend spawns) when its stored
                               record diverges (filtered file-map diff, trigger
                               baseline, scanner version or frontend config
                               digest) or it has no record; unchanged current
                               streams are served from their stored fact set
                               with zero frontend spawn; --force discards
                               db.lbug and re-runs the present-file streams'
                               frontends; writes apg/.trans/db.lbug
  apg query [--json] [--durable] \"<cypher>\"
                               Run a read-only Cypher query against
                               apg/.trans/db.lbug (found by walking up from
                               cwd); CSV by default, --json for JSON rows
  apg plan <sub> …            The phased execution plan (transient, branch-local):
                              phase|task add|update|rm <project> …, planned add|rm,
                              task status <project> <task-fqn> <state> (the state is
                              planned|started|done|cancelled; done and cancelled are
                              terminal), stamp <project> <name>, and
                              render|verify <project>. The plan is implicit — born
                              with the worktree, dying with its branch — so phase
                              add authors a phase, task add its tasks (with
                              --assigned-to/--implements and the per-kind operation
                              flags), and planned add declares a planned
                              Implementation node at the FQN where the code lands;
                              update edits in place; rm refuses while dependents
                              exist unless --force; stamp issues a signed stamp of
                              the named relevant set as the calling agent, printing
                              the content sha it recorded; verify is the pre-merge
                              coherence gate. phase|task add|update|rm, planned
                              add|rm, task add|update|rm, task status, stamp and
                              verify accept --durable (boolean, default false) to
                              request the durable barrier (see Sessions below);
                              render accepts the flag for CLI uniformity and
                              threads no session request
  apg project <sub> …         Project contexts (worktrees, git2-operated):
                              start <name> — worktree + branch + branch DB off
                              the default branch (apg/.worktrees/<name>);
                              merge <name> — verify gate → merge → main rebuild;
                              delete <name> [--dump-log] [--requeue
                              <now|next|later>] — abandon a project: remove its
                              worktree, delete its branch (commits discarded)
                              and the registry row; the default lands the
                              linked doing backlog item done with reason
                              dropped (an absent or terminal item is
                              unchanged), while --requeue lands it in the
                              named pre-start bucket — body and kind preserved,
                              completion record, doing sub-state and blocked
                              record cleared, re-claimable via apg project
                              start; an invalid destination is refused before
                              the worktree is removed or the item changed;
                              refuses unsafe states, never the default branch;
                              the main checkout's registry
                              apg/.trans/projects.db maps name → worktree;
                              start claims a row, merge/delete remove it;
                              resolve <name> — print the registered worktree
                              path; reconstruct — rebuild the registry from
                              git worktree list;
                              data <project> — print the project-data read:
                              a fixed TSV header project, stage_number,
                              stage_name and one row with the worktree's
                              derived staged-flow stage (number 1..6 and
                              canonical name, from review stamps and plan
                              state; empty stage cells where the worktree
                              carries no change-set data);
                              start, merge, sync, delete and data accept
                              --durable (boolean, default false) to request
                              the durable barrier (see Sessions below)
  apg review <sub> …          Writer↔reviewer feedback cycle:
                              add/action/resolve/reject/list
                              add|action|resolve|reject|list accept --durable
                              (boolean, default false) to request the durable
                              barrier (see Sessions below)
  apg spec <sub> …            Durable-spec lint and git merge tooling:
                              lint — report the R3/R4 rule violations, the
                              shared structural validator set and non-timeless
                              tier-1-3 wording as errors;
                              merge-driver <base> <ours> <theirs> — the
                              three-way driver apg init (and project start's
                              self-heal) binds apg/layers/** to in
                              .gitattributes, registering the repo-local
                              `apg spec merge-driver %O %A %B`; git runs it per
                              conflicted node file, merging and canonically
                              writing the validated node — a conflicting field
                              or invalid result exits non-zero and leaves the
                              path conflicted;
                              conflicts — report each unmerged apg/layers/**
                              file with its base, ours and theirs stages
                              ((absent) for an add/add conflict); graph reads
                              refuse while the tree is unmerged;
                              resolve <fqn> [--side base|ours|theirs]
                              [--field body|properties.<key>=<side>]...
                              [--edge out|in:<kind>:<other>=<side>]... —
                              resolve one conflicted file from the chosen
                              stage (default ours) or per body/property/edge,
                              validate, then write and stage it (clearing its
                              conflict) without committing; the
                              conflict-scoped carve-out that works on the
                              default branch where apg node/edge refuse
  apg backlog <sub> …         Main-checkout backlog queue (item files in
                               apg/backlog/<id>.md; derived index in
                               apg/.trans/backlog.db):
                               add/move/rm/update/list/board/promote/complete/
                               block/unblock/archive/prune/
                               sync/rebuild/lint — a mutation rewrites only its
                               item file and re-derives the index; list/board
                               rebuild a stale index before serving; done is
                               terminal: move and promote refuse a done source,
                               while complete still enters done from any state;
                               lint reports queue inconsistencies as errors
  apg node <sub> …            Durable node-file model mutations:
                              add/update/rm (type-as-argument, writes apg/layers;
                              the name is identity and is never updatable);
                              --durable waits for its durable step before
                              returning (see Sessions below)
  apg edge <sub> …            Durable node-file model edge mutations:
                              add/update/rm (kind/from/to; update is
                              properties-only); --durable waits for its durable
                              step before returning (see Sessions below)
  Sessions                    Database access goes through the worktree's
                              per-worktree live session: one long-lived
                              `apg session serve --worktree <path>` process per
                              worktree — a hidden subcommand, not a user-facing
                              command — that holds the worktree's
                              apg/.trans/db.lbug connection and serves every
                              client connection's requests in order on that one
                              connection. A client is handle-free: it attaches
                              for the length of its invocation to the session's
                              /tmp/apg_<root-hash>_<project-hash>_<seed>.sock
                              and opens no database handle.
                              No session starts ahead of time: the first request
                              discovers and attaches to the live socket; when
                              none is found
                              the caller takes the blocking
                              apg/.trans/session.lock startup flock, re-runs
                              discovery and, still holding the lock, sweeps
                              stale sockets and spawns the detached
                              `apg session serve --worktree <path>` process, so
                              concurrent first callers attach to one elected
                              session. Every dispatched request resets the idle
                              timeout (default 300 s;
                              APG_SESSION_IDLE_TIMEOUT_SECS overrides it with a
                              positive whole number of seconds). On expiry the
                              session closes: it stops accepting connections,
                              drains the queued requests and every pending
                              durable write, releases its connection and
                              socket, and exits; the next request lazily starts
                              a fresh session. The active session holds no
                              session.lock; session.lock is always taken before
                              specs.lock.
  Write-then-durable          apg node add|update|rm and apg edge add|update|rm
                              send the validated change to the live session as
                              one write request: it is applied to the held
                              db.lbug at once (immediately queryable) and its
                              durable step — write the node file(s) under
                              apg/layers/**, make exactly one git commit and
                              refresh the Scan row — is queued behind earlier
                              pending writes. Without --durable the command
                              returns once the change is applied, before that
                              step runs. --durable (boolean, default false;
                              --durable=false opts out) makes a write return
                              only after its own durable step completes. The
                              session wire carries the durable flag on reads
                              too: a durable read waits behind every earlier
                              pending write's durable step before replying and
                              performs no write step. The suite tools — the
                              node/edge/query tools, the lookup tools, apg_scan,
                              apg_project, the apg_plan* and apg_review* tools,
                              apg_stamp included — take a durable boolean input
                              (default false) that forwards --durable: a durable
                              write returns only after its own durable step
                              completes, and a durable read waits behind every
                              earlier pending write's durable step before
                              replying with no write step of its own. apg query,
                              apg scan and the apg project commands (start|merge|
                              sync|delete|data), the apg plan commands (phase|task
                              add|update|rm, planned add|rm, task add|update|rm,
                              task status, stamp, verify, render) and the
                              apg review commands (add|action|resolve|reject|
                              list) accept --durable (boolean, default false) to
                              request the durable barrier — the read-side barrier
                              where the command only reads (verify, review list),
                              with render accepting the flag for CLI uniformity
                              and threading no session request.
  apg --version               Print version
  apg --help                  Show this help

SCAN OPTIONS:
  Each scan is write-through per stream: a stream is targeted — its frontend
  spawns — when its per-stream stored record diverges (a file-map diff, a
  trigger-baseline change, a scanner-version or config-digest change, or an apg
  version change) or it has no record; unchanged current streams are served
  from their stored fact set with zero frontend spawn.
  Every installed frontend, once spawned, scans the whole base tree its
  declared globs claim; the only exclusions are the built-in prunes (.git,
  target, node_modules, .worktrees) and the apg/config.json `ignore` list.
  --no-progress               Progress is on by default when stderr is a
                              terminal; this flag turns off the start line,
                              the per-node symbols and the summary
  --force                     Rebuild from scratch: discard db.lbug, then
                              re-run the present-file languages' frontends
                              rather than assembling from recorded facts;
                              apg/layers and source files are untouched
  --durable                   Request the durable barrier (boolean, default
                              false): a durable read waits behind every
                              earlier pending write's durable step before
                              replying and performs no write step of its own"
        .to_string()
}

fn print_help() {
    println!("{}", help_text());
}

/// The `apg` entry point: dispatches the CLI subcommands (`init`, `query`,
/// `scan`, `plan`, `review`, `spec`, `project`, `node`, `edge`), prints help
/// for `--help`/no args, and turns a returned error into a non-zero exit.
/// The binary embeds the apg opencode suite — the tool set
/// (`SUITE_TOOLS`) and the sixteen distributed agents (`AGENTS`, including the
/// `conflict-resolver` that works a dispatched `apg/layers` merge conflict)
/// delivered by `apg init` — whose prompts carry the coordinator-mediated
/// feedback cycle: the owning writer returns an ACTIONED/WONT-FIX claim and
/// the coordinator performs the shallow claim-vs-change consistency check and
/// then actions the item.
pub fn main() {
    let raw: Vec<String> = std::env::args().collect();
    if raw.len() < 2 {
        print_help();
        std::process::exit(2);
    }
    let status = match raw[1].as_str() {
        "init" => cmd_init(&raw[2..]),
        "upgrade" => cmd_upgrade(&raw[2..]),
        "query" => cmd_query(&raw[2..]),
        "scan" => cmd_scan(&raw[2..]),
        "backlog" => backlog_cmd::cmd_backlog(&raw[2..]),
        "plan" => plan_cmd::cmd_plan(&raw[2..]),
        "review" => review_cmd::cmd_review(&raw[2..]),
        "session" => session_cmd::cmd_session(&raw[2..]),
        "spec" => spec_lint::cmd_spec(&raw[2..]),
        "project" => project_cmd::cmd_project(&raw[2..]),
        "node" => node_cmd::cmd_node(&raw[2..]),
        "edge" => node_cmd::cmd_edge(&raw[2..]),
        // The stamp issuer is an `apg plan stamp` leaf; the retired top-level
        // spelling is refused by name rather than reported as unknown.
        "stamp" => Err(anyhow::anyhow!(
            "`apg stamp` is retired — the issuer moved under `apg plan`: run `apg plan stamp <project> <name>`"
        )),
        "--version" | "-V" => {
            println!("apg {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => {
            eprintln!("apg: unknown subcommand: {other}");
            print_help();
            Err(anyhow::anyhow!("unknown subcommand: {other}"))
        }
    };
    if let Err(e) = status {
        eprintln!("apg: {e}");
        std::process::exit(1);
    }
}

/// Walks up from `start` looking for the committed `apg/` layout root.
fn find_apg_root(start: &Path) -> Option<PathBuf> {
    specs::find_apg_root(start)
}

/// Finds the project's `apg/` layout root (walking up from the scanned dir) or
/// creates one at `<dir>/apg` (with `.trans/`) if none exists.
fn find_or_create_apg_root(dir: &Path) -> PathBuf {
    specs::find_or_create_apg_root(dir)
}

#[cfg(test)]
mod tests;
