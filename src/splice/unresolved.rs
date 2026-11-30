//! Post-apply re-resolution of the seed's unresolved edges.
//!
//! The splice seeds the working DB from the previous scan's `db.lbug` and then
//! applies the target-only delta as DML ([`super::apply`]). An **unchanged**
//! file's `UnresolvedCall`/`UnresolvedUse` rows survive the whole-file copy
//! untouched: the delta never re-emits that file, so `apply` neither deletes nor
//! re-merges its outgoing rels. When the delta's own new declarations make one
//! of those targets real, the seeded copy would keep an unresolved edge to a
//! symbol that now exists — a shape a full rebuild never produces
//! (`domain.constraint.db-splice-equivalence`).
//!
//! [`resolve_delta_unresolved`] flips exactly those edges, mirroring the
//! assembly-time partition (`ingest::resolve_unresolved_edges`):
//!
//! * `Calls` is `Function → Function` only, so only a seed `UnresolvedCall`
//!   (always Function-sourced in the schema) whose target FQN is a real
//!   `Function` becomes a `Calls` edge;
//! * `Uses` is `Function|Struct → Struct` only, so only a seed `UnresolvedUse`
//!   whose target FQN is a real `Struct` becomes a `Uses` edge;
//! * `UnresolvedCall` onto a Struct target and `UnresolvedUse` onto a Function
//!   target stay unresolved — a full rebuild leaves them unresolved too — so
//!   the shared `UnresolvedTarget` row they name survives the GC;
//! * a target outside `newly_real` is never touched: the work is bounded by the
//!   delta's new declarations, never by the repo's unresolved-edge count.
//!
//! The work is issued as **per-target literal probes**: each statement matches
//! its `UnresolvedTarget`/`Function`/`Struct` row on a constant FQN literal, so
//! the engine resolves it through the node table's hash primary-key index.
//! (Binding the target through an `UNWIND` column does not use that index and
//! cross-products the whole rel and node tables instead — the measured
//! buffer-pool blow-up.) Per target, one `MERGE` and one `DELETE` statement per
//! target family, split because one statement carries one write clause: a
//! Function target flips `UnresolvedCall` → `Calls`, a Struct target flips
//! `UnresolvedUse` → `Uses`, and the Struct `MERGE` is issued once per declared
//! `Uses` source label (`Function`, `Struct`) because the engine refuses to
//! create a rel whose bound source can carry more than one node label. After
//! the loop one GC bounded to `newly_real` removes the `UnresolvedTarget` rows
//! no surviving unresolved edge names (`apply`'s own last stage already
//! collected every pre-existing orphan, so ours are the only new ones). The
//! statement count is `1 + 5 × |newly_real|` — O(|newly_real|), never
//! O(unresolved edges).
//!
//! An error propagates to `pipeline::try_splice_build`, which discards the
//! seeded copy and full-loads.

use std::collections::BTreeSet;

use lbug::Connection;

use super::seed::cypher_escape;

/// Converts the seed-resident unresolved edges whose target FQN is in
/// `newly_real` (the delta graph's real Function/Struct FQNs minus the captured
/// previous scan) into the resolved edges a full rebuild carries, then GCs the
/// orphan `UnresolvedTarget` rows among `newly_real`.
///
/// Every probe keys on a **constant** FQN literal so the engine uses the hash
/// primary-key index instead of cross-producting the whole rel and node tables,
/// and the trailing GC is bounded to `newly_real`; both the work and its
/// statement count are therefore O(|newly_real|), independent of the repo's
/// unresolved-edge count. `newly_real` is a `BTreeSet`, so the probe order is
/// deterministic.
///
/// Runs on the open seeded connection after `apply` and before `publish`; a
/// failure must reach the caller so it discards the seeded copy and full-loads.
pub fn resolve_delta_unresolved(
    conn: &Connection,
    newly_real: &BTreeSet<String>,
) -> anyhow::Result<()> {
    if newly_real.is_empty() {
        return Ok(());
    }

    for target in newly_real {
        let t = lit(target);

        // Function targets: only `UnresolvedCall` rows flip (Calls is Function →
        // Function), and only onto a real Function row — a still-`planned`
        // placeholder leaves the edge unresolved, so the DELETE carries the same
        // admission as the MERGE (an `UnresolvedCall` onto a Struct target of
        // the same FQN must survive untouched).
        conn.query(&format!(
            "MATCH (t:UnresolvedTarget {{fqn: {t}}}) \
             MATCH (b:Function {{fqn: {t}}}) \
             WHERE b.status IS NULL OR b.status <> 'planned' \
             MATCH (a:Function)-[r:UnresolvedCall]->(t) MERGE (a)-[:Calls]->(b)"
        ))?;
        conn.query(&format!(
            "MATCH (t:UnresolvedTarget {{fqn: {t}}}) \
             MATCH (b:Function {{fqn: {t}}}) \
             WHERE b.status IS NULL OR b.status <> 'planned' \
             MATCH (a:Function)-[r:UnresolvedCall]->(t) DELETE r"
        ))?;

        // Struct targets: only `UnresolvedUse` rows flip (Uses is Function|Struct
        // → Struct — the rel table's declared source labels, apply.rs's
        // CODE_REL_PAIRS). An `UnresolvedCall` onto a Struct and an
        // `UnresolvedUse` onto a Function keep their rows (the `b:Struct`
        // admission below is what preserves the latter). lbug refuses to CREATE
        // a rel whose bound source can carry more than one node label ("Create
        // rel bound by multiple node labels is not supported"), so the MERGE runs
        // once per declared source label; the shared DELETE creates nothing and
        // needs no source label.
        for source in ["Function", "Struct"] {
            conn.query(&format!(
                "MATCH (t:UnresolvedTarget {{fqn: {t}}}) \
                 MATCH (b:Struct {{fqn: {t}}}) \
                 WHERE b.status IS NULL OR b.status <> 'planned' \
                 MATCH (a:{source})-[r:UnresolvedUse]->(t) MERGE (a)-[:Uses]->(b)"
            ))?;
        }
        conn.query(&format!(
            "MATCH (t:UnresolvedTarget {{fqn: {t}}}) \
             MATCH (b:Struct {{fqn: {t}}}) \
             WHERE b.status IS NULL OR b.status <> 'planned' \
             MATCH (a)-[r:UnresolvedUse]->(t) DELETE r"
        ))?;
    }

    // GC the now-orphaned shared rows by reference, as `apply`'s last stage
    // does, but bounded to this delta's targets: those are the only orphans the
    // deletes above can create.
    conn.query(&format!(
        "MATCH (u:UnresolvedTarget) WHERE u.fqn IN [{}] \
         AND NOT (u)<-[:UnresolvedCall]-() AND NOT (u)<-[:UnresolvedUse]-() \
         DETACH DELETE u",
        literal_list(newly_real)
    ))?;
    Ok(())
}

/// Single-quotes a value for a Cypher string literal.
fn lit(value: &str) -> String {
    format!("'{}'", cypher_escape(value))
}

/// A Cypher list literal of single-quoted strings.
fn literal_list(values: &BTreeSet<String>) -> String {
    values.iter().map(|v| lit(v)).collect::<Vec<_>>().join(", ")
}
