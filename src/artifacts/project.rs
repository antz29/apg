use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::schema::Record;
use crate::specs;

use super::db::ArtifactDb;
use super::merge::{edge_merge, node_fqn};

/// The exact set of node FQNs a transient metadata mutation must detach before
/// re-merging: every FQN present before but gone now
/// (removed), every FQN whose node record changed (changed), and the source of
/// every edge that vanished — a MERGE-only re-merge never deletes a vanished
/// edge, so its surviving source is detached and re-merged with its current
/// out-edges. Detaching a node drops its incident edges; re-merging the full
/// post-mutation record set restores the current node and its current edges, so
/// the projection converges to the sources exactly.
pub(crate) fn transient_delta(before: &[Record], after: &[Record]) -> BTreeSet<String> {
    let before_nodes: HashMap<&str, &Record> = before
        .iter()
        .filter_map(|r| node_fqn(r).map(|f| (f, r)))
        .collect();
    let after_nodes: HashMap<&str, &Record> = after
        .iter()
        .filter_map(|r| node_fqn(r).map(|f| (f, r)))
        .collect();

    let mut deletes: BTreeSet<String> = BTreeSet::new();
    for (fqn, prior) in &before_nodes {
        match after_nodes.get(fqn) {
            // Unchanged (same node record) — leave it and its edges in place.
            Some(current) if current == prior => {}
            // Removed, or changed (its dropped incident edges must not survive).
            _ => {
                deletes.insert((*fqn).to_string());
            }
        }
    }

    // A vanished edge is only a MERGE away from surviving. Detach its source
    // (which is guaranteed to be part of the merged set — a transient record's
    // source is itself transient) so the stale out-edge drops and the re-merge
    // restores the current edge set.
    let edge_key = |r: &Record| {
        edge_merge(r)
            .map(|(table, from, to, _)| (table.to_string(), from.to_string(), to.to_string()))
    };
    let before_edges: BTreeSet<(String, String, String)> =
        before.iter().filter_map(edge_key).collect();
    let after_edges: BTreeSet<(String, String, String)> =
        after.iter().filter_map(edge_key).collect();
    for (_, from, _) in before_edges.difference(&after_edges) {
        if after_nodes.contains_key(from.as_str()) {
            deletes.insert(from.clone());
        }
    }
    deletes
}

// A test-only one-shot injection fired inside a transient projection apply,
// after the delete set is detached and before the records are re-merged.
// Tests use it to force a mid-apply failure and assert the transaction rolls
// back to the prior projection. Compiled unconditionally
// (never installed outside tests, so the hook is a no-op) so the
// `tests/artifacts_e2e.rs` integration crate can reach
// `install_projection_hook`.
type ProjectionHook = Box<dyn FnOnce() -> anyhow::Result<()>>;

thread_local! {
    static PROJECTION_HOOK: std::cell::RefCell<Option<ProjectionHook>> =
        const { std::cell::RefCell::new(None) };
}

