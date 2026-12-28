use super::*;

use lbug::{Connection, Database};

use crate::artifacts::probe::{SchemaFingerprint, extract_schema};
use crate::load;
use crate::testutil::fixture_db_config;

fn note(fqn: &str, body: &str) -> Record {
    Record::Note {
        fqn: fqn.into(),
        body: body.into(),
        kind: "background".into(),
        properties: crate::layers::NodeProperties::default(),
    }
}

fn uses(from: &str, to: &str) -> Record {
    Record::Uses {
        from: from.into(),
        to: to.into(),
        properties: crate::layers::NodeProperties::default(),
    }
}

/// A fresh derivation of this binary's schema from an in-memory
/// `create_schema`/`extract_schema` pass, independent of any cache. Shared by
/// the int tier's expected-schema-cache tests.
fn fresh_schema_fingerprint() -> anyhow::Result<SchemaFingerprint> {
    let db = Database::in_memory(fixture_db_config())?;
    let conn = Connection::new(&db)?;
    load::create_schema(&conn)?;
    extract_schema(&conn)
}

mod unit {
    use super::*;
    use std::cell::Cell;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    use crate::artifacts::merge::{merge_skips_planned, node_merge};
    use crate::artifacts::probe::{
        SeedFallback, assembled_authored_identity, cached_fingerprint, seed_key_matches,
    };
    use crate::artifacts::project::transient_delta;
    use crate::graph::{Graph, Node, NodeKind};
    use crate::layers::NodeProperties;

    /// The authored record kinds the write-through re-merge used to drop through
    /// `_ => None`: `uses` (Person→Component), `calls` (Service→Service) and
    /// `applies-to` (implementation constraint → scan Language identity) all map
    /// to their rel tables, and the live DB's `AppliesTo` row reconstructs to
    /// the same record. The merge materialises the Language row a target needs
    /// when the record set/DB holds none (a language id no scanned stream
    /// produced, say `rust` in a Go-only repo), so the pair lands instead of
    /// being skipped as a dangling endpoint.
    #[test]
    fn edge_merge_maps_authored_uses_and_calls() {
        assert_eq!(
            edge_merge(&Record::Uses {
                from: "solution.person.alice".into(),
                to: "solution.component.portal".into(),
                properties: NodeProperties::default(),
            }),
            Some((
                "Uses",
                "solution.person.alice",
                "solution.component.portal",
                Some(&NodeProperties::default())
            ))
        );
        assert_eq!(
            edge_merge(&Record::Calls {
                from: "domain.service.a".into(),
                to: "domain.service.b".into(),
                properties: NodeProperties::default(),
            }),
            Some((
                "Calls",
                "domain.service.a",
                "domain.service.b",
                Some(&NodeProperties::default())
            ))
        );

        // applies-to: implementation constraint → the scan Language identity
        // `rust`, mapped to the `AppliesTo` rel table.
        let props = NodeProperties::from([("note".to_string(), "tier-4".to_string())]);
        let applies = Record::AppliesTo {
            from: "implementation.constraint.law".into(),
            to: "rust".into(),
            properties: props.clone(),
        };
        assert_eq!(
            edge_merge(&applies),
            Some((
                "AppliesTo",
                "implementation.constraint.law",
                "rust",
                Some(&props)
            ))
        );
        assert!(rel_pair_allowed("AppliesTo", "Constraint", "Language"));
        // The live DB's AppliesTo row reconstructs to the same record.
        assert_eq!(
            crate::artifacts::db::durable_edge_record(
                "AppliesTo",
                "implementation.constraint.law".into(),
                "rust".into(),
                props,
            ),
            applies
        );

        // The merge materialises the target row before the edge: with no
        // `Language` row labelled by the record set, `rust` is the row to
        // create (`MERGE (n:Language {fqn})`), so `merge_edge` cannot skip the
        // pair as a dangling endpoint.
        let unlabelled = std::collections::HashMap::new();
        assert_eq!(
            crate::artifacts::merge::applies_to_missing_languages(
                std::slice::from_ref(&applies),
                &unlabelled
            ),
            vec!["rust"]
        );
        // A target the record set already labels needs no row.
        let labelled = std::collections::HashMap::from([("rust".to_string(), "Language")]);
        assert!(
            crate::artifacts::merge::applies_to_missing_languages(&[applies], &labelled).is_empty()
        );
    }

    /// The merge guard admits the two authored-only pairs through
    /// [`load::rel_table_pairs`] — the guard's only consumer.
    #[test]
    fn rel_pair_allowed_admits_authored_uses_and_calls() {
        assert!(rel_pair_allowed("Uses", "Person", "Component"));
        assert!(rel_pair_allowed("Calls", "Service", "Service"));
        assert!(rel_pair_allowed("Calls", "Actor", "Service"));
    }

