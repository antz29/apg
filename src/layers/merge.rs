//! Three-way merge of one durable node file (SPEC §4.1): the pure structural
//! core behind the `apg spec merge-driver` git driver.
//!
//! The merge is a standard three-way union over the node file's fields: for
//! every field (the body, each property key, each edge) it keeps the side that
//! changed, keeps the common value when both sides agree, and reports a
//! conflict when both sides changed the same field to different values — it
//! never silently picks a side. The merged node comes back in canonical form
//! (properties in [`BTreeMap`] order, edges sorted by kind and endpoint), so
//! [`super::node_file::write_node`]'s `serde_json::to_string_pretty` output is
//! deterministic for equal inputs.

use std::collections::{BTreeMap, BTreeSet};

use super::node_file::{InEdge, NodeFile, NodeProperties, OutEdge};

/// The result of [`merge`].
#[derive(Debug, Clone, PartialEq)]
pub enum MergeOutcome {
    /// The cleanly merged node, in the canonical form
    /// [`super::node_file::write_node`] serialises.
    Merged(NodeFile),
    /// The fields that changed on both sides in different ways, so no side can
    /// be chosen. Each entry names one field: `layer`/`type`/`name` (the
    /// identity), `body`, `properties.<key>`, `out.<kind>-><target>`, or
    /// `in.<kind><-<source>`.
    Conflict(Vec<String>),
}

/// Three-way merge of one durable node file.
///
/// `base` is the merge base and `ours`/`theirs` the two sides. A field only
/// one side changed takes that side, a field both sides changed identically
/// keeps the common value, and a field both sides changed differently is
/// reported in [`MergeOutcome::Conflict`] rather than chosen. The identity
/// (`layer`/`type`/`name`) must agree across all three sides.
pub fn merge(base: &NodeFile, ours: &NodeFile, theirs: &NodeFile) -> MergeOutcome {
    let mut conflicts = Vec::new();

    if base.layer != ours.layer || ours.layer != theirs.layer {
        conflicts.push("layer".to_string());
    }
    if base.node_type != ours.node_type || ours.node_type != theirs.node_type {
        conflicts.push("type".to_string());
    }
    if base.name != ours.name || ours.name != theirs.name {
        conflicts.push("name".to_string());
    }

    let mut merged = NodeFile {
        layer: ours.layer.clone(),
        node_type: ours.node_type.clone(),
        name: ours.name.clone(),
        body: String::new(),
        properties: NodeProperties::new(),
        out: Vec::new(),
        in_edges: Vec::new(),
    };

    merged.body = three_way(
        "body",
        Some(&base.body),
        Some(&ours.body),
        Some(&theirs.body),
        &mut conflicts,
    )
    .unwrap_or_default();

    let property_keys: BTreeSet<&String> = base
        .properties
        .keys()
        .chain(ours.properties.keys())
        .chain(theirs.properties.keys())
        .collect();
    for key in property_keys {
        if let Some(value) = three_way(
            &format!("properties.{key}"),
            base.properties.get(key),
            ours.properties.get(key),
            theirs.properties.get(key),
            &mut conflicts,
        ) {
            merged.properties.insert(key.clone(), value);
        }
    }

    let out_of = |n: &NodeFile| -> BTreeMap<(String, String), NodeProperties> {
        n.out
            .iter()
            .map(|e| ((e.kind.clone(), e.target.clone()), e.properties.clone()))
            .collect()
    };
    let in_of = |n: &NodeFile| -> BTreeMap<(String, String), NodeProperties> {
        n.in_edges
            .iter()
            .map(|e| ((e.kind.clone(), e.source.clone()), e.properties.clone()))
            .collect()
    };
    let keys_of = |maps: [&BTreeMap<(String, String), NodeProperties>; 3]| {
        maps.into_iter()
            .flat_map(|m| m.keys().cloned())
            .collect::<BTreeSet<_>>()
    };

    let base_out = out_of(base);
    let ours_out = out_of(ours);
    let theirs_out = out_of(theirs);
    for key in keys_of([&base_out, &ours_out, &theirs_out]) {
        if let Some(properties) = three_way(
            &format!("out.{}->{}", key.0, key.1),
            base_out.get(&key),
            ours_out.get(&key),
            theirs_out.get(&key),
            &mut conflicts,
        ) {
            merged.out.push(OutEdge {
                kind: key.0,
                target: key.1,
                properties,
            });
        }
    }

    let base_in = in_of(base);
    let ours_in = in_of(ours);
    let theirs_in = in_of(theirs);
    for key in keys_of([&base_in, &ours_in, &theirs_in]) {
        if let Some(properties) = three_way(
            &format!("in.{}<-{}", key.0, key.1),
            base_in.get(&key),
            ours_in.get(&key),
            theirs_in.get(&key),
            &mut conflicts,
        ) {
            merged.in_edges.push(InEdge {
                kind: key.0,
                source: key.1,
                properties,
            });
        }
    }

    if conflicts.is_empty() {
        MergeOutcome::Merged(merged)
    } else {
        conflicts.sort();
        MergeOutcome::Conflict(conflicts)
    }
}

/// The three-way choice for one optional field: the side that changed wins,
/// identical changes agree, and two different changes are reported to
/// `conflicts` under `field` and resolve to [`None`].
fn three_way<T: Clone + PartialEq>(
    field: &str,
    base: Option<&T>,
    ours: Option<&T>,
    theirs: Option<&T>,
    conflicts: &mut Vec<String>,
) -> Option<T> {
    if ours == theirs {
        ours.cloned()
    } else if ours == base {
        theirs.cloned()
    } else if theirs == base {
        ours.cloned()
    } else {
        conflicts.push(field.to_string());
        None
    }
}