pub fn install_projection_hook(hook: impl FnOnce() -> anyhow::Result<()> + 'static) {
    PROJECTION_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

fn fire_projection_hook() -> anyhow::Result<()> {
    let hook = PROJECTION_HOOK.with(|cell| cell.borrow_mut().take());
    match hook {
        Some(hook) => hook(),
        None => Ok(()),
    }
}

/// The pure union core of [`assembled_records`] over caller-supplied listed
/// transient-file contents and the optional substitute `(path, records)`: a
/// listed path equal to the substitute contributes its records in place of its
/// supplied contents, every other listed entry contributes its contents, and a
/// substitute path the listing does not name is appended after the loop. No
/// filesystem, database, git or process I/O.
pub fn assembled_records_union(
    listed: &[(PathBuf, Vec<Record>)],
    substitute: Option<(&Path, &[Record])>,
) -> Vec<Record> {
    let (sub_path, sub_records) = match substitute {
        Some((p, r)) => (Some(p), r),
        None => (None, &[][..]),
    };

    let mut records: Vec<Record> = Vec::new();
    let mut listed_sub = false;
    for (path, contents) in listed {
        if sub_path == Some(path.as_path()) {
            listed_sub = true;
            records.extend_from_slice(sub_records);
        } else {
            records.extend_from_slice(contents);
        }
    }
    if !listed_sub {
        records.extend_from_slice(sub_records);
    }
    records
}

/// Assembles the record set a re-ingest merges: the project's transient
/// state — the plan store, the plans-tier companion and the five feedback
/// tier mirrors (SPEC §5) — as the **union** of the project's transient files
/// on disk and the one path being written. Feedback on durable/code nodes
/// lives in the mirrors, and every file shares the project's
/// `<project>/feedback-<n>` namespace, so a re-ingest after ANY of them must
/// merge ALL of them (the delta's delete set covers every changed or removed
/// FQN; a write-through that forgot the other mirrors would silently erase
/// their feedback from the DB). The committed spec/note durable halves are
/// gone — spec data lives in the `apg/layers` tree, re-ingested separately.
///
/// [`specs::project_transient_files`] is a disk listing, so a store bucket
/// that does not exist yet (`phase-1.jsonl` on a worktree's first plan write)
/// is absent from it; the union is what lets that first write project its
/// records instead of folding an empty delta. A listed file equal to
/// `substitute` contributes `records` in place of its on-disk content, and a
/// substitute path the listing does not name is appended after the loop —
/// never on the `before` side, whose absence of that path is what makes the
/// delta carry the new FQNs. Record order carries no meaning for the delta (it
/// compares FQN sets), and the funnel needs no other change: its delta is
/// guarded only by `has_db && path.starts_with(apg_root.join(specs::TRANS))`
/// and is otherwise existence-agnostic, so `write_jsonl_and_reingest` keeps
/// its signature, membership guard, refuse-on-stale gate, empty-set delete
/// path, atomic temp+rename, durable auto-commit and single projection
/// transaction byte-identical.
pub(crate) fn assembled_records(
    apg_root: &Path,
    project: &str,
    substitute: Option<(&Path, &[Record])>,
) -> anyhow::Result<Vec<Record>> {
    let sub_path = substitute.map(|(p, _)| p);
    let mut listed: Vec<(PathBuf, Vec<Record>)> = Vec::new();
    for f in specs::project_transient_files(apg_root, project) {
        if sub_path == Some(f.as_path()) {
            // The substitute replaces this entry's on-disk content; the union
            // supplies its records in place, so the disk read is skipped.
            listed.push((f, Vec::new()));
        } else if f.exists() {
            let contents = specs::read_jsonl(&f)?;
            listed.push((f, contents));
        }
    }
    Ok(assembled_records_union(&listed, substitute))
}

/// The next free `feedback-<n>` / `note-<n>` number for a project, scanning
/// the given records (fqn suffix after `feedback-`/`note-`).
pub fn next_free(records: &[Record], kind: &str) -> u64 {
    let prefix = format!("{kind}-");
    records
        .iter()
        .filter_map(|r| node_fqn(r))
        .filter_map(|f| {
            let (_, suffix) = f.split_once(&format!("/{prefix}"))?;
            suffix.parse::<u64>().ok()
        })
        .max()
        .map(|n| n + 1)
        .unwrap_or(1)
}

/// The pure code-universe split over caller-supplied `(fqn, status)` rows: a
/// row whose status is `"planned"` lands in the planned set, every other status
/// (including an absent or empty one) lands in the scanned set. No filesystem,
/// database, git or process I/O.
pub fn split_code_universes<I, T, S>(rows: I) -> (BTreeSet<String>, BTreeSet<String>)
where
    I: IntoIterator<Item = (T, S)>,
    T: AsRef<str>,
    S: AsRef<str>,
{
    let mut scanned = BTreeSet::new();
    let mut planned = BTreeSet::new();
    for (fqn, status) in rows {
        let fqn = fqn.as_ref().to_string();
        if status.as_ref() == "planned" {
            planned.insert(fqn);
        } else {
            scanned.insert(fqn);
        }
    }
    (scanned, planned)
}

/// The two code-reference universes every `implemented-by` consumer validates
/// against — `scanned` = every code-node FQN the last scan produced
/// (Module/File/Struct/Function without `status: planned`), `planned` = the
/// planned-node FQNs still awaiting realization (`status: planned`) — read over
/// the worktree's live session connection. The database is the single
/// code-identity source; no export is consulted.
///
/// This is the one database read of both universes for every consumer: it
/// writes nothing, opens no database handle of its own, sends one `query`
/// through the handle-free [`crate::session::request`], and returns
/// [`ArtifactDb::code_universes_from_db`]'s pair. Its consumers are the
/// flock-guarded plan paths (`plan_cmd`), the scan's previous-scan snapshot
/// ([`super::db::PreviousScan::capture`], which reads over the handle-free
/// session request too), the merge strength check (`project_cmd::merge`) and
/// the direct write path (`layers::write::validate_change` /
/// `write_project_with`). No consumer opens a database handle of its own for
/// the universes.
pub fn code_universes(apg_root: &Path) -> anyhow::Result<(BTreeSet<String>, BTreeSet<String>)> {
    let db_path = apg_root.join(specs::TRANS).join("db.lbug");
    if !db_path.exists() {
        anyhow::bail!(
            "{} does not exist — run `apg scan` first",
            db_path.display()
        );
    }
    let request = crate::session::protocol::Request {
        operation: "query".to_string(),
        args: serde_json::json!({
            "cypher": "MATCH (n:Module|File|Struct|Function) RETURN n.fqn AS fqn, n.status AS status"
        }),
        caller: serde_json::Value::Null,
        durable: false,
    };
    let mut rows: Vec<(String, String)> = Vec::new();
    for response in crate::session::request(apg_root, &request)? {
        if response.status == "error" {
            anyhow::bail!(
                "{}",
                response.error.unwrap_or_else(|| "query failed".to_string())
            );
        }
        for row in response.rows {
            let serde_json::Value::Object(object) = row else {
                anyhow::bail!("session query response row is not an object");
            };
            let fqn = object
                .get("fqn")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let status = object
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            rows.push((fqn, status));
        }
    }
    Ok(split_code_universes(rows))
}

/// The membership guard a transient-funnel write (the worktree session's
/// `transient` arm) runs first: the shared `_invariants.jsonl` ledger selects
/// the universal project-context guard, while any project mirror selects the
/// named-project membership guard. Pure over the path and project name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransientFunnelGuard {
    /// The universal project-context guard (`_invariants.jsonl` ledger).
    ProjectContext,
    /// The named-project membership guard (a project mirror).
    ProjectMembership(String),
}