    /// `remove_node` strips incident authored `uses`/`calls` edges too — they
    /// were previously left behind because `edge_endpoints` did not recognize
    /// the two record kinds.
    #[test]
    fn remove_node_strips_incident_uses_and_calls_edges() {
        let mut records = vec![
            Record::Person {
                fqn: "solution.person.alice".into(),
                name: "alice".into(),
                body: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Component {
                fqn: "solution.component.portal".into(),
                name: "portal".into(),
                body: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Uses {
                from: "solution.person.alice".into(),
                to: "solution.component.portal".into(),
                properties: NodeProperties::default(),
            },
            Record::Service {
                fqn: "domain.service.a".into(),
                name: "a".into(),
                body: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Service {
                fqn: "domain.service.b".into(),
                name: "b".into(),
                body: String::new(),
                properties: NodeProperties::default(),
            },
            Record::Calls {
                from: "domain.service.a".into(),
                to: "domain.service.b".into(),
                properties: NodeProperties::default(),
            },
            // An unrelated node + edge that must survive both removals.
            Record::Note {
                fqn: "foo/note-1".into(),
                body: "background".into(),
                kind: "background".into(),
                properties: NodeProperties::default(),
            },
            Record::Details {
                from: "foo/note-1".into(),
                to: "solution.component.portal".into(),
                properties: NodeProperties::default(),
            },
        ];

        remove_node(&mut records, "solution.person.alice");
        remove_node(&mut records, "domain.service.a");

        let has_node = |fqn: &str| records.iter().any(|r| node_fqn(r) == Some(fqn));
        let has_edge = |from: &str, to: &str| {
            records
                .iter()
                .any(|r| edge_endpoints(r) == Some((from, to)))
        };
        assert!(!has_node("solution.person.alice"), "person must be removed");
        assert!(!has_node("domain.service.a"), "service must be removed");
        assert!(
            !has_edge("solution.person.alice", "solution.component.portal"),
            "the incident Uses edge must be removed with the person"
        );
        assert!(
            !has_edge("domain.service.a", "domain.service.b"),
            "the incident Calls edge must be removed with the service"
        );
        assert!(has_node("solution.component.portal"));
        assert!(has_node("domain.service.b"));
        assert!(has_edge("foo/note-1", "solution.component.portal"));
    }

    /// [`pending_state_present`] walks exactly the durable node-table roster in
    /// its declared order, with the pending-removal ledger as its other input:
    /// a fake row source records every label the rule asks about, so a table
    /// added to (or dropped from) that roster fails this test loudly instead of
    /// silently escaping the predicate. The roster is written out here because
    /// `DURABLE_NODE_TABLES` is private to `db`.
    #[test]
    fn pending_state_rule_reads_the_durable_roster_and_the_ledger() {
        const ROSTER: [&str; 15] = [
            "Requirement",
            "Stakeholder",
            "User",
            "Note",
            "Constraint",
            "DomainGroup",
            "Entity",
            "Value",
            "Service",
            "System",
            "Container",
            "Component",
            "Person",
            "Actor",
            "Role",
        ];

        // All-clean rows + empty ledger: not pending, and the walk visits the
        // whole roster in declared order.
        let mut visited = Vec::new();
        assert!(!pending_state_present(
            |table| {
                visited.push(table.to_string());
                false
            },
            &[],
        ));
        assert_eq!(visited, ROSTER.map(String::from));

        // One dirty table + empty ledger: pending, and the walk stops at the
        // first dirty label.
        let mut visited = Vec::new();
        assert!(pending_state_present(
            |table| {
                visited.push(table.to_string());
                table == "Entity"
            },
            &[],
        ));
        assert_eq!(visited.len(), 7);
        assert_eq!(visited.last().map(String::as_str), Some("Entity"));

        // All-clean rows + one ledger identity: pending, because the ledger is
        // consulted before any table.
        let mut visited = Vec::new();
        assert!(pending_state_present(
            |table| {
                visited.push(table.to_string());
                false
            },
            &[PendingRemoval {
                fqn: "requirements.requirement.r".into(),
            }],
        ));
        assert!(
            visited.is_empty(),
            "the ledger alone is pending state, without a table probe"
        );
    }

    /// With every override absent, [`apply_db_overrides`] returns the base
    /// config untouched — including a non-default `read_only` and every other
    /// field the caller set. `SystemConfig` has no getters and no `PartialEq`,
    /// so the comparison is its derived `Debug` rendering (which prints each
    /// field, `read_only` and `max_db_size` among them).
    #[test]
    fn absent_overrides_return_the_base_config_unchanged() {
        let base = lbug::SystemConfig::default()
            .read_only(true)
            .max_db_size(1 << 30)
            .buffer_pool_size(64 << 20)
            .max_num_threads(3);
        let returned = apply_db_overrides(base.clone(), None, None, None).unwrap();
        assert_eq!(format!("{returned:?}"), format!("{base:?}"));
        assert!(format!("{returned:?}").contains("read_only: true"));
    }

    /// A `1 GiB` / `128 MiB` / `2`-thread override folds into the base config:
    /// the inputs arrive as values (`"1G"`, the pool byte count, the thread
    /// count), never through the environment.
    #[test]
    fn override_applies_max_size_pool_and_threads() {
        let base = lbug::SystemConfig::default().read_only(false);
        let returned =
            apply_db_overrides(base, Some("1G"), Some(128 * 1024 * 1024), Some(2)).unwrap();
        let expected = lbug::SystemConfig::default()
            .read_only(false)
            .max_db_size(1 << 30)
            .buffer_pool_size(128 << 20)
            .max_num_threads(2);
        assert_eq!(format!("{returned:?}"), format!("{expected:?}"));
        let debug = format!("{returned:?}");
        assert!(debug.contains("max_db_size: 1073741824"));
        assert!(debug.contains("buffer_pool_size: 134217728"));
        assert!(debug.contains("max_num_threads: 2"));
    }

    /// The caller's `read_only` flag survives the override fold in both
    /// directions, so a read-only fixture open stays read-only under the
    /// fixture-sized overrides.
    #[test]
    fn read_only_passes_through_both_values() {
        for read_only in [true, false] {
            let base = lbug::SystemConfig::default().read_only(read_only);
            let returned = apply_db_overrides(base, Some("8M"), Some(16 << 20), Some(1)).unwrap();
            let debug = format!("{returned:?}");
            assert!(
                debug.contains(&format!("read_only: {read_only}")),
                "read_only must survive the overrides: {debug}"
            );
        }
    }

    /// A `max_db_size` that is not a power of two (`12M`) and one below the
    /// 8 MiB floor (`4M`) are each refused with an error naming the input —
    /// never clamped or silently dropped.
    #[test]
    fn invalid_max_db_size_is_refused() {
        let base = lbug::SystemConfig::default();
        let not_power_of_two = apply_db_overrides(base.clone(), Some("12M"), None, None)
            .expect_err("12 MiB is not a power of two");
        assert!(
            not_power_of_two.to_string().contains("not a power of two"),
            "{not_power_of_two}"
        );
        let below_floor = apply_db_overrides(base, Some("4M"), None, None)
            .expect_err("4 MiB is below the 8 MiB floor");
        assert!(
            below_floor.to_string().contains("below the 8 MiB"),
            "{below_floor}"
        );
    }

    /// `--flag=value` is one token: the first `=` splits the name from the
    /// value, and nothing lands in `positional`.
    #[test]
    fn inline_flag_value_splits_into_flag_and_value() {
        let args = ["--flag=value".to_string()];
        let parsed = parse_args(&args);
        assert_eq!(parsed.get("flag"), Some("value".to_string()));
        assert_eq!(parsed.all("flag"), vec!["value".to_string()]);
        assert!(parsed.positional.is_empty(), "{:?}", parsed.positional);
    }

    /// The two-token `--flag value` form behaves exactly as before the inline
    /// split was added.
    #[test]
    fn two_token_flag_value_form_is_unchanged() {
        let args = ["--flag".to_string(), "value".to_string()];
        let parsed = parse_args(&args);
        assert_eq!(parsed.get("flag"), Some("value".to_string()));
        assert_eq!(parsed.all("flag"), vec!["value".to_string()]);
        assert!(parsed.positional.is_empty(), "{:?}", parsed.positional);
    }

    /// A bare `--flag` with no following token is a boolean: present, with an
    /// empty value list and no `get` value.
    #[test]
    fn bare_flag_stays_boolean_with_no_values() {
        let args = ["--flag".to_string()];
        let parsed = parse_args(&args);
        assert!(parsed.has("flag"));
        assert!(parsed.all("flag").is_empty());
        assert_eq!(parsed.get("flag"), None);
        assert!(parsed.positional.is_empty(), "{:?}", parsed.positional);
    }

    /// A following token that starts with `--` is another flag, never the
    /// first flag's value.
    #[test]
    fn value_starting_with_dashes_is_not_swallowed() {
        let args = ["--flag".to_string(), "--other".to_string()];
        let parsed = parse_args(&args);
        assert!(parsed.has("flag"));
        assert!(parsed.all("flag").is_empty());
        assert!(parsed.has("other"));
        assert!(parsed.all("other").is_empty());
        assert!(parsed.positional.is_empty(), "{:?}", parsed.positional);
    }

    /// The inline split takes the first `=` only (so `a=b` survives whole), an
    /// empty value is a value, and a positional containing `=` stays
    /// positional.
    #[test]
    fn inline_value_keeps_further_equals_and_empty_value() {
        let with_equals = parse_args(&["--flag=a=b".to_string()]);
        assert_eq!(with_equals.get("flag"), Some("a=b".to_string()));

        let empty = parse_args(&["--flag=".to_string()]);
        assert_eq!(empty.get("flag"), Some(String::new()));
        assert_eq!(empty.all("flag"), vec![String::new()]);

        let positional = parse_args(&["a=b".to_string()]);
        assert_eq!(positional.positional, vec!["a=b".to_string()]);
        assert!(!positional.has("a"));
    }

    /// [`node_merge`] maps each node-record family to its DB label and MERGE
    /// fields: durable authored nodes carry the serialized-properties column
    /// (`Some`), the planned/transient nodes have no such column (`None`), and
    /// an edge record is not a node (`None`).
    #[test]
    fn node_merge_maps_node_families_and_skips_edges() {
        let properties = NodeProperties::from([("owner".to_string(), "alice".to_string())]);
        let requirement = Record::Requirement {
            fqn: "requirements.requirement.r1".into(),
            id: "R1".into(),
            title: "Title".into(),
            body: "Body".into(),
            feature: "Core".into(),
            properties: properties.clone(),
        };
        let (label, fqn, fields, row_properties) = node_merge(&requirement).expect("node record");
        assert_eq!(label, "Requirement");
        assert_eq!(fqn, "requirements.requirement.r1");
        assert_eq!(
            fields,
            vec![
                ("id", "R1".to_string()),
                ("title", "Title".to_string()),
                ("body", "Body".to_string()),
                ("feature", "Core".to_string()),
            ]
        );
        assert_eq!(row_properties, Some(&properties));

        let group = Record::Group {
            fqn: "domain.group.core".into(),
            name: "core".into(),
            attribute: "core".into(),
            root: "root".into(),
            body: "Body".into(),
            properties: NodeProperties::default(),
        };
        let (label, fqn, fields, row_properties) = node_merge(&group).expect("node record");
        assert_eq!(label, "DomainGroup");
        assert_eq!(fqn, "domain.group.core");
        assert_eq!(
            fields,
            vec![
                ("name", "core".to_string()),
                ("attribute", "core".to_string()),
                ("root", "root".to_string()),
                ("body", "Body".to_string()),
            ]
        );
        assert!(row_properties.is_some());

        for (kind, expected_label) in [
            ("module", "Module"),
            ("file", "File"),
            ("struct", "Struct"),
            ("function", "Function"),
        ] {
            let planned = Record::PlannedNode {
                fqn: "rust.apg.foo".into(),
                kind: kind.into(),
                name: String::new(),
                parent: String::new(),
            };
            let (label, fqn, fields, row_properties) = node_merge(&planned).expect("node record");
            assert_eq!(label, expected_label);
            assert_eq!(fqn, "rust.apg.foo");
            assert_eq!(fields, vec![("status", "planned".to_string())]);
            assert_eq!(row_properties, None);
        }

        let feedback = Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "body".into(),
            status: "open".into(),
            disposition: String::new(),
        };
        let (label, fqn, fields, row_properties) = node_merge(&feedback).expect("node record");
        assert_eq!(label, "Feedback");
        assert_eq!(fqn, "foo/feedback-1");
        assert_eq!(
            fields,
            vec![
                ("body", "body".to_string()),
                ("status", "open".to_string()),
                ("disposition", String::new()),
            ]
        );
        assert_eq!(row_properties, None);

        let task = Record::Task {
            fqn: "foo/plan.phase-01.task-1".into(),
            title: "Task".into(),
            status: "planned".into(),
        };
        let (label, fqn, fields, row_properties) = node_merge(&task).expect("node record");
        assert_eq!(label, "Task");
        assert_eq!(fqn, "foo/plan.phase-01.task-1");
        assert_eq!(
            fields,
            vec![
                ("title", "Task".to_string()),
                ("status", "planned".to_string()),
            ]
        );
        assert_eq!(row_properties, None);

        let phase = Record::PlanPhase {
            fqn: "foo/plan.phase-01".into(),
            number: 1,
            title: "Phase".into(),
            deliverable: "Deliverable".into(),
            status: "pending".into(),
            completion: Some(true),
        };
        let (label, fqn, fields, row_properties) = node_merge(&phase).expect("node record");
        assert_eq!(label, "PlanPhase");
        assert_eq!(fqn, "foo/plan.phase-01");
        assert_eq!(
            fields,
            vec![
                ("number", "1".to_string()),
                ("title", "Phase".to_string()),
                ("deliverable", "Deliverable".to_string()),
                ("status", "pending".to_string()),
            ]
        );
        assert_eq!(row_properties, None);

        assert!(node_merge(&uses("a", "b")).is_none());
        assert!(
            node_merge(&Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            })
            .is_none()
        );
    }

    #[test]
    #[should_panic(expected = "planned_node kind must be module/file/struct/function")]
    fn node_merge_refuses_an_unknown_planned_kind() {
        let _ = node_merge(&Record::PlannedNode {
            fqn: "rust.apg.foo".into(),
            kind: "enum".into(),
            name: String::new(),
            parent: String::new(),
        });
    }

    /// [`node_fqn`] reads the FQN of node records and never an edge record.
    #[test]
    fn node_fqn_reads_node_records_and_never_edges() {
        assert_eq!(node_fqn(&note("foo/note-1", "body")), Some("foo/note-1"));
        assert_eq!(
            node_fqn(&Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "Task".into(),
                status: "planned".into(),
            }),
            Some("foo/plan.phase-01.task-1")
        );
        assert_eq!(
            node_fqn(&Record::PlannedNode {
                fqn: "rust.apg.foo".into(),
                kind: "function".into(),
                name: String::new(),
                parent: String::new(),
            }),
            Some("rust.apg.foo")
        );
        assert_eq!(node_fqn(&uses("a", "b")), None);
        assert_eq!(
            node_fqn(&Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            }),
            None
        );
    }

    /// [`edge_endpoints`] reads both endpoints of durable and transient task
    /// edge records and `None` from node records.
    #[test]
    fn edge_endpoints_reads_durable_and_task_edge_records_only() {
        assert_eq!(edge_endpoints(&uses("a", "b")), Some(("a", "b")));
        assert_eq!(
            edge_endpoints(&Record::Calls {
                from: "domain.service.a".into(),
                to: "domain.service.b".into(),
                properties: NodeProperties::default(),
            }),
            Some(("domain.service.a", "domain.service.b"))
        );
        assert_eq!(
            edge_endpoints(&Record::Details {
                from: "foo/note-1".into(),
                to: "rust.apg.foo".into(),
                properties: NodeProperties::default(),
            }),
            Some(("foo/note-1", "rust.apg.foo"))
        );
        assert_eq!(
            edge_endpoints(&Record::Gates {
                from: "foo/plan.phase-01".into(),
                to: "foo/plan.phase-02".into(),
            }),
            Some(("foo/plan.phase-01", "foo/plan.phase-02"))
        );
        assert_eq!(
            edge_endpoints(&Record::AssignedTo {
                from: "foo/plan.phase-01.task-1".into(),
                to: "agent.implementer".into(),
            }),
            Some(("foo/plan.phase-01.task-1", "agent.implementer"))
        );
        assert_eq!(
            edge_endpoints(&Record::FunctionRename {
                from: "foo/plan.phase-01.task-1".into(),
                to: "rust.apg.foo".into(),
            }),
            Some(("foo/plan.phase-01.task-1", "rust.apg.foo"))
        );
        assert_eq!(edge_endpoints(&note("foo/note-1", "body")), None);
        assert_eq!(
            edge_endpoints(&Record::PlannedNode {
                fqn: "rust.apg.foo".into(),
                kind: "function".into(),
                name: String::new(),
                parent: String::new(),
            }),
            None
        );
    }

    /// [`cycle_closing_path`]: a self-loop always closes, an edge whose target
    /// cannot reach the source is refused, and an existing `to → … → from`
    /// route is returned through the caller's edge selector alone.
    #[test]
    fn cycle_closing_path_finds_the_route_back_and_refuses_acyclic_edges() {
        fn gates(r: &Record) -> Option<(&str, &str)> {
            match r {
                Record::Gates { from, to } => Some((from, to)),
                _ => None,
            }
        }

        assert_eq!(
            cycle_closing_path(&[], "foo/plan.phase-01", "foo/plan.phase-01", gates),
            Some(vec!["foo/plan.phase-01".to_string()])
        );

        let acyclic = vec![Record::Gates {
            from: "a".into(),
            to: "b".into(),
        }];
        assert_eq!(cycle_closing_path(&acyclic, "a", "c", gates), None);

        // Records hold c → b → a (Gates) plus a non-Gates c → a; the selected
        // route decides the reported closing path.
        let chain = vec![
            Record::Gates {
                from: "c".into(),
                to: "b".into(),
            },
            Record::Gates {
                from: "b".into(),
                to: "a".into(),
            },
            uses("c", "a"),
        ];
        assert_eq!(
            cycle_closing_path(&chain, "a", "c", gates),
            Some(vec!["c".to_string(), "b".to_string(), "a".to_string()])
        );
        assert_eq!(
            cycle_closing_path(&chain, "a", "c", edge_endpoints),
            Some(vec!["c".to_string(), "a".to_string()])
        );
        assert_eq!(cycle_closing_path(&chain, "x", "c", gates), None);
    }

    /// [`transient_delta`] is the exact detach set: unchanged records detach
    /// nothing, added nodes/edges are merge-only, a changed node detaches its
    /// FQN, a vanished edge detaches its surviving source, and the emptied
    /// record set (`after = []`) detaches every prior node FQN.
    #[test]
    fn transient_delta_detaches_removed_changed_and_vanished_edge_sources() {
        let before = vec![
            note("foo/note-1", "first"),
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "Task".into(),
                status: "planned".into(),
            },
            Record::Details {
                from: "foo/note-1".into(),
                to: "rust.apg.foo".into(),
                properties: NodeProperties::default(),
            },
        ];
        let set = |fqns: &[&str]| -> BTreeSet<String> {
            fqns.iter().map(|fqn| (*fqn).to_string()).collect()
        };

        assert_eq!(transient_delta(&before, &before), set(&[]));
        assert_eq!(transient_delta(&[], &[]), set(&[]));

        // A new node is merge-only (no prior FQN to detach).
        let mut added = before.clone();
        added.push(note("foo/note-2", "second"));
        assert_eq!(transient_delta(&before, &added), set(&[]));

        // A changed node detaches its prior FQN so the re-merge restores it.
        let mut changed = before.clone();
        if let Record::Note { body, .. } = &mut changed[0] {
            *body = "first (edited)".into();
        }
        assert_eq!(transient_delta(&before, &changed), set(&["foo/note-1"]));

        // A vanished edge detaches its surviving source.
        let without_edge = before[..2].to_vec();
        assert_eq!(
            transient_delta(&before, &without_edge),
            set(&["foo/note-1"])
        );
        // A new edge is merge-only.
        assert_eq!(transient_delta(&without_edge, &before), set(&[]));

        // A removed node detaches its own FQN.
        let without_note = vec![before[1].clone()];
        assert_eq!(
            transient_delta(&before, &without_note),
            set(&["foo/note-1"])
        );

        // The empty-record-set decision (an emptied transient file): every
        // prior node FQN detaches, so no row the file contributed survives.
        assert_eq!(
            transient_delta(&before, &[]),
            set(&["foo/note-1", "foo/plan.phase-01.task-1"])
        );
    }

    /// [`next_free`] is one plus the highest numeric `/<kind>-<n>` suffix over
    /// node records; malformed suffixes and edge records are ignored, and the
    /// kind prefix selects its own sequence (`feedback` vs `note`).
    #[test]
    fn next_free_returns_one_plus_the_highest_matching_suffix() {
        assert_eq!(next_free(&[], "feedback"), 1);
        assert_eq!(next_free(&[], "note"), 1);

        let feedback = |fqn: &str| Record::Feedback {
            fqn: fqn.into(),
            body: String::new(),
            status: "open".into(),
            disposition: String::new(),
        };
        let records = vec![
            feedback("foo/feedback-1"),
            feedback("foo/feedback-7"),
            feedback("foo/feedback-bad"),
            note("foo/note-4", "body"),
            Record::Note {
                fqn: "foo/note-12".into(),
                body: "body".into(),
                kind: "background".into(),
                properties: NodeProperties::default(),
            },
            note("foo/note-x", "body"),
            uses("foo/feedback-5", "foo/note-9"),
        ];
        assert_eq!(next_free(&records, "feedback"), 8);
        assert_eq!(next_free(&records, "note"), 13);
    }

    /// [`assembled_records_union`]: a listed substitute contributes its
    /// substitute records in place of its on-disk contents, an unlisted
    /// substitute path is appended after the loop (the first write of an absent
    /// bucket projects its records), and no substitute concatenates the listed
    /// contents unchanged.
    #[test]
    fn assembled_records_union_substitutes_listed_and_appends_unlisted() {
        let on_disk = PathBuf::from("/repo/apg/.trans/plan/phase-1.jsonl");
        let mirror = PathBuf::from("/repo/apg/.trans/plans/demo.jsonl");
        let absent = PathBuf::from("/repo/apg/.trans/plan/tasks-1.jsonl");
        let listed = vec![
            (on_disk.clone(), vec![note("demo/note-1", "on disk")]),
            (mirror.clone(), vec![note("demo/note-2", "mirror")]),
        ];

        // A listed substitute replaces its own on-disk records in place.
        let substitute = [note("demo/note-9", "substitute")];
        assert_eq!(
            assembled_records_union(&listed, Some((on_disk.as_path(), &substitute))),
            vec![
                note("demo/note-9", "substitute"),
                note("demo/note-2", "mirror"),
            ]
        );

        // An unlisted substitute path is appended after the loop — the first
        // write of an absent bucket projects its records.
        let fresh = [note("demo/feedback-1", "first write")];
        assert_eq!(
            assembled_records_union(&listed, Some((absent.as_path(), &fresh))),
            vec![
                note("demo/note-1", "on disk"),
                note("demo/note-2", "mirror"),
                note("demo/feedback-1", "first write"),
            ]
        );

        // No substitute: the listed contents concatenate unchanged; an empty
        // listing with a substitute still projects the substitute.
        assert_eq!(
            assembled_records_union(&listed, None),
            vec![
                note("demo/note-1", "on disk"),
                note("demo/note-2", "mirror"),
            ]
        );
        assert_eq!(
            assembled_records_union(&[], Some((absent.as_path(), &fresh))),
            vec![note("demo/feedback-1", "first write")]
        );
    }

    /// [`split_code_universes`]: a row whose status is exactly `planned` lands
    /// in the planned set; every other status — including an empty one — lands
    /// in the scanned set. (The Pending/Real/Drift classification is the
    /// `classify_code_ref_three_ways` row in `src/layers/tests.rs` and the
    /// `mod int` split→classify row below.)
    #[test]
    fn split_code_universes_splits_planned_from_every_other_status() {
        let (scanned, planned) = split_code_universes([
            ("rust.apg.planned", "planned"),
            ("rust.apg.scanned", "src"),
            ("rust.apg.empty", ""),
            ("rust.apg.case", "PLANNED"),
            ("rust.apg.test", "test"),
        ]);
        assert_eq!(planned, BTreeSet::from(["rust.apg.planned".to_string()]));
        assert_eq!(
            scanned,
            BTreeSet::from([
                "rust.apg.scanned".to_string(),
                "rust.apg.empty".to_string(),
                "rust.apg.case".to_string(),
                "rust.apg.test".to_string(),
            ])
        );
        let (scanned, planned) = split_code_universes(Vec::<(String, String)>::new());
        assert!(scanned.is_empty());
        assert!(planned.is_empty());
    }

    /// [`transient_funnel_guard`]: the universal `_invariants.jsonl` ledger
    /// selects the universal project-context guard; a project mirror selects
    /// the named-project membership guard (an exact file-name match).
    #[test]
    fn transient_funnel_guard_selects_universal_ledger_or_named_project_membership() {
        assert_eq!(
            transient_funnel_guard(Path::new("/repo/apg/.trans/_invariants.jsonl"), "demo"),
            TransientFunnelGuard::ProjectContext
        );
        assert_eq!(
            transient_funnel_guard(Path::new("/repo/apg/.trans/plans/demo.jsonl"), "demo"),
            TransientFunnelGuard::ProjectMembership("demo".to_string())
        );
        assert_eq!(
            transient_funnel_guard(Path::new("/repo/apg/.trans/plan/phase-1.jsonl"), "other"),
            TransientFunnelGuard::ProjectMembership("other".to_string())
        );
        // A name merely containing the ledger's is still a project mirror.
        assert_eq!(
            transient_funnel_guard(Path::new("/repo/apg/.trans/x_invariants.jsonl"), "demo"),
            TransientFunnelGuard::ProjectMembership("demo".to_string())
        );
    }

    /// [`transient_funnel_gate`] ordering: the guard refusal precedes the
    /// database-presence and staleness checks; a missing database refuses
    /// naming `db.lbug` and the scan-first remedy; a stale snapshot refuses
    /// with the caller's message (naming `graph is stale`) before any JSONL
    /// write; a fresh snapshot proceeds.
    #[test]
    fn transient_funnel_gate_orders_guard_db_and_staleness_refusals() {
        let apg_root = Path::new("/repo/apg");
        let stale = "graph is stale — run `apg scan` before mutating";

        // Guard refusal wins over a missing DB and a stale snapshot.
        assert_eq!(
            transient_funnel_gate(
                apg_root,
                Some("outside the project context".into()),
                false,
                Some(stale.into()),
            ),
            TransientFunnelGate::Refuse("outside the project context".into())
        );

        // Missing DB wins over a stale snapshot and names db.lbug + the
        // scan-first remedy.
        assert_eq!(
            transient_funnel_gate(apg_root, None, false, Some(stale.into())),
            TransientFunnelGate::Refuse(
                "/repo/apg/.trans/db.lbug does not exist — run `apg scan` first".into()
            )
        );

        // A stale snapshot refuses with the caller's message; a fresh snapshot
        // proceeds.
        assert_eq!(
            transient_funnel_gate(apg_root, None, true, Some(stale.into())),
            TransientFunnelGate::Refuse(stale.into())
        );
        assert_eq!(
            transient_funnel_gate(apg_root, None, true, None),
            TransientFunnelGate::Proceed
        );
    }

    /// [`transient_write_action`]: an empty record set removes an existing
    /// file and is a no-op on an absent path (creating no parent directory); a
    /// non-empty set always writes atomically.
    #[test]
    fn transient_write_action_removes_existing_is_noop_when_absent_and_writes_nonempty() {
        let records = [note("demo/note-1", "body")];
        assert_eq!(
            transient_write_action(&[], true),
            TransientWriteAction::Remove
        );
        assert_eq!(
            transient_write_action(&[], false),
            TransientWriteAction::NoOp
        );
        assert_eq!(
            transient_write_action(&records, true),
            TransientWriteAction::AtomicWrite
        );
        assert_eq!(
            transient_write_action(&records, false),
            TransientWriteAction::AtomicWrite
        );
    }

    /// [`merge_skips_planned`]: only a `PlannedNode` record is considered, and
    /// it is skipped when one of the four Implementation labels holds a
    /// present non-`planned` row at its FQN (an absent status is realized); a
    /// planned-only FQN still merges.
    #[test]
    fn merge_skips_planned_only_when_an_implementation_row_is_realized() {
        struct Rows(Vec<(&'static str, &'static str, Option<&'static str>)>);
        // The closure's fake row source: does `label` hold a row at `fqn`
        // whose status is not `planned` (an absent status counts as realized)?
        let realized = |rows: &Rows, label: &str, fqn: &str| {
            rows.0
                .iter()
                .any(|(l, f, status)| *l == label && *f == fqn && *status != Some("planned"))
        };

        let planned = Record::PlannedNode {
            fqn: "rust.apg.foo".into(),
            kind: "function".into(),
            name: String::new(),
            parent: String::new(),
        };

        // Nothing realized: every Implementation label is probed and the
        // planned node still merges.
        let empty = Rows(Vec::new());
        let mut probed = Vec::new();
        assert!(!merge_skips_planned(&planned, |label, fqn| {
            probed.push((label.to_string(), fqn.to_string()));
            realized(&empty, label, fqn)
        }));
        assert_eq!(
            probed,
            vec![
                ("Module".to_string(), "rust.apg.foo".to_string()),
                ("File".to_string(), "rust.apg.foo".to_string()),
                ("Struct".to_string(), "rust.apg.foo".to_string()),
                ("Function".to_string(), "rust.apg.foo".to_string()),
            ]
        );

        // A planned row alone is not realized — the planned-only FQN merges.
        let planned_only = Rows(vec![("Function", "rust.apg.foo", Some("planned"))]);
        assert!(!merge_skips_planned(&planned, |label, fqn| {
            realized(&planned_only, label, fqn)
        }));

        // A present non-planned Implementation row (absent status, or a real
        // status) realizes the FQN: the planned record is skipped.
        for row in [
            ("Struct", "rust.apg.foo", None),
            ("Module", "rust.apg.foo", Some("src")),
        ] {
            let rows = Rows(vec![row]);
            assert!(merge_skips_planned(&planned, |label, fqn| {
                realized(&rows, label, fqn)
            }));
        }

        // A realized row at another FQN does not skip this one, and a
        // non-PlannedNode record never probes rows.
        let elsewhere = Rows(vec![("Function", "rust.apg.bar", Some("src"))]);
        assert!(!merge_skips_planned(&planned, |label, fqn| {
            realized(&elsewhere, label, fqn)
        }));
        let mut calls = 0;
        assert!(!merge_skips_planned(
            &note("rust.apg.foo", "body"),
            |_, _| {
                calls += 1;
                true
            }
        ));
        assert_eq!(calls, 0, "a non-PlannedNode record never probes rows");
    }

    /// [`delete_guard_applies`]: the four Implementation labels delete only a
    /// `planned` placeholder (so a realized code node and its incident edges
    /// survive a metadata delete); non-Implementation labels delete by FQN
    /// alone whatever their status; code-graph labels are untouched.
    #[test]
    fn delete_guard_applies_deletes_only_planned_implementation_and_non_code_labels() {
        for label in ["Module", "File", "Struct", "Function"] {
            assert!(
                delete_guard_applies(label, Some("planned")),
                "{label} planned"
            );
            assert!(!delete_guard_applies(label, None), "{label} realized");
            assert!(
                !delete_guard_applies(label, Some("src")),
                "{label} with a status"
            );
        }
        for label in [
            "Requirement",
            "DomainGroup",
            "Component",
            "Note",
            "PlanPhase",
            "Task",
            "Feedback",
        ] {
            assert!(delete_guard_applies(label, None), "{label}");
            assert!(
                delete_guard_applies(label, Some("planned")),
                "{label} planned"
            );
            assert!(delete_guard_applies(label, Some("done")), "{label} done");
        }
        for label in ["UnresolvedTarget", "Scan", "Language"] {
            assert!(!delete_guard_applies(label, None), "{label}");
            assert!(
                !delete_guard_applies(label, Some("planned")),
                "{label} planned"
            );
        }
    }

    /// The digest covers authored/transient node rows and the rows of edges
    /// those nodes author; it is order-independent and property-sensitive, and
    /// it ignores code rows/edges entirely.
    #[test]
    fn assembled_authored_identity_is_order_independent_property_sensitive_and_code_blind() {
        let note = |fqn: &str, body: &str| {
            (
                fqn.to_string(),
                Node {
                    kind: NodeKind::Note,
                    body: Some(body.to_string()),
                    ..Default::default()
                },
            )
        };
        let module = |fqn: &str| {
            (
                fqn.to_string(),
                Node {
                    kind: NodeKind::Module,
                    ..Default::default()
                },
            )
        };

        let (f1, n1) = note("requirements.note.n1", "one");
        let (f2, n2) = note("requirements.note.n2", "two");

        let mut a = Graph::default();
        a.nodes.insert(f1.clone(), n1.clone());
        a.nodes.insert(f2.clone(), n2.clone());
        a.details.insert((f1.clone(), f2.clone()));
        let digest = assembled_authored_identity(&a);

        // The same logical rows, inserted in the opposite order, hash the same:
        // the canonical form sorts before folding.
        let mut b = Graph::default();
        b.nodes.insert(f2.clone(), n2);
        b.nodes.insert(f1.clone(), n1);
        b.details.insert((f1.clone(), f2.clone()));
        assert_eq!(
            digest,
            assembled_authored_identity(&b),
            "insertion order must not change the digest"
        );

        // A body edit moves the digest: the seed DB does not carry this row
        // verbatim, so the splice is ineligible.
        b.nodes.get_mut("requirements.note.n1").unwrap().body = Some("changed".into());
        assert_ne!(
            digest,
            assembled_authored_identity(&b),
            "an authored property change must change the digest"
        );

        // Code nodes and code edges are invisible to the authored digest.
        let mut c = Graph::default();
        let (m, node_m) = module("rust.apg");
        let (f, node_f) = module("src/main.rs");
        c.nodes.insert(m.clone(), node_m);
        c.nodes.insert(f.clone(), node_f);
        c.contains.insert((m, f));
        assert_eq!(
            assembled_authored_identity(&Graph::default()),
            assembled_authored_identity(&c),
            "code rows must not affect the authored digest"
        );

        // An authored edge targeting a CODE FQN IS part of the digest.
        let mut d = Graph::default();
        let (n, node_n) = note("implementation.note.n1", "why");
        let (code, node_code) = module("rust.apg");
        d.nodes.insert(n.clone(), node_n);
        d.nodes.insert(code.clone(), node_code);
        let without = assembled_authored_identity(&d);
        d.details.insert((n, code));
        assert_ne!(
            without,
            assembled_authored_identity(&d),
            "a Details edge from an authored node must be in the digest"
        );
    }

    /// A raw authored edge whose `(table, from, to)` kind pair the DB schema
    /// does not declare — a legacy `Note`→`Note` `details`, the pair the
    /// write-time validator now refuses — is not representable in `db.lbug`:
    /// the loader (`load::tables::build_load_files`) writes only declared
    /// pairs, so the DB-side twin (`seed_authored_identity`) can never observe
    /// it. The graph-side canonical form must apply the SAME filter, or the two
    /// digests can never agree and `git::is_fresh` fails closed forever (the
    /// `project start` wedge this regresses).
    #[test]
    fn assembled_authored_identity_ignores_undeclared_pairs() {
        let note = |fqn: &str| {
            (
                fqn.to_string(),
                Node {
                    kind: NodeKind::Note,
                    ..Default::default()
                },
            )
        };
        let (a, na) = note("global.note.a");
        let (b, nb) = note("global.note.b");
        let mut g = Graph::default();
        g.nodes.insert(a.clone(), na);
        g.nodes.insert(b.clone(), nb);
        let without = assembled_authored_identity(&g);
        // Note→Note `details` is undeclared in the schema → DB-unrepresentable,
        // so it must not move the digest.
        g.details.insert((a.clone(), b));
        assert_eq!(
            without,
            assembled_authored_identity(&g),
            "an undeclared Note→Note details edge must not contribute to the digest"
        );
        // A DECLARED pair (Note→Module) still does.
        let (code, node_code) = (
            "rust.apg".to_string(),
            Node {
                kind: NodeKind::Module,
                ..Default::default()
            },
        );
        g.nodes.insert(code.clone(), node_code);
        let with_declared_target = assembled_authored_identity(&g);
        g.details.insert((a, code));
        assert_ne!(
            with_declared_target,
            assembled_authored_identity(&g),
            "a declared Note→Module details edge must contribute to the digest"
        );
    }

    /// The seed guard's content-key
    /// equivalence (`seed_key_matches`) is the same rule `seed_checked`
    /// applies — equal keys both present is the ONLY eligible combination.
    #[test]
    fn stale_seed_content_key_equivalence_is_wired() {
        assert!(seed_key_matches(Some("k1"), Some("k1")));
        // A missing key on EITHER side is never equivalent.
        assert!(!seed_key_matches(None, Some("k1")));
        assert!(!seed_key_matches(Some("k1"), None));
        assert!(!seed_key_matches(None, None));
        // A drift is ineligible.
        assert!(!seed_key_matches(Some("k1"), Some("k2")));
    }

    /// Every `SeedFallback` variant describes itself for the scan log (the
    /// dispatch seam's one-line message), each naming the full-load outcome.
    #[test]
    fn every_seed_fallback_variant_describes_itself() {
        let cases = [
            (
                SeedFallback::MissingPrevious,
                "no previous db.lbug to seed from",
            ),
            (SeedFallback::Unreadable("corrupt".into()), "corrupt"),
            (
                SeedFallback::IncompatibleSchema("missing tables: X".into()),
                "missing tables: X",
            ),
            (
                SeedFallback::StaleSeed {
                    seed: "seed-key".into(),
                    recorded: "rec-key".into(),
                },
                "seed-key",
            ),
            (
                SeedFallback::UnrepresentedAuthored {
                    assembled: "assembled-key".into(),
                    seed: "seed-key".into(),
                },
                "assembled-key",
            ),
            (
                SeedFallback::SeededCopyUnreadable("bad copy".into()),
                "bad copy",
            ),
        ];
        for (fallback, needle) in &cases {
            let described = fallback.describe();
            assert!(
                described.contains(needle),
                "{fallback:?} describe() must carry {needle:?}: {described}"
            );
        }
        // The stale-seed line names BOTH keys so the log attributes the drift.
        let stale = SeedFallback::StaleSeed {
            seed: "seed-key".into(),
            recorded: "rec-key".into(),
        }
        .describe();
        assert!(
            stale.contains("seed-key") && stale.contains("rec-key"),
            "{stale}"
        );
        // The unrepresented-authored line names BOTH authored/transient
        // digests so the log attributes the divergence, names the full-load
        // outcome, and is distinct from the content-key drift `StaleSeed`
        // reports (which names neither of these keys).
        let unrepresented = SeedFallback::UnrepresentedAuthored {
            assembled: "assembled-key".into(),
            seed: "seed-key".into(),
        }
        .describe();
        assert!(
            unrepresented.contains("assembled-key") && unrepresented.contains("seed-key"),
            "{unrepresented}"
        );
        assert!(unrepresented.contains("full load"), "{unrepresented}");
    }

    /// An errored build is reported to its caller but never cached: the cell
    /// stays unset, so the next call re-invokes the builder and re-reports.
    #[test]
    fn an_errored_schema_build_is_not_cached() {
        let cell = OnceLock::new();
        let builds = Cell::new(0usize);
        let first = cached_fingerprint(&cell, || {
            builds.set(builds.get() + 1);
            Err(anyhow::anyhow!("schema build failed"))
        });
        assert!(first.is_err(), "the first call reports the builder's error");
        assert!(
            cell.get().is_none(),
            "an errored build leaves the cell unset"
        );

        let second = cached_fingerprint(&cell, || {
            builds.set(builds.get() + 1);
            Err(anyhow::anyhow!("schema build failed again"))
        });
        assert!(
            second.is_err(),
            "the second call reports again, not a cached value"
        );
        assert!(
            second.unwrap_err().to_string().contains("again"),
            "the re-run error is the second build's, not a cached one"
        );
        assert_eq!(builds.get(), 2, "every call re-invokes the builder");
        assert!(
            cell.get().is_none(),
            "the cell stays unset after a second failure"
        );
    }
}

mod int {
    use super::*;

    use std::cell::Cell;
    use std::path::Path;
    use std::sync::OnceLock;

    use crate::artifacts::merge::node_merge;
    use crate::artifacts::probe::cached_fingerprint;
    use crate::layers::{CodeRefStatus, NodeProperties, classify_code_ref};

    /// [`node_label_fqn`] is [`node_merge`]'s `(label, fqn)` projection for
    /// every node record and `None` for every edge record — the two units stay
    /// wired to the same mapping.
    #[test]
    fn node_label_fqn_agrees_with_node_merge_for_every_record() {
        let records = vec![
            note("foo/note-1", "body"),
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "body".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "Phase".into(),
                deliverable: String::new(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "foo/plan.phase-01.task-1".into(),
                title: "Task".into(),
                status: "planned".into(),
            },
            Record::Requirement {
                fqn: "requirements.requirement.r1".into(),
                id: "R1".into(),
                title: "Title".into(),
                body: String::new(),
                feature: String::new(),
                properties: NodeProperties::default(),
            },
            Record::PlannedNode {
                fqn: "rust.apg.foo".into(),
                kind: "struct".into(),
                name: String::new(),
                parent: String::new(),
            },
            Record::Group {
                fqn: "domain.group.core".into(),
                name: "core".into(),
                attribute: "core".into(),
                root: String::new(),
                body: String::new(),
                properties: NodeProperties::default(),
            },
            uses("solution.person.alice", "solution.component.portal"),
            Record::Details {
                from: "foo/note-1".into(),
                to: "rust.apg.foo".into(),
                properties: NodeProperties::default(),
            },
        ];
        for record in &records {
            assert_eq!(
                node_label_fqn(record),
                node_merge(record).map(|(label, fqn, _, _)| (label, fqn)),
                "{record:?}"
            );
        }
    }

    /// [`split_code_universes`] wired to [`classify_code_ref`]: a planned
    /// status row lands in the planned set and classifies Pending, a scanned
    /// row classifies Real, and an FQN in neither universe classifies Drift.
    #[test]
    fn split_code_universes_feeds_classify_code_ref_as_pending_real_and_drift() {
        let (scanned, planned) = split_code_universes([
            ("rust.apg.planned", "planned"),
            ("rust.apg.real", ""),
            ("rust.apg.tested", "test"),
        ]);
        assert_eq!(
            classify_code_ref("rust.apg.planned", &scanned, &planned),
            CodeRefStatus::Pending
        );
        assert_eq!(
            classify_code_ref("rust.apg.real", &scanned, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("rust.apg.tested", &scanned, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("rust.apg.neither", &scanned, &planned),
            CodeRefStatus::Drift
        );
    }

    /// [`transient_funnel_guard`] wired to [`transient_funnel_gate`]: the
    /// universal ledger path selects the project-context guard whose refusal
    /// precedes the missing-database and stale-snapshot refusals, while a
    /// project mirror selects the membership guard for its named project and a
    /// matching, fresh, present-database context proceeds.
    #[test]
    fn transient_funnel_guard_feeds_the_gate_before_db_and_stale_checks() {
        let apg_root = Path::new("/repo/apg");
        // The fake guard outcome keyed on the selected guard: the universal
        // ledger refuses off-project; a project mirror refuses a name mismatch.
        let guard_refusal = |guard: &TransientFunnelGuard| match guard {
            TransientFunnelGuard::ProjectContext => {
                Some("not inside a project worktree".to_string())
            }
            TransientFunnelGuard::ProjectMembership(project) if project != "demo" => Some(format!(
                "path does not belong to project demo (got {project})"
            )),
            TransientFunnelGuard::ProjectMembership(_) => None,
        };

        let ledger_guard =
            transient_funnel_guard(Path::new("/repo/apg/.trans/_invariants.jsonl"), "demo");
        assert_eq!(ledger_guard, TransientFunnelGuard::ProjectContext);
        assert_eq!(
            transient_funnel_gate(
                apg_root,
                guard_refusal(&ledger_guard),
                false,
                Some("graph is stale — run `apg scan` before mutating".into()),
            ),
            TransientFunnelGate::Refuse("not inside a project worktree".into())
        );

        let mirror_guard =
            transient_funnel_guard(Path::new("/repo/apg/.trans/plans/demo.jsonl"), "demo");
        assert_eq!(
            mirror_guard,
            TransientFunnelGuard::ProjectMembership("demo".to_string())
        );
        assert_eq!(guard_refusal(&mirror_guard), None);
        assert_eq!(
            transient_funnel_gate(apg_root, guard_refusal(&mirror_guard), true, None),
            TransientFunnelGate::Proceed
        );

        let other_guard =
            transient_funnel_guard(Path::new("/repo/apg/.trans/plans/other.jsonl"), "other");
        assert_eq!(
            guard_refusal(&other_guard),
            Some("path does not belong to project demo (got other)".to_string())
        );
    }

    /// `cached_fingerprint` against a test-local `OnceLock` returns the same
    /// fingerprint a fresh in-memory `create_schema`/`extract_schema` derives,
    /// and a populated cell serves every later call without rebuilding.
    #[test]
    fn cached_fingerprint_equals_a_fresh_in_memory_schema() {
        let fresh = fresh_schema_fingerprint().expect("fresh in-memory schema fingerprint");

        let cell = OnceLock::new();
        let builds = Cell::new(0usize);
        let cached = cached_fingerprint(&cell, || {
            builds.set(builds.get() + 1);
            fresh_schema_fingerprint()
        })
        .expect("cached schema fingerprint");
        assert_eq!(
            cached, fresh,
            "the cached fingerprint must equal a fresh one"
        );
        assert!(
            cell.get().is_some(),
            "a successful build populates the cell"
        );

        // A second call must serve the cell, not run the builder.
        let again = cached_fingerprint(&cell, || {
            builds.set(builds.get() + 1);
            Ok(SchemaFingerprint::new())
        })
        .expect("cached schema fingerprint");
        assert_eq!(
            again, fresh,
            "a populated cell serves the cached fingerprint"
        );
        assert_eq!(builds.get(), 1, "only the first call builds");
    }
}
