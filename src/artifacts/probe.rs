//! The scan-freshness probe helpers shared by the artifacts DB helpers, the
//! session server and the git freshness probes: DB row query plumbing,
//! schema-compatibility introspection, authored-identity digests and the CoW
//! copy helpers.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use lbug::{Connection, Database};

use crate::artifacts::PreviousScan;
use crate::artifacts::db::system_config;
use crate::graph::{Graph, Node, NodeKind};
use crate::load;
use crate::schema::Record;

// ---------------------------------------------------------------------------
// Authored/transient identity
// ---------------------------------------------------------------------------

/// The canonical digest of the assembled graph's **authored/transient** rows —
/// the layer/plan/feedback node kinds (`Requirement`, `Note`, `Feedback`,
/// `PlanPhase`, `Task`, `Stakeholder`, `User`, `DomainGroup`, `Entity`,
/// `Value`, `Service`, `System`, `Container`, `Component`, `Person`,
/// `Constraint`) and the edges those nodes author.
///
/// ## Canonical form
///
/// Every authored/transient node contributes one row, every edge whose SOURCE
/// node is one of those kinds contributes one row, and each row is a JSON array
/// of strings:
///
/// * node — `["N", <DB table>, <column 1>, …, <column n>]`, the table's columns
///   in `create_schema` order, so the digest is reproducible from the seed DB's
///   own rows. A missing property is normalized to exactly what
///   `build_load_files` writes: the empty string for an absent string, `0` for
///   an absent `PlanPhase.number`. `PlanPhase.completion` folds as the
///   `true`/`false`/empty-string spelling that column carries — the derived
///   verdict `ingest` projects, never a second boolean vocabulary;
/// * edge — `["E", <DB rel table>, <from>, <to>]`. The source-kind filter
///   excludes the code pairs of the shared `Contains`/`Calls`/`Uses` tables and
///   includes `Details`/`Reviews`/`SpecImplementedBy` edges whose target is a
///   code FQN.
///
/// The rows are sorted (so set iteration order never matters) and folded into a
/// 64-bit FNV-1a digest rendered as 16 lowercase hex digits. Pure: it reads
/// only `graph` — no filesystem, database, git, or process. A code target
/// absent from `graph` contributes no edge row.
pub fn assembled_authored_identity(graph: &Graph) -> String {
    // The Option→value normalization `build_load_files` applies: an absent
    // string is written as "", never NULL, so both sides agree.
    let empty = |v: &Option<String>| v.clone().unwrap_or_default();

    let node_row = |fqn: &str, node: &Node| -> Option<String> {
        let mut row: Vec<String> = Vec::new();
        match node.kind {
            NodeKind::Requirement => {
                row.push("N".into());
                row.push("Requirement".into());
                row.push(fqn.into());
                row.push(empty(&node.id));
                row.push(empty(&node.title));
                row.push(empty(&node.body));
                row.push(empty(&node.feature));
            }
            NodeKind::Note => {
                row.push("N".into());
                row.push("Note".into());
                row.push(fqn.into());
                row.push(empty(&node.body));
                row.push(empty(&node.sub_kind));
            }
            NodeKind::Feedback => {
                row.push("N".into());
                row.push("Feedback".into());
                row.push(fqn.into());
                row.push(empty(&node.body));
                row.push(empty(&node.status));
                row.push(empty(&node.disposition));
            }
            NodeKind::PlanPhase => {
                row.push("N".into());
                row.push("PlanPhase".into());
                row.push(fqn.into());
                row.push(node.number.unwrap_or_default().to_string());
                row.push(empty(&node.title));
                row.push(empty(&node.deliverable));
                row.push(empty(&node.status));
                // The derived verdict, in the `git_clean` true/false/empty
                // spelling `build_load_files` writes for that column.
                row.push(node.completion.map(|c| c.to_string()).unwrap_or_default());
            }
            NodeKind::Task => {
                row.push("N".into());
                row.push("Task".into());
                row.push(fqn.into());
                row.push(empty(&node.title));
                row.push(empty(&node.status));
            }
            NodeKind::Stakeholder => {
                row.push("N".into());
                row.push("Stakeholder".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::Entity => {
                row.push("N".into());
                row.push("Entity".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::System => {
                row.push("N".into());
                row.push("System".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::Container => {
                row.push("N".into());
                row.push("Container".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.sub_kind));
                row.push(empty(&node.body));
            }
            NodeKind::Component => {
                row.push("N".into());
                row.push("Component".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::User => {
                row.push("N".into());
                row.push("User".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::Group => {
                row.push("N".into());
                row.push("DomainGroup".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.attribute));
                row.push(empty(&node.root));
                row.push(empty(&node.body));
            }
            NodeKind::Value => {
                row.push("N".into());
                row.push("Value".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::Service => {
                row.push("N".into());
                row.push("Service".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::Person => {
                row.push("N".into());
                row.push("Person".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::Actor => {
                row.push("N".into());
                row.push("Actor".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::Role => {
                row.push("N".into());
                row.push("Role".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            NodeKind::Constraint => {
                row.push("N".into());
                row.push("Constraint".into());
                row.push(fqn.into());
                row.push(empty(&node.name));
                row.push(empty(&node.body));
            }
            _ => return None,
        }
        Some(serde_json::to_string(&row).expect("a JSON array of strings is always serializable"))
    };

    let is_authored = |kind: NodeKind| {
        matches!(
            kind,
            NodeKind::Requirement
                | NodeKind::Note
                | NodeKind::Feedback
                | NodeKind::PlanPhase
                | NodeKind::Task
                | NodeKind::Stakeholder
                | NodeKind::User
                | NodeKind::Group
                | NodeKind::Entity
                | NodeKind::Value
                | NodeKind::Service
                | NodeKind::System
                | NodeKind::Container
                | NodeKind::Component
                | NodeKind::Person
                | NodeKind::Actor
                | NodeKind::Role
                | NodeKind::Constraint
        )
    };

    let mut rows: Vec<String> = Vec::new();
    for (fqn, node) in &graph.nodes {
        if let Some(row) = node_row(fqn, node) {
            rows.push(row);
        }
    }

    // The loader writes a spec edge into the DB only when its `(table, from, to)`
    // kind pair is one the schema declares ([`load::tables::rel_table_pairs`],
    // the single enumeration shared with `build_load_files`/`create_schema`).
    // The DB-side twin ([`seed_authored_identity`]) can therefore only ever
    // observe those pairs, so the graph-side canonical form must apply the same
    // filter: a raw `graph.*` edge whose pair is undeclared — e.g. a legacy
    // `Note`→`Note` `details` the write-time validator now refuses
    // ([`crate::layers::validate`]) — is not representable in the DB and must
    // not contribute a row, or the two digests can never agree and freshness
    // fails closed forever.
    let pair_allowed = |table: &str, from: NodeKind, to: NodeKind| {
        let (from_label, to_label) = (load::tables::label_of(from), load::tables::label_of(to));
        load::tables::rel_table_pairs()
            .iter()
            .any(|(t, f, o)| *t == table && *f == from_label && *o == to_label)
    };
    // An edge belongs to the authored/transient set iff its SOURCE is one of the
    // authored/transient kinds AND its `(table, from, to)` pair is DB-declared:
    // this keeps the shared `Contains`/`Calls`/`Uses` tables' code pairs out
    // while retaining authored edges whose target is a code FQN (`Details`,
    // `Reviews`, `SpecImplementedBy`).
    let mut add_edges = |table: &str, edges: &HashSet<(String, String)>| {
        for (from, to) in edges {
            let Some(from_node) = graph.nodes.get(from) else {
                continue;
            };
            if !is_authored(from_node.kind) {
                continue;
            }
            let Some(to_node) = graph.nodes.get(to) else {
                continue;
            };
            if to_node.kind == NodeKind::UnresolvedTarget {
                continue;
            }
            if !pair_allowed(table, from_node.kind, to_node.kind) {
                continue;
            }
            rows.push(
                serde_json::to_string(&["E", table, from.as_str(), to.as_str()])
                    .expect("a JSON array of strings is always serializable"),
            );
        }
    };
    add_edges("Contains", &graph.contains);
    add_edges("Calls", &graph.calls);
    add_edges("Uses", &graph.uses);
    add_edges("Details", &graph.details);
    add_edges("Reviews", &graph.reviews);
    add_edges("Gates", &graph.gates);
    add_edges("DrivenBy", &graph.driven_by);
    add_edges("Represents", &graph.represents);
    add_edges("SpecImplementedBy", &graph.spec_implemented_by);
    add_edges("AppliesTo", &graph.applies_to);
    add_edges("Publishes", &graph.publishes);
    add_edges("Subscribes", &graph.subscribes);
    add_edges("Requires", &graph.requires);
    add_edges("Reads", &graph.reads);
    add_edges("Writes", &graph.writes);
    add_edges("IsRole", &graph.is_role);
    add_edges("Realises", &graph.realises);
    for (table, set) in load::tables::TASK_EDGE_TABLES {
        add_edges(table, set(graph));
    }

    // Order-independent: sort before folding, then include the row separator so
    // adjacent rows can never run together ambiguously.
    rows.sort();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row in &rows {
        for &byte in row.as_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= u64::from(b'\n');
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The canonical digest of a **seed DB's own** authored/transient rows — the
/// DB-side twin of [`assembled_authored_identity`].
///
/// Reads those authored/transient rows over the handle-free live session
/// request (`crate::session::request` query operations), never by opening lbug
/// directly; the layout root is derived from `previous` as the grandparent of
/// `<apg_root>/.trans/db.lbug`. Reproduces, from the DB's own rows, the exact
/// canonical form [`assembled_authored_identity`] computes from an assembled
/// [`Graph`]: one row per authored/transient node — the eighteen
/// layer/plan/feedback tables, whose columns are projected in `create_schema`
/// order — and one row per edge in the authored/transient rel tables (the
/// shared code rels plus [`load::tables::TASK_EDGE_TABLES`]) whose SOURCE FQN
/// belongs to one of those tables. Each row is a JSON array of
/// strings; the rows are sorted and folded into the same 64-bit FNV-1a digest.
///
/// Pure of side effects on the DB (read-only; no writes and no schema changes)
/// and never panics: a missing, unreadable, pending or schema-broken DB — or one
/// missing a table — or a session failure is returned as
/// [`SeedFallback::Unreadable`], except a session read's distinguished
/// [`crate::session::LockOrderRefusal`], which is carried as
/// [`SeedFallback::LockOrder`].
pub fn seed_authored_identity(previous: &Path) -> Result<String, SeedFallback> {
    let apg_root = previous.parent().and_then(Path::parent).ok_or_else(|| {
        SeedFallback::Unreadable(format!(
            "cannot derive the apg layout root from {}: expected <apg_root>/.trans/db.lbug",
            previous.display()
        ))
    })?;
    seed_authored_identity_with(|cypher| {
        let request = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": cypher }),
            caller: serde_json::Value::Null,
            durable: false,
        };
        let responses = crate::session::request(apg_root, &request)?;
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        for response in responses {
            if response.status == "error" {
                anyhow::bail!(
                    "{}",
                    response
                        .error
                        .unwrap_or_else(|| "session query failed".to_string())
                );
            }
            if !response.columns.is_empty() {
                columns = response.columns;
            }
            for row in response.rows {
                let serde_json::Value::Object(object) = row else {
                    anyhow::bail!("session query response row is not an object");
                };
                rows.push(object);
            }
        }
        Ok((columns, rows))
    })
}

/// The query-transport-independent authored-digest core: performs the
/// authored/transient node and edge row reads through `run` — returning the
/// `(columns, row-maps)` shape the session's `query_rows` seam produces — and
/// folds them into the canonical 64-bit FNV-1a digest.
pub(crate) fn seed_authored_identity_with(
    run: impl Fn(&str) -> anyhow::Result<(Vec<String>, Vec<serde_json::Map<String, serde_json::Value>>)>,
) -> Result<String, SeedFallback> {
    let run = |cypher: &str| {
        run(cypher).map_err(|e| {
            match e
                .chain()
                .find_map(|source| source.downcast_ref::<crate::session::LockOrderRefusal>())
            {
                Some(refusal) => SeedFallback::LockOrder(refusal.clone()),
                None => SeedFallback::Unreadable(e.to_string()),
            }
        })
    };
    type Row = serde_json::Map<String, serde_json::Value>;
    let cell = |row: &Row, key: &str| -> String {
        row.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };

    // Every authored/transient node table and its columns in `create_schema`
    // order — the exact table/column vocabulary `build_load_files` writes.
    let node_tables: [(&str, &[&str]); 18] = [
        ("Requirement", &["fqn", "id", "title", "body", "feature"]),
        ("Note", &["fqn", "body", "kind"]),
        ("Feedback", &["fqn", "body", "status", "disposition"]),
        (
            "PlanPhase",
            &[
                "fqn",
                "number",
                "title",
                "deliverable",
                "status",
                "completion",
            ],
        ),
        ("Task", &["fqn", "title", "status"]),
        ("Stakeholder", &["fqn", "name", "body"]),
        ("Entity", &["fqn", "name", "body"]),
        ("System", &["fqn", "name", "body"]),
        ("Container", &["fqn", "name", "kind", "body"]),
        ("Component", &["fqn", "name", "body"]),
        ("User", &["fqn", "name", "body"]),
        ("DomainGroup", &["fqn", "name", "attribute", "root", "body"]),
        ("Value", &["fqn", "name", "body"]),
        ("Service", &["fqn", "name", "body"]),
        ("Person", &["fqn", "name", "body"]),
        ("Actor", &["fqn", "name", "body"]),
        ("Role", &["fqn", "name", "body"]),
        ("Constraint", &["fqn", "name", "body"]),
    ];

    let mut authored: HashSet<String> = HashSet::new();
    let mut rows: Vec<String> = Vec::new();
    for (table, columns) in node_tables {
        let projection = columns
            .iter()
            .enumerate()
            .map(|(i, c)| format!("n.`{c}` AS c{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let (column_names, node_rows) = run(&format!("MATCH (n:{table}) RETURN {projection}"))?;
        for row in node_rows {
            let mut canonical: Vec<String> = Vec::with_capacity(columns.len() + 2);
            canonical.push("N".into());
            canonical.push(table.into());
            for i in 0..columns.len() {
                let key = column_names.get(i).map(String::as_str).unwrap_or("");
                canonical.push(cell(&row, key));
            }
            authored.insert(canonical[2].clone());
            rows.push(
                serde_json::to_string(&canonical)
                    .map_err(|e| SeedFallback::Unreadable(e.to_string()))?,
            );
        }
    }

    // An edge belongs to the authored/transient set iff its SOURCE FQN is one
    // of the authored/transient nodes — the same source-kind filter
    // `assembled_authored_identity` applies. This drops the shared
    // `Contains`/`Calls`/`Uses` tables' code pairs while retaining authored
    // edges whose target is a code FQN (`Details`, `Reviews`,
    // `SpecImplementedBy`).
    //
    // Each pair is read with BOTH endpoint labels pinned AND a from-FQN
    // predicate, straight from the one schema declaration
    // [`load::tables::rel_table_pairs`]: once a rel group has been written by a
    // MERGE projection, a label-pinned read alone still lets LadybugDB 0.22.3
    // project an off-pair `a.fqn` across the group's sub-tables, so a durable
    // write would otherwise leave the digest divergent. The predicate (`a.fqn
    // <> ''`) excludes nothing — every authored node's primary key is
    // non-empty — while forcing the from node through its own table. A
    // code-label source can never be an authored node, so its pairs carry no
    // authored row and are skipped.
    for &(table, from_label, to_label) in load::tables::rel_table_pairs() {
        if load::tables::is_code_label(from_label) {
            continue;
        }
        let (column_names, edge_rows) = run(&format!(
            "MATCH (a:{from_label})-[:{table}]->(b:{to_label}) WHERE a.fqn <> '' RETURN a.fqn AS from_fqn, b.fqn AS to_fqn"
        ))?;
        for row in edge_rows {
            let from_key = column_names.first().map(String::as_str).unwrap_or("");
            let from = cell(&row, from_key);
            if authored.contains(&from) {
                let to_key = column_names.get(1).map(String::as_str).unwrap_or("");
                let to = cell(&row, to_key);
                rows.push(
                    serde_json::to_string(&["E", table, from.as_str(), to.as_str()])
                        .map_err(|e| SeedFallback::Unreadable(e.to_string()))?,
                );
            }
        }
    }

    // Byte-identical canonical fold to `assembled_authored_identity`: sort, then
    // fold each row plus its separator into the 64-bit FNV-1a digest.
    rows.sort();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row in &rows {
        for &byte in row.as_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= u64::from(b'\n');
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(format!("{hash:016x}"))
}

/// The canonical digest of the worktree's **authored/transient sources** — the
/// tree-side source of truth for [`seed_authored_identity`]'s DB-side digest.
///
/// Assembles exactly the post-code record stream `cmd_scan` chains after the
/// scanner records — the durable `apg/layers/**` tree via
/// [`crate::layers::ingest_tree`] plus the transient `.trans/plans/*.jsonl` and
/// `.trans/<tier>/*.jsonl` legs via [`crate::specs::plan_files`] /
/// [`crate::specs::trans_mirror_files`] — and folds it through the single
/// canonicalizer [`assembled_authored_identity`], so the result is
/// byte-identical to those same authored rows' entry in a real scan's assembled
/// graph.
///
/// Every code-side fact comes from the `previous` snapshot of the previous
/// worktree database: the code-reference universe `ingest_tree` validates
/// `implemented-by` targets against, each code FQN's recorded Implementation
/// kind, and the `Agent` records. A `None` snapshot (an absent, unreadable or
/// pending-state database) contributes empty universes, kinds and agents, so
/// the digest then reflects only the durable layers and the transient plan
/// legs.
///
/// Those real code FQNs are ALSO carried into the assembly as placeholder code
/// nodes, so `ingest`'s finalize keeps the authored→code edges (`implemented-by`,
/// `details`, `reviews`) exactly as the real scan's assembled graph does — the
/// real scan has the actual code nodes; the tree has none. A `PlannedNode`
/// placeholder enters at its exact FQN (no language re-rooting) at the
/// recorded kind the snapshot resolves for that FQN — the database row's
/// recorded kind, and `module` only for a FQN no row names — so the kind-paired
/// Task operation edges (`struct_modify` and its siblings) survive finalize
/// exactly as they do against the real nodes. Being a code kind, the
/// placeholder contributes no authored row to the digest; its only effect is to
/// keep those edges. The snapshot's `Agent` records are carried the same way,
/// as `Agent` placeholders, so the `AssignedTo` edges targeting them survive
/// finalize; `Agent` is not an authored kind either, so the digest gains only
/// those edges.
///
/// The `previous` snapshot is supplied by the caller — [`tree_authored_identity`]
/// reads it once via [`crate::artifacts::PreviousScan::capture_result`]. Every
/// remaining failure (a malformed layers/transient file, a drift ref) is
/// returned as an `Err`.
pub fn tree_authored_identity_with(
    apg_root: &Path,
    previous: Option<PreviousScan>,
) -> anyhow::Result<String> {
    let (scanned, planned) = previous
        .as_ref()
        .map(|p| (p.scanned.clone(), p.planned.clone()))
        .unwrap_or_default();

    // The durable tree (validated against the code/planned universes) plus the
    // worktree's transient legs — exactly `cmd_scan`'s post-code record stream.
    let mut records = crate::layers::ingest_tree(apg_root, &scanned, &planned)?;
    for path in crate::specs::plan_files(apg_root)
        .into_iter()
        .chain(crate::specs::trans_mirror_files(apg_root))
    {
        records.extend(crate::specs::read_jsonl(&path)?);
    }

    // Placeholder code nodes for the code universe — the analog of the real
    // scan's actual code nodes, without which `ingest`'s finalize would prune
    // every authored→code edge (the target node would be absent). Each carries
    // the recorded Implementation kind, so the kind-paired Task operation edges
    // survive finalize. Both universes and the kind map sweep the same four code
    // labels, so every universe FQN is row-named and the `module` fallback is
    // defensive only. Code kinds contribute no authored row, so the digest is
    // unchanged by their presence other than through the edges they keep.
    let kinds = previous.as_ref().map(|p| &p.kinds);
    for fqn in scanned.iter().chain(planned.iter()) {
        records.push(Record::PlannedNode {
            fqn: fqn.clone(),
            kind: kinds
                .and_then(|kinds| kinds.get(fqn))
                .cloned()
                .unwrap_or_else(|| "module".to_string()),
            name: String::new(),
            parent: String::new(),
        });
    }

    // Placeholder Agent nodes for the previous database's `Agent` rows — the
    // analog of the real scan's actual Agent nodes, without which `ingest`'s
    // finalize would prune every `AssignedTo` edge (the target node would be
    // absent). `Agent` is not an authored kind, so it contributes no authored
    // row; its only effect is to keep those edges. The snapshot already holds
    // these `Agent` records (its `name` is the FQN sans `agent.` prefix).
    if let Some(previous) = &previous {
        records.extend(previous.agents.iter().cloned());
    }

    // The same implementation-phase stamp evidence `cmd_scan` threads into its
    // ingest: `PlanPhase.completion` folds over it — the verdict derives from a
    // non-empty task set, every task `done` or `cancelled`, this valid stamp
    // and zero open Feedback — so the tree-side cells are byte-identical to the
    // seed DB's (projected by a scan over that evidence).
    let stamps = crate::artifacts::stamp::gate::implementation_phase_stamps(apg_root)?;
    let (graph, _) = crate::ingest::ingest(
        records,
        &crate::ingest::IngestOptions {
            blacklist: &[],
            language: "",
            config: None,
            base: None,
            ignore: None,
            stamps: Some(&stamps),
        },
        None,
    );
    Ok(assembled_authored_identity(&graph))
}

/// The canonical digest of the worktree's **authored/transient sources**: read
/// the previous database snapshot once via
/// [`crate::artifacts::PreviousScan::capture_result`] (handle-free live-session
/// request, a session [`crate::session::LockOrderRefusal`] propagates as the
/// outermost error) and delegate to [`tree_authored_identity_with`].
pub fn tree_authored_identity(apg_root: &Path) -> anyhow::Result<String> {
    let previous = crate::artifacts::PreviousScan::capture_result(apg_root)?;
    tree_authored_identity_with(apg_root, previous)
}

/// The pure content-key equivalence the seed guard applies: the seed
/// is current iff BOTH sides carry a key and they are equal. A missing key on
/// either side is never equivalent — a seed DB or a shared record written before
/// the content key cannot be verified as the same tree, so the caller
/// runs the full load (the correctness reference) rather than publish a
/// divergence. No filesystem, no database.
pub fn seed_key_matches(seed: Option<&str>, expected: Option<&str>) -> bool {
    matches!((seed, expected), (Some(s), Some(r)) if s == r)
}

// ---------------------------------------------------------------------------
// Schema compatibility
// ---------------------------------------------------------------------------

/// Compares `previous`'s structural fingerprint to this binary's
/// `create_schema`. The previous database's schema is read over the handle-free
/// live session request (`crate::session::request` query operations), never by
/// opening lbug directly; the layout root is derived from `previous` as the
/// grandparent of `<apg_root>/.trans/db.lbug`. A session/read failure or a
/// fingerprint mismatch is the invalidation; a session read's distinguished
/// [`crate::session::LockOrderRefusal`] is carried as
/// [`SeedFallback::LockOrder`] rather than flattened. No temp file is created
/// on this path.
///
/// This is the shared schema-shape question: the scan freshness probes
/// (`crate::git::state`'s freshness snapshot through [`validate_compatible`],
/// and the session server's held-handle `schema_compatible` closure) and the
/// crash/shape-change recovery path ask the same one comparison rather than
/// probing the previous database a second time.
pub fn validate_compatible(previous: &Path) -> Result<(), SeedFallback> {
    let apg_root = previous.parent().and_then(Path::parent).ok_or_else(|| {
        SeedFallback::Unreadable(format!(
            "cannot derive the apg layout root from {}: expected <apg_root>/.trans/db.lbug",
            previous.display()
        ))
    })?;
    validate_compatible_with(|cypher| {
        let request = crate::session::protocol::Request {
            operation: "query".to_string(),
            args: serde_json::json!({ "cypher": cypher }),
            caller: serde_json::Value::Null,
            durable: false,
        };
        let responses = crate::session::request(apg_root, &request)?;
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        for response in responses {
            if response.status == "error" {
                anyhow::bail!(
                    "{}",
                    response
                        .error
                        .unwrap_or_else(|| "session query failed".to_string())
                );
            }
            if !response.columns.is_empty() {
                columns = response.columns;
            }
            for row in response.rows {
                let serde_json::Value::Object(object) = row else {
                    anyhow::bail!("session query response row is not an object");
                };
                rows.push(object);
            }
        }
        Ok((columns, rows))
    })
}

/// The query-transport-independent schema-shape core: performs the
/// `show_tables` / `table_info` / `show_connection` introspection through
/// `run` — returning the `(columns, row-maps)` shape the session's
/// `query_rows` seam produces — and compares the result against this binary's
/// [`expected_schema`]. A query failure or a fingerprint mismatch is the
/// invalidation.
pub(crate) fn validate_compatible_with(
    run: impl Fn(&str) -> anyhow::Result<(Vec<String>, Vec<serde_json::Map<String, serde_json::Value>>)>,
) -> Result<(), SeedFallback> {
    let run = |cypher: &str| {
        run(cypher).map_err(|e| {
            match e
                .chain()
                .find_map(|source| source.downcast_ref::<crate::session::LockOrderRefusal>())
            {
                Some(refusal) => SeedFallback::LockOrder(refusal.clone()),
                None => SeedFallback::Unreadable(e.to_string()),
            }
        })
    };
    type Row = serde_json::Map<String, serde_json::Value>;
    let cell = |row: &Row, key: &str| -> String {
        row.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let require = |columns: &[String], want: &str| -> Result<(), SeedFallback> {
        column_index(columns, want)
            .map(|_| ())
            .map_err(|e| SeedFallback::Unreadable(e.to_string()))
    };

    let (header, rows) = run("CALL show_tables() RETURN name, type")?;
    require(&header, "name")?;
    require(&header, "type")?;
    let mut actual = BTreeMap::new();
    for row in rows {
        let name = cell(&row, "name");
        let kind = cell(&row, "type");
        let (info_columns, info_rows) = run(&format!(
            "CALL table_info('{}') RETURN *",
            cypher_escape(&name)
        ))?;
        require(&info_columns, "name")?;
        require(&info_columns, "type")?;
        let has_pk = info_columns.iter().any(|n| n == "primary key");
        let columns: Vec<ColumnShape> = info_rows
            .iter()
            .map(|row| ColumnShape {
                name: cell(row, "name"),
                type_name: cell(row, "type"),
                primary_key: has_pk && cell(row, "primary key") == "True",
            })
            .collect();
        let connections = if kind == "REL" {
            let (connection_columns, connection_rows) = run(&format!(
                "CALL show_connection('{}') RETURN *",
                cypher_escape(&name)
            ))?;
            require(&connection_columns, "source table name")?;
            require(&connection_columns, "destination table name")?;
            connection_rows
                .iter()
                .map(|row| {
                    (
                        cell(row, "source table name"),
                        cell(row, "destination table name"),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        actual.insert(
            name,
            TableShape {
                kind,
                columns,
                connections,
            },
        );
    }
    let expected = expected_schema()
        .map_err(|e| SeedFallback::Unreadable(format!("cannot derive the expected schema: {e}")))?;
    if actual != expected {
        return Err(SeedFallback::IncompatibleSchema(diff_summary(
            &actual, &expected,
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Schema fingerprint
// ---------------------------------------------------------------------------

/// One column of a node/rel table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnShape {
    name: String,
    type_name: String,
    primary_key: bool,
}

/// One table's structural shape: its kind (`NODE`/`REL`), its ordered columns,
/// and — for a rel table — its declared `(from, to)` connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableShape {
    kind: String,
    columns: Vec<ColumnShape>,
    connections: Vec<(String, String)>,
}

/// The whole-DB structural fingerprint: table name → shape. A `BTreeMap` so the
/// engine's internal table ordering never affects the comparison.
pub type SchemaFingerprint = BTreeMap<String, TableShape>;

/// The process-wide [`expected_schema`] cache: the fingerprint is deterministic
/// for a given binary, so every `validate_compatible` call in the process (and
/// every fixture that asks the same question) shares one derivation.
static EXPECTED_SCHEMA: OnceLock<SchemaFingerprint> = OnceLock::new();

/// Runs `build` at most once per process against `cell`, cloning the cached
/// value for every call after the first. An errored build leaves `cell` unset —
/// the failure is returned to this caller but never cached, so the next call
/// runs `build` again and reports it again.
pub(crate) fn cached_fingerprint(
    cell: &OnceLock<SchemaFingerprint>,
    build: impl FnOnce() -> anyhow::Result<SchemaFingerprint>,
) -> anyhow::Result<SchemaFingerprint> {
    if let Some(fingerprint) = cell.get() {
        return Ok(fingerprint.clone());
    }
    let built = build()?;
    // A concurrent builder may have won the race; the fingerprint is
    // deterministic, so whichever value landed is correct.
    let _ = cell.set(built);
    Ok(cell
        .get()
        .expect("the fingerprint cell is populated above")
        .clone())
}

/// This binary's expected schema fingerprint: run its own `create_schema`
/// against a throwaway in-memory DB and introspect it, once per process.
/// Deriving the expectation from the very DDL the full load uses makes the
/// check self-maintaining — a schema change can never leave a stale expectation
/// behind.
fn expected_schema() -> anyhow::Result<SchemaFingerprint> {
    cached_fingerprint(&EXPECTED_SCHEMA, || {
        let db = Database::in_memory(system_config(false)?)?;
        let conn = Connection::new(&db)?;
        load::create_schema(&conn)?;
        extract_schema(&conn)
    })
}

/// Reads the whole structural fingerprint of the open DB: every table's name,
/// kind (`NODE`/`REL`), columns (name/type/primary-key) and, for rel tables, its
/// declared `(from, to)` connections.
pub fn extract_schema(conn: &Connection) -> anyhow::Result<SchemaFingerprint> {
    let (names, rows) = query_rows(conn, "CALL show_tables() RETURN name, type")?;
    let name_i = column_index(&names, "name")?;
    let type_i = column_index(&names, "type")?;

    let mut out = BTreeMap::new();
    for row in rows {
        let name = cell(&row, name_i);
        let kind = cell(&row, type_i);
        let columns = table_columns(conn, &name)?;
        let connections = if kind == "REL" {
            table_connections(conn, &name)?
        } else {
            Vec::new()
        };
        out.insert(
            name,
            TableShape {
                kind,
                columns,
                connections,
            },
        );
    }
    Ok(out)
}

/// The ordered columns of `table` (`primary key` is absent on rel tables).
fn table_columns(conn: &Connection, table: &str) -> anyhow::Result<Vec<ColumnShape>> {
    let (names, rows) = query_rows(
        conn,
        &format!("CALL table_info('{}') RETURN *", cypher_escape(table)),
    )?;
    let name_i = column_index(&names, "name")?;
    let type_i = column_index(&names, "type")?;
    let pk_i = names.iter().position(|n| n == "primary key");

    let mut columns = Vec::with_capacity(rows.len());
    for row in rows {
        columns.push(ColumnShape {
            name: cell(&row, name_i),
            type_name: cell(&row, type_i),
            primary_key: pk_i.is_some_and(|i| cell(&row, i) == "True"),
        });
    }
    Ok(columns)
}

/// The declared `(from, to)` connections of a rel `table`.
fn table_connections(conn: &Connection, table: &str) -> anyhow::Result<Vec<(String, String)>> {
    let (names, rows) = query_rows(
        conn,
        &format!("CALL show_connection('{}') RETURN *", cypher_escape(table)),
    )?;
    let from_i = column_index(&names, "source table name")?;
    let to_i = column_index(&names, "destination table name")?;
    Ok(rows
        .into_iter()
        .map(|r| (cell(&r, from_i), cell(&r, to_i)))
        .collect())
}

/// A compact human explanation of the fingerprint difference — the
/// missing/extra/changed table names only (a full column diff would be noise on
/// a scan log line).
fn diff_summary(actual: &SchemaFingerprint, expected: &SchemaFingerprint) -> String {
    let missing: Vec<&str> = expected
        .keys()
        .filter(|k| !actual.contains_key(*k))
        .map(String::as_str)
        .collect();
    let extra: Vec<&str> = actual
        .keys()
        .filter(|k| !expected.contains_key(*k))
        .map(String::as_str)
        .collect();
    let changed: Vec<&str> = expected
        .iter()
        .filter(|(k, v)| actual.get(*k).is_some_and(|a| a != *v))
        .map(|(k, _)| k.as_str())
        .collect();

    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!("missing tables: {}", missing.join(", ")));
    }
    if !extra.is_empty() {
        parts.push(format!("unexpected tables: {}", extra.join(", ")));
    }
    if !changed.is_empty() {
        parts.push(format!("changed tables: {}", changed.join(", ")));
    }
    if parts.is_empty() {
        parts.push("schema differs".to_string());
    }
    parts.join("; ")
}

// ---------------------------------------------------------------------------
// Query plumbing
// ---------------------------------------------------------------------------

/// Runs `query` and returns its column names plus every row's cells as strings.
pub fn query_rows(
    conn: &Connection,
    query: &str,
) -> anyhow::Result<(Vec<String>, Vec<Vec<String>>)> {
    let result = conn.query(query)?;
    let names = result.get_column_names();
    let rows = result
        .map(|row| row.iter().map(|v| v.to_string()).collect())
        .collect();
    Ok((names, rows))
}

/// The index of column `want` in a result's header.
pub fn column_index(names: &[String], want: &str) -> anyhow::Result<usize> {
    names
        .iter()
        .position(|n| n == want)
        .ok_or_else(|| anyhow::anyhow!("query result is missing the `{want}` column: {names:?}"))
}

/// Cell `i` of `row`, or an empty string when the row is short.
pub fn cell(row: &[String], i: usize) -> String {
    row.get(i).cloned().unwrap_or_default()
}

/// Escapes a value for a single-quoted Cypher string literal.
pub(crate) fn cypher_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

// ---------------------------------------------------------------------------
// Copy helpers
// ---------------------------------------------------------------------------

/// The temp sibling of `target`, in the SAME directory as `target` so the
/// publish is an atomic, same-filesystem `rename`. `tag` separates the seed's
/// own temp from [`clone_or_copy`]'s staged temp.
fn temp_sibling(target: &Path, tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "db.lbug".to_string());
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!(".{file}.{tag}-{}-{nanos}.tmp", std::process::id()))
}

/// Stages `src` at `dst`: a copy-on-write clone where the platform/filesystem
/// supports one, a plain byte copy on any unsupported/failed clone.
///
/// The staged bytes go to a fresh same-directory temp sibling and are renamed
/// over `dst` only once complete, so `dst` may exist (replace semantics), a
/// reader never observes a partial file, and a failed clone or copy leaves the
/// previous `dst` untouched.
pub fn clone_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    let tmp = temp_sibling(dst, "copy");
    let _ = std::fs::remove_file(&tmp);
    let staged = match clone_file(src, &tmp) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Unsupported or failed clone (e.g. cross-device, a filesystem
            // without CoW support): discard the partial clone and byte-copy.
            let _ = std::fs::remove_file(&tmp);
            std::fs::copy(src, &tmp).map(|_| ())
        }
    };
    match staged.and_then(|()| std::fs::rename(&tmp, dst)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// A single-file copy-on-write clone; `dst` must not exist.
#[cfg(target_os = "macos")]
fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let src_c = std::ffi::CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let dst_c = std::ffi::CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: both pointers come from live, non-null, NUL-terminated `CString`s,
    // and `dst` must not exist (see the function's doc above).
    let rc = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    std::fs::set_permissions(dst, src.metadata()?.permissions())
}

/// A single-file copy-on-write clone via the `FICLONE` ioctl; `dst` must not
/// exist.
#[cfg(target_os = "linux")]
fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let from = std::fs::File::open(src)?;
    let to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    // SAFETY: `to` and `from` are two live, owned `File` fds for the duration of
    // the call.
    let rc = unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    std::fs::set_permissions(dst, from.metadata()?.permissions())
}

/// No CoW clone on other platforms: report `ENOTSUP` so [`clone_or_copy`] falls
/// back to the plain byte copy.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_file(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOTSUP))
}

// ---------------------------------------------------------------------------
// The exposed fallback surface
// ---------------------------------------------------------------------------

/// Why a previous `db.lbug` was invalidated and the full load must run. Every
/// variant means the same thing to the caller: run
/// `remove + create_schema + copy_from`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedFallback {
    /// There is no previous `db.lbug` to seed from.
    MissingPrevious,
    /// The previous file could not be opened/read — a storage-format/version
    /// mismatch or corruption. Carries the engine error.
    Unreadable(String),
    /// The previous DB opened but its schema differs from this binary's
    /// `create_schema` — a schema/version mismatch. Carries a table summary.
    IncompatibleSchema(String),
    /// The previous DB was built from a **different tree** than the shared scan
    /// record the delta was derived from — another worktree (or main) scanned
    /// in between, so the shared manifest no longer describes this LOCAL DB.
    /// Carries the seed's recorded content-identity key and the expected
    /// (shared) one.
    StaleSeed { seed: String, recorded: String },
    /// The previous DB was built from the same tree content the delta was
    /// derived from, but its **authored/transient rows** are not the assembled
    /// graph's.
    /// Distinct from [`StaleSeed`](Self::StaleSeed), which is a content-key /
    /// worktree drift: this is the assembled identity's authored/transient
    /// divergence.
    /// Carries the seed DB's authored/transient digest and the assembled
    /// graph's so the log attributes the divergence.
    UnrepresentedAuthored { assembled: String, seed: String },
    /// The whole-file copy succeeded but the copied DB could not be opened.
    SeededCopyUnreadable(String),
    /// A session-backed read returned the distinguished
    /// [`crate::session::LockOrderRefusal`] — this process holds `specs.lock`
    /// and no live session could be discovered. Carries the cloned refusal so
    /// the caller can propagate it instead of treating it as an unreadable
    /// database.
    LockOrder(crate::session::LockOrderRefusal),
}

impl SeedFallback {
    /// A one-line human description for the scan log / dispatch seam.
    pub fn describe(&self) -> String {
        match self {
            SeedFallback::MissingPrevious => "no previous db.lbug to seed from".to_string(),
            SeedFallback::Unreadable(e) => {
                format!("previous db.lbug is not usable by this binary: {e}")
            }
            SeedFallback::IncompatibleSchema(d) => {
                format!("previous db.lbug schema is incompatible: {d}")
            }
            SeedFallback::StaleSeed { seed, recorded } => format!(
                "previous db.lbug was built from content {seed} but the shared scan record is {recorded} (another worktree scanned) — full load"
            ),
            SeedFallback::UnrepresentedAuthored { assembled, seed } => format!(
                "previous db.lbug does not represent the assembled graph's authored/transient rows (seed {seed}, assembled {assembled}) — full load"
            ),
            SeedFallback::SeededCopyUnreadable(e) => {
                format!("seeded db.lbug copy could not be opened: {e}")
            }
            SeedFallback::LockOrder(refusal) => refusal.to_string(),
        }
    }
}

impl std::fmt::Display for SeedFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}