/// The outcome of the transient-funnel gate-ordering decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransientFunnelGate {
    /// Refuse with this message; no JSONL write happens.
    Refuse(String),
    /// Every gate passed — the JSONL write may proceed.
    Proceed,
}

/// The guard selection for a transient-funnel write: a path whose file name is
/// `_invariants.jsonl` selects the universal project-context guard; any other
/// path (a project mirror) selects the named-project membership guard.
pub fn transient_funnel_guard(path: &Path, project: &str) -> TransientFunnelGuard {
    if path.file_name().is_some_and(|n| n == "_invariants.jsonl") {
        TransientFunnelGuard::ProjectContext
    } else {
        TransientFunnelGuard::ProjectMembership(project.to_string())
    }
}

/// The pure transient-funnel gate-ordering decision over caller-supplied
/// inputs: a guard refusal comes first (it precedes the database and staleness
/// checks), then a missing `<apg_root>/.trans/db.lbug` refuses naming `db.lbug`
/// and the `apg scan` first remedy, then a stale snapshot refuses with the
/// caller's staleness message (`graph is stale … run 'apg scan' before
/// mutating`); a fresh snapshot proceeds. No filesystem, database, git or
/// process I/O — the guard's own outcome and the snapshot's refusal message
/// are caller-supplied.
pub fn transient_funnel_gate(
    apg_root: &Path,
    guard_refusal: Option<String>,
    db_present: bool,
    snapshot_refusal: Option<String>,
) -> TransientFunnelGate {
    if let Some(message) = guard_refusal {
        return TransientFunnelGate::Refuse(message);
    }
    if !db_present {
        return TransientFunnelGate::Refuse(format!(
            "{} does not exist — run `apg scan` first",
            apg_root.join(specs::TRANS).join("db.lbug").display()
        ));
    }
    if let Some(message) = snapshot_refusal {
        return TransientFunnelGate::Refuse(message);
    }
    TransientFunnelGate::Proceed
}

/// The action a transient-funnel write performs for its record set against a
/// path: an empty record set removes an existing file and is a no-op on an
/// absent path (creating no parent directory), while a non-empty record set is
/// written atomically (a temp sibling renamed over the path). Pure over the
/// record set and the path's existence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientWriteAction {
    /// Empty set, existing path: remove the file.
    Remove,
    /// Empty set, absent path: no-op, creating no parent directory.
    NoOp,
    /// Non-empty set: atomic temp+rename write.
    AtomicWrite,
}

