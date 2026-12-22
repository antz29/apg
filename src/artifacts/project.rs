use std::collections::{BTreeSet, HashMap};
use std::path::Path;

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
    let (sub_path, sub_records) = match substitute {
        Some((p, r)) => (Some(p), r),
        None => (None, &[][..]),
    };

    let mut records: Vec<Record> = Vec::new();
    let mut listed = false;
    for f in specs::project_transient_files(apg_root, project) {
        let sub_is_f = sub_path == Some(f.as_path());
        if sub_is_f {
            listed = true;
        }
        if sub_is_f || f.exists() {
            if sub_is_f {
                records.extend_from_slice(sub_records);
            } else {
                records.extend(specs::read_jsonl(&f)?);
            }
        }
    }
    if !listed {
        records.extend_from_slice(sub_records);
    }
    Ok(records)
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
    let mut scanned = BTreeSet::new();
    let mut planned = BTreeSet::new();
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
                .unwrap_or_default();
            if status == "planned" {
                planned.insert(fqn);
            } else {
                scanned.insert(fqn);
            }
        }
    }
    Ok((scanned, planned))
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