/// The transient write-action decision over caller-supplied inputs: an empty
/// record set removes an existing file (an absent path is a no-op that creates
/// no parent directory); a non-empty set is an atomic temp+rename write.
pub fn transient_write_action(records: &[Record], path_exists: bool) -> TransientWriteAction {
    if !records.is_empty() {
        TransientWriteAction::AtomicWrite
    } else if path_exists {
        TransientWriteAction::Remove
    } else {
        TransientWriteAction::NoOp
    }
}

/// Re-ingests the durable layers delta into the live DB after a node/edge
/// mutation: detaches exactly the mutated FQNs `deletes` (removed ∪ changed —
/// never a whole layer-dir prefix) and re-merges the caller-supplied `records`
/// (the `layers::ingest_tree` output) — nodes first, then edges, in one
/// transaction. A failed merge rolls back, so the DB keeps its prior committed
/// state.
pub fn reingest_layers(
    apg_root: &Path,
    deletes: &BTreeSet<String>,
    records: &[Record],
) -> anyhow::Result<()> {
    let db = ArtifactDb::open(apg_root)?;
    db.reingest_layers_on(deletes, records)
}

impl ArtifactDb {
    /// The **general partial-delta apply seam** for the projection: it applies
    /// exactly the caller-supplied `records` set and `deletes` set to an
    /// **already-held** database handle, in one transaction.
    ///
    /// # The partial-delta contract
    ///
    /// The caller supplies only the delta it changed — this seam makes **no
    /// full-set assumption, no global recompute, and no assumption that
    /// `deletes` covers all identities**:
    ///
    /// - `deletes` is the exact FQN set to detach (a node/edge mutation's
    ///   removed ∪ changed identities). [`detach_delete_project`] removes
    ///   exactly those FQNs, **one label at a time**, applying the planned-code
    ///   guard; an absent/unknown identity matches no row and is a **no-op, not
    ///   an error**. The set is never a whole-layer prefix: a planned code FQN
    ///   carries no project prefix, so a prefix delete could not reach it.
    /// - `records` is the caller's record stream (the affected slice of
    ///   `layers::ingest_tree` output, plus any appended restore records).
    ///   [`merge_records`] merges exactly those records — **nodes first**
    ///   (upserts), **then edges** — and resolves an edge endpoint **absent from
    ///   the supplied record set** against the code graph and then the **live DB
    ///   this handle holds** ([`Self::node_label`]). A partial set therefore
    ///   merges without dragging the full durable/transient set along: the live
    ///   DB supplies the labels of the persistent endpoints the delta did not
    ///   restate.
    ///
    /// **Restores are ordinary, appended records in the same set** — e.g. the
    /// incident in-edges a changed node's DETACH would otherwise drop are read
    /// back from the DB and appended to `records` by the caller; this seam
    /// gives them no special path. That is what makes it reusable beyond
    /// authoring mutations: the write-through critical section projects each
    /// mutation's delta through it, and a future core-scan-into-database apply
    /// reuses this same partial-delta entry point — it is **not** an
    /// authoring-mutation-specific path.
    ///
    /// A failed merge **ROLLBACKs** the whole transaction, so the DB keeps its
    /// prior committed state (never a half-applied delta).
    ///
    /// Split from the free [`reingest_layers`](crate::artifacts::reingest_layers)
    /// so a caller is not forced to re-open the database: the write-through
    /// critical section already holds the handle and applies its single
    /// projection delta through it, which is an amortized open, never delayed
    /// visibility.
    pub fn reingest_layers_on(
        &self,
        deletes: &BTreeSet<String>,
        records: &[Record],
    ) -> anyhow::Result<()> {
        let conn = self.conn()?;
        conn.query("BEGIN TRANSACTION")?;
        let result = (|| -> anyhow::Result<()> {
            self.detach_delete_project(&conn, deletes)?;
            // Test-only injection: prove a mid-apply failure rolls the projection
            // back to its prior state. Compiled unconditionally
            // (a no-op unless a test installs a hook) so the
            // `tests/artifacts_e2e.rs` integration crate can reach
            // `install_projection_hook`.
            fire_projection_hook()?;
            self.merge_records(&conn, records)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.query("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.query("ROLLBACK");
                Err(e)
            }
        }
    }
}
