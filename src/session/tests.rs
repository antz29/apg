//! Unit and integration tests for the session module.

use super::*;

/// Pure-in-memory tests for the session wire codecs and the socket's
/// project-id hash.
mod unit {
    use super::*;

    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    use crate::layers::{Layer, node_file_path};
    use crate::testutil::node;

    #[test]
    fn request_round_trips_with_one_trailing_newline() {
        let request = protocol::Request {
            operation: "node_add".to_string(),
            args: json!({"layer": "requirements", "name": "demo"}),
            caller: json!({"session": "s1"}),
            durable: true,
        };
        let line = protocol::encode_request(&request).unwrap();
        assert!(line.ends_with('\n'), "{line:?}");
        assert_eq!(line.matches('\n').count(), 1, "{line:?}");
        assert_eq!(protocol::decode_request(&line).unwrap(), request);
        assert_eq!(
            protocol::decode_request(line.trim_end_matches('\n')).unwrap(),
            request
        );
    }

    #[test]
    fn request_decode_defaults_args_caller_and_durable() {
        let request = protocol::decode_request(r#"{"operation":"query"}"#).unwrap();
        assert_eq!(request.operation, "query");
        assert_eq!(request.args, serde_json::Value::Null);
        assert_eq!(request.caller, serde_json::Value::Null);
        assert!(!request.durable);
    }

    #[test]
    fn request_encode_writes_null_args_caller_and_durable_flag() {
        let request = protocol::Request {
            operation: "query".to_string(),
            args: serde_json::Value::Null,
            caller: serde_json::Value::Null,
            durable: false,
        };
        assert_eq!(
            protocol::encode_request(&request).unwrap(),
            "{\"operation\":\"query\",\"args\":null,\"caller\":null,\"durable\":false}\n"
        );
    }

    #[test]
    fn request_durable_flag_decodes_on_read_and_write_operations() {
        for operation in ["query", "node_add", "edge_rm"] {
            let line = format!(r#"{{"operation":"{operation}","durable":true}}"#);
            let request = protocol::decode_request(&line).unwrap();
            assert_eq!(request.operation, operation);
            assert!(request.durable, "{operation} must keep durable=true");
        }
        let request = protocol::decode_request(r#"{"operation":"query","durable":false}"#).unwrap();
        assert!(!request.durable);
    }

    #[test]
    fn request_decode_refuses_malformed_or_operationless_lines() {
        for line in ["", "not json", "{}", r#"{"operation":7}"#] {
            assert!(protocol::decode_request(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn response_round_trips_success_error_and_streamed_rows() {
        let cases = [
            protocol::Response {
                status: "ok".to_string(),
                result: Some(json!({"count": 2})),
                error: None,
                rows: Vec::new(),
                columns: Vec::new(),
            },
            protocol::Response {
                status: "error".to_string(),
                result: None,
                error: Some("boom".to_string()),
                rows: Vec::new(),
                columns: Vec::new(),
            },
            protocol::Response {
                status: "rows".to_string(),
                result: None,
                error: None,
                rows: vec![json!({"a": 1}), json!({"a": 2})],
                columns: Vec::new(),
            },
        ];
        for response in cases {
            let line = protocol::encode_response(&response).unwrap();
            assert!(line.ends_with('\n'), "{line:?}");
            assert_eq!(line.matches('\n').count(), 1, "{line:?}");
            assert_eq!(protocol::decode_response(&line).unwrap(), response);
        }
    }

    #[test]
    fn response_encode_omits_absent_optional_fields() {
        let response = protocol::Response {
            status: "ok".to_string(),
            result: None,
            error: None,
            rows: Vec::new(),
            columns: Vec::new(),
        };
        assert_eq!(
            protocol::encode_response(&response).unwrap(),
            "{\"status\":\"ok\"}\n"
        );
    }

    #[test]
    fn response_decode_defaults_absent_optional_fields() {
        let response = protocol::decode_response(r#"{"status":"ok"}"#).unwrap();
        assert_eq!(response.status, "ok");
        assert_eq!(response.result, None);
        assert_eq!(response.error, None);
        assert!(response.rows.is_empty());
    }

    #[test]
    fn response_decode_refuses_malformed_or_statusless_lines() {
        for line in ["", "not json", "{}", r#"{"status":7}"#] {
            assert!(protocol::decode_response(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn response_columns_round_trip_in_order() {
        let cases = [
            protocol::Response {
                status: "rows".to_string(),
                result: None,
                error: None,
                rows: vec![json!({"n.fqn": "rust.apg", "count": 1})],
                columns: vec!["n.fqn".to_string(), "count".to_string()],
            },
            protocol::Response {
                status: "ok".to_string(),
                result: Some(json!({"count": 0})),
                error: None,
                rows: Vec::new(),
                columns: vec!["n.fqn".to_string(), "count".to_string()],
            },
        ];
        for response in cases {
            let line = protocol::encode_response(&response).unwrap();
            let decoded = protocol::decode_response(&line).unwrap();
            assert_eq!(decoded, response);
            assert_eq!(decoded.columns, vec!["n.fqn", "count"]);
        }
    }

    #[test]
    fn response_encode_omits_empty_columns() {
        let response = protocol::Response {
            status: "rows".to_string(),
            result: None,
            error: None,
            rows: vec![json!({"a": 1})],
            columns: Vec::new(),
        };
        let line = protocol::encode_response(&response).unwrap();
        assert!(!line.contains("\"columns\""), "{line:?}");
        assert!(protocol::decode_response(&line).unwrap().columns.is_empty());
    }

    #[test]
    fn response_decode_defaults_absent_columns() {
        let response =
            protocol::decode_response(r#"{"status":"ok","result":{"count":0}}"#).unwrap();
        assert_eq!(response.status, "ok");
        assert!(response.columns.is_empty());
    }

    #[test]
    fn splice_delta_wire_into_graph_round_trips_every_carried_node_and_edge() {
        use crate::graph::{Graph, Location, Node, NodeKind};
        use crate::layers::NodeProperties;
        use std::collections::HashMap;

        let mut graph = Graph::default();
        graph.nodes.insert(
            "src/lib.rs".to_string(),
            Node {
                kind: NodeKind::File,
                location: Some(Location {
                    path: PathBuf::from("src/lib.rs"),
                    start: 0,
                    end: 0,
                    start_line: 1,
                    end_line: 20,
                }),
                code_type: "src".to_string(),
                ..Node::default()
            },
        );
        graph.nodes.insert(
            "rust.apg.src.lib.run".to_string(),
            Node {
                kind: NodeKind::Function,
                location: Some(Location {
                    path: PathBuf::from("src/lib.rs"),
                    start: 10,
                    end: 99,
                    start_line: 3,
                    end_line: 9,
                }),
                params: vec!["value".to_string()],
                code_type: "src".to_string(),
                ..Node::default()
            },
        );
        graph.nodes.insert(
            "rust.apg".to_string(),
            Node {
                kind: NodeKind::Module,
                ..Node::default()
            },
        );
        graph.nodes.insert(
            "fmt.Errorf".to_string(),
            Node {
                kind: NodeKind::UnresolvedTarget,
                category: Some("stdlib".to_string()),
                ..Node::default()
            },
        );
        graph.nodes.insert(
            "scan/HEAD".to_string(),
            Node {
                kind: NodeKind::Scan,
                git_sha: Some("abc123".to_string()),
                git_clean: Some(true),
                content_key: Some("key".to_string()),
                scanned_at: Some("2026-12-22T00:00:00Z".to_string()),
                ..Node::default()
            },
        );
        graph.nodes.insert(
            "requirements.requirement.demo".to_string(),
            Node {
                kind: NodeKind::Requirement,
                body: Some("Demo.".to_string()),
                properties: NodeProperties::from([("kind".to_string(), "feature".to_string())]),
                ..Node::default()
            },
        );
        graph
            .contains
            .insert(("rust.apg".to_string(), "src/lib.rs".to_string()));
        graph.calls.insert((
            "rust.apg.src.lib.run".to_string(),
            "rust.apg.src.lib.help".to_string(),
        ));
        graph.uses.insert((
            "rust.apg.src.lib.run".to_string(),
            "rust.apg.src.lib.Helper".to_string(),
        ));
        graph.unresolved_calls.insert((
            "rust.apg.src.lib.run".to_string(),
            "fmt.Errorf".to_string(),
            "func() error".to_string(),
        ));
        graph.unresolved_uses.insert((
            "rust.apg.src.lib.run".to_string(),
            "fmt.Stringer".to_string(),
        ));
        let uses_props = NodeProperties::from([("kind".to_string(), "copy".to_string())]);
        graph.edge_properties.insert(
            (
                "uses",
                "rust.apg.src.lib.run".to_string(),
                "rust.apg.src.lib.Helper".to_string(),
            ),
            uses_props.clone(),
        );
        graph.edge_properties.insert(
            (
                "driven-by",
                "domain.service.demo".to_string(),
                "requirements.requirement.demo".to_string(),
            ),
            NodeProperties::new(),
        );

        let wire = protocol::SpliceDeltaWire {
            nodes: graph
                .nodes
                .iter()
                .map(|(fqn, node)| (fqn.clone(), serde_json::to_value(node).unwrap()))
                .collect(),
            contains: graph.contains.clone(),
            calls: graph.calls.clone(),
            uses: graph.uses.clone(),
            unresolved_calls: graph.unresolved_calls.clone(),
            unresolved_uses: graph.unresolved_uses.clone(),
            uses_properties: vec![(
                "rust.apg.src.lib.run".to_string(),
                "rust.apg.src.lib.Helper".to_string(),
                uses_props.clone(),
            )],
            targets: BTreeSet::from(["src/lib.rs".to_string()]),
            removed_fqns: BTreeSet::from(["rust.apg.src.lib.gone".to_string()]),
            git_sha: Some("abc123".to_string()),
            git_clean: Some(true),
            content_key: Some("key".to_string()),
            scanned_at: "2026-12-22T00:00:00Z".to_string(),
            newly_real: BTreeSet::from(["rust.apg.src.lib.run".to_string()]),
            expected_content_key: Some("prev-key".to_string()),
            assembled_authored: "digest".to_string(),
        };

        let rebuilt = wire.into_graph();
        assert_eq!(rebuilt.nodes.len(), graph.nodes.len());
        for (fqn, expected) in &graph.nodes {
            let actual = rebuilt.nodes.get(fqn).expect(fqn);
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "{fqn}"
            );
        }
        assert!(
            rebuilt.nodes["rust.apg.src.lib.run"].params.is_empty(),
            "skipped params are not carried"
        );
        assert_eq!(rebuilt.contains, graph.contains);
        assert_eq!(rebuilt.calls, graph.calls);
        assert_eq!(rebuilt.uses, graph.uses);
        assert_eq!(rebuilt.unresolved_calls, graph.unresolved_calls);
        assert_eq!(rebuilt.unresolved_uses, graph.unresolved_uses);
        assert_eq!(
            rebuilt.edge_properties,
            HashMap::from([(
                (
                    "uses",
                    "rust.apg.src.lib.run".to_string(),
                    "rust.apg.src.lib.Helper".to_string()
                ),
                uses_props,
            )])
        );
    }

    #[test]
    fn splice_delta_wire_serializes_its_named_fields_and_round_trips() {
        use crate::layers::NodeProperties;
        use std::collections::{HashMap, HashSet};

        let wire = protocol::SpliceDeltaWire {
            nodes: HashMap::from([(
                "rust.apg".to_string(),
                json!({"kind": "module", "code_type": ""}),
            )]),
            contains: HashSet::from([("a".to_string(), "b".to_string())]),
            calls: HashSet::from([("f".to_string(), "g".to_string())]),
            uses: HashSet::from([("f".to_string(), "S".to_string())]),
            unresolved_calls: HashSet::from([(
                "f".to_string(),
                "fmt.Errorf".to_string(),
                "func() error".to_string(),
            )]),
            unresolved_uses: HashSet::from([("f".to_string(), "fmt.Stringer".to_string())]),
            uses_properties: vec![(
                "f".to_string(),
                "S".to_string(),
                NodeProperties::from([("kind".to_string(), "copy".to_string())]),
            )],
            targets: BTreeSet::from(["src/lib.rs".to_string()]),
            removed_fqns: BTreeSet::from(["rust.apg.old".to_string()]),
            git_sha: Some("abc".to_string()),
            git_clean: Some(false),
            content_key: Some("key".to_string()),
            scanned_at: "now".to_string(),
            newly_real: BTreeSet::from(["rust.apg.new".to_string()]),
            expected_content_key: Some("prev".to_string()),
            assembled_authored: "digest".to_string(),
        };
        let value = serde_json::to_value(&wire).unwrap();
        for field in [
            "nodes",
            "contains",
            "calls",
            "uses",
            "unresolved_calls",
            "unresolved_uses",
            "uses_properties",
            "targets",
            "removed_fqns",
            "git_sha",
            "git_clean",
            "content_key",
            "scanned_at",
            "newly_real",
            "expected_content_key",
            "assembled_authored",
        ] {
            assert!(value.get(field).is_some(), "missing wire field `{field}`");
        }
        let line = serde_json::to_string(&wire).unwrap();
        assert_eq!(
            serde_json::from_str::<protocol::SpliceDeltaWire>(&line).unwrap(),
            wire
        );
    }

    #[test]
    fn project_hash_is_fnv1a_64_lowercase_hex() {
        assert_eq!(socket::project_hash(""), "cbf29ce484222325");
        assert_eq!(socket::project_hash("a"), "af63dc4c8601ec8c");
        assert_eq!(socket::project_hash("foobar"), "85944171f73967e8");
        for project_id in [
            "",
            "main",
            "restore-required-worktree-session",
            "A",
            "project-1",
        ] {
            let hash = socket::project_hash(project_id);
            assert_eq!(hash.len(), 16, "{project_id}: {hash}");
            assert!(
                hash.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{project_id}: {hash}"
            );
            assert_eq!(hash, socket::project_hash(project_id));
        }
    }

    #[test]
    fn project_hash_distinguishes_ids_by_case_and_content() {
        assert_ne!(socket::project_hash("main"), socket::project_hash("MAIN"));
        assert_ne!(socket::project_hash("main"), socket::project_hash("main2"));
        assert_ne!(socket::project_hash("a"), socket::project_hash("b"));
    }

    #[test]
    fn lifecycle_state_transitions_through_the_full_cycle() {
        use super::server::LifecycleState;

        let cycle = [
            (LifecycleState::Starting, LifecycleState::Active),
            (LifecycleState::Active, LifecycleState::Closing),
            (LifecycleState::Closing, LifecycleState::Closed),
            (LifecycleState::Closed, LifecycleState::Starting),
        ];
        for (from, to) in cycle {
            assert_eq!(from.transition(to).unwrap(), to, "{from:?} -> {to:?}");
        }
    }

    #[test]
    fn lifecycle_state_refuses_every_other_transition() {
        use super::server::LifecycleState;

        let states = [
            LifecycleState::Starting,
            LifecycleState::Active,
            LifecycleState::Closing,
            LifecycleState::Closed,
        ];
        for from in states {
            for to in states {
                let allowed = matches!(
                    (from, to),
                    (LifecycleState::Starting, LifecycleState::Active)
                        | (LifecycleState::Active, LifecycleState::Closing)
                        | (LifecycleState::Closing, LifecycleState::Closed)
                        | (LifecycleState::Closed, LifecycleState::Starting)
                );
                let result = from.transition(to);
                if allowed {
                    assert_eq!(result.unwrap(), to, "{from:?} -> {to:?}");
                } else {
                    let err = result.unwrap_err().to_string();
                    assert!(
                        err.contains(&format!("{from:?} -> {to:?}")),
                        "{from:?} -> {to:?}: {err}"
                    );
                }
            }
        }
    }

    #[test]
    fn next_idle_deadline_resets_the_deadline_on_a_received_request() {
        use super::server::next_idle_deadline;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let base = Instant::now();
        let idle_timeout = Duration::from_secs(30);
        let stale_deadline = base + Duration::from_secs(5);
        let now = base + Duration::from_secs(10);

        let (deadline, wait) = next_idle_deadline(
            stale_deadline,
            idle_timeout,
            now,
            Ok::<(), mpsc::RecvTimeoutError>(()),
        )
        .unwrap();

        assert_eq!(deadline, now + idle_timeout);
        assert_eq!(wait, idle_timeout);
    }

    #[test]
    fn next_idle_deadline_stops_on_wait_timeout() {
        use super::server::next_idle_deadline;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let base = Instant::now();
        let result = next_idle_deadline(
            base + Duration::from_secs(30),
            Duration::from_secs(30),
            base,
            Err(mpsc::RecvTimeoutError::Timeout),
        );

        assert_eq!(result, None);
    }

    #[test]
    fn next_idle_deadline_stops_on_disconnected_queue() {
        use super::server::next_idle_deadline;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let base = Instant::now();
        let result = next_idle_deadline(
            base + Duration::from_secs(30),
            Duration::from_secs(30),
            base,
            Err(mpsc::RecvTimeoutError::Disconnected),
        );

        assert_eq!(result, None);
    }

    #[test]
    fn next_idle_deadline_wait_is_the_remaining_time_from_now() {
        use super::server::next_idle_deadline;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let base = Instant::now();
        let idle_timeout = Duration::from_secs(45);
        let now = base + Duration::from_secs(7);

        let (deadline, wait) = next_idle_deadline(
            base,
            idle_timeout,
            now,
            Ok::<(), mpsc::RecvTimeoutError>(()),
        )
        .unwrap();
        assert_eq!(wait, deadline.saturating_duration_since(now));

        let zero_now = base + Duration::from_secs(90);
        let (deadline, wait) = next_idle_deadline(
            base,
            Duration::ZERO,
            zero_now,
            Ok::<(), mpsc::RecvTimeoutError>(()),
        )
        .unwrap();
        assert_eq!(deadline, zero_now);
        assert_eq!(wait, Duration::ZERO);
    }

    #[test]
    fn apply_write_over_assembles_and_applies_through_injected_hooks() {
        let apg_root = Path::new("/repo");
        let disk = vec![
            node("requirements", "stakeholder", "existing"),
            node("requirements", "stakeholder", "doomed"),
        ];
        let writes = vec![node("requirements", "stakeholder", "added")];
        let deletes = vec![node_file_path(
            apg_root,
            Layer::Requirements,
            "stakeholder",
            "doomed",
        )];
        let scanned = BTreeSet::new();
        let planned = BTreeSet::new();
        let order = RefCell::new(Vec::<&'static str>::new());
        let applied: RefCell<Option<(BTreeSet<String>, Vec<crate::schema::Record>)>> =
            RefCell::new(None);

        let apply = |delete_fqns: &BTreeSet<String>,
                     records: &[crate::schema::Record]|
         -> anyhow::Result<()> {
            order.borrow_mut().push("apply");
            *applied.borrow_mut() = Some((delete_fqns.clone(), records.to_vec()));
            Ok(())
        };
        let pending = durable::apply_write_over(
            apg_root,
            &disk,
            &writes,
            &deletes,
            &[],
            &scanned,
            &planned,
            |records: &mut Vec<crate::schema::Record>| {
                order.borrow_mut().push("transient");
                records.push(crate::schema::Record::Module {
                    fqn: "transient".to_string(),
                });
                Ok(())
            },
            &apply,
            |path| path.to_path_buf(),
        )
        .unwrap();

        assert_eq!(*order.borrow(), ["transient", "apply"]);
        let (delete_fqns, records) = applied
            .borrow()
            .clone()
            .expect("apply hook must be called once");
        assert_eq!(
            delete_fqns,
            BTreeSet::from([
                "requirements.stakeholder.added".to_string(),
                "requirements.stakeholder.doomed".to_string(),
            ])
        );
        assert_eq!(records.len(), 3, "{records:?}");
        let names: Vec<(&str, &str)> = records
            .iter()
            .filter_map(|r| match r {
                crate::schema::Record::Stakeholder { name, body, .. } => {
                    Some((name.as_str(), body.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(names, [("added", ""), ("existing", "")], "{records:?}");
        assert!(matches!(
            records.last(),
            Some(crate::schema::Record::Module { fqn }) if fqn.as_str() == "transient"
        ));
        assert_eq!(pending.apg_root, PathBuf::from("/repo"));
        assert_eq!(pending.writes, writes);
        assert_eq!(pending.deletes, deletes);
    }

    #[test]
    fn apply_write_over_refuses_invalid_change_before_any_apply() {
        let apg_root = Path::new("/repo");
        let writes = vec![node("requirements", "stakeholder", "Bad_Name")];
        let scanned = BTreeSet::new();
        let planned = BTreeSet::new();
        let hooked = RefCell::new(Vec::<&'static str>::new());

        let apply = |_delete_fqns: &BTreeSet<String>,
                     _records: &[crate::schema::Record]|
         -> anyhow::Result<()> {
            hooked.borrow_mut().push("apply");
            Ok(())
        };
        let result = durable::apply_write_over(
            apg_root,
            &[],
            &writes,
            &[],
            &[],
            &scanned,
            &planned,
            |_records: &mut Vec<crate::schema::Record>| {
                hooked.borrow_mut().push("transient");
                Ok(())
            },
            &apply,
            |path| path.to_path_buf(),
        );

        let err = result.expect_err("an invalid node name must be refused");
        assert!(err.to_string().contains("Bad_Name"), "{err:#}");
        assert!(hooked.borrow().is_empty(), "{:?}", *hooked.borrow());
    }

    #[test]
    fn drain_pending_with_commits_every_pending_write_in_order() {
        let pending = |name: &str| durable::PendingWrite {
            apg_root: PathBuf::from("/repo"),
            writes: vec![node("requirements", "stakeholder", name)],
            deletes: Vec::new(),
        };
        let mut queue = vec![pending("first"), pending("second"), pending("third")];
        let mut committed = Vec::new();

        durable::drain_pending_with(
            &mut queue,
            |p: &durable::PendingWrite| -> anyhow::Result<()> {
                committed.push(p.writes[0].name.clone());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(committed, ["first", "second", "third"]);
        assert!(queue.is_empty());
    }

    #[test]
    fn drain_pending_with_stops_at_the_first_failed_commit() {
        let pending = |name: &str| durable::PendingWrite {
            apg_root: PathBuf::from("/repo"),
            writes: vec![node("requirements", "stakeholder", name)],
            deletes: Vec::new(),
        };
        let mut queue = vec![pending("first"), pending("second"), pending("third")];
        let mut attempted = Vec::new();

        let err = durable::drain_pending_with(
            &mut queue,
            |p: &durable::PendingWrite| -> anyhow::Result<()> {
                let name = p.writes[0].name.clone();
                attempted.push(name.clone());
                if name == "second" {
                    anyhow::bail!("commit failed for {name}");
                }
                Ok(())
            },
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("commit failed for second"),
            "{err:#}"
        );
        assert_eq!(attempted, ["first", "second"]);
        let remaining: Vec<String> = queue.iter().map(|p| p.writes[0].name.clone()).collect();
        assert_eq!(remaining, ["second", "third"]);
    }

    #[test]
    fn applied_base_overlays_pending_writes_and_deletes_on_disk() {
        let apg_root = Path::new("/repo");
        let mut disk_owner = node("requirements", "stakeholder", "owner");
        disk_owner.body = "from disk".to_string();
        let mut keeper = node("requirements", "stakeholder", "keeper");
        keeper.body = "keep".to_string();
        let mut pending_owner = node("requirements", "stakeholder", "owner");
        pending_owner.body = "from pending".to_string();
        let pending = durable::PendingWrite {
            apg_root: PathBuf::from("/repo"),
            writes: vec![pending_owner],
            deletes: vec![node_file_path(
                apg_root,
                Layer::Requirements,
                "stakeholder",
                "keeper",
            )],
        };

        let applied = durable::applied_base(apg_root, &[disk_owner, keeper], &[pending], |path| {
            path.to_path_buf()
        });

        assert_eq!(applied.len(), 1, "{applied:?}");
        assert_eq!(applied[0].name, "owner");
        assert_eq!(applied[0].body, "from pending");
    }

    #[test]
    fn applied_base_later_pending_writes_win_in_apply_order() {
        let apg_root = Path::new("/repo");
        let mut disk_owner = node("requirements", "stakeholder", "owner");
        disk_owner.body = "disk".to_string();
        let mut first = node("requirements", "stakeholder", "owner");
        first.body = "first".to_string();
        let mut second = node("requirements", "stakeholder", "owner");
        second.body = "second".to_string();
        let pending = vec![
            durable::PendingWrite {
                apg_root: PathBuf::from("/repo"),
                writes: vec![first],
                deletes: Vec::new(),
            },
            durable::PendingWrite {
                apg_root: PathBuf::from("/repo"),
                writes: vec![second],
                deletes: Vec::new(),
            },
        ];

        let applied =
            durable::applied_base(apg_root, &[disk_owner], &pending, |path| path.to_path_buf());

        assert_eq!(applied.len(), 1, "{applied:?}");
        assert_eq!(applied[0].name, "owner");
        assert_eq!(applied[0].body, "second");
    }

    #[test]
    fn apply_write_over_validates_a_following_write_over_an_earlier_pending_write() {
        let apg_root = Path::new("/repo");
        let mut earlier_node = node("requirements", "stakeholder", "earlier");
        earlier_node.body = "applied but not committed".to_string();
        let earlier = durable::PendingWrite {
            apg_root: PathBuf::from("/repo"),
            writes: vec![earlier_node],
            deletes: Vec::new(),
        };
        let writes = vec![node("requirements", "stakeholder", "later")];
        let scanned = BTreeSet::new();
        let planned = BTreeSet::new();
        let applied: RefCell<Option<(BTreeSet<String>, Vec<crate::schema::Record>)>> =
            RefCell::new(None);

        let apply = |delete_fqns: &BTreeSet<String>,
                     records: &[crate::schema::Record]|
         -> anyhow::Result<()> {
            *applied.borrow_mut() = Some((delete_fqns.clone(), records.to_vec()));
            Ok(())
        };
        let pending = durable::apply_write_over(
            apg_root,
            &[],
            &writes,
            &[],
            &[earlier],
            &scanned,
            &planned,
            |_records: &mut Vec<crate::schema::Record>| Ok(()),
            &apply,
            |path| path.to_path_buf(),
        )
        .unwrap();

        assert_eq!(pending.writes, writes);
        let (delete_fqns, records) = applied
            .borrow()
            .clone()
            .expect("apply hook must be called once");
        assert_eq!(
            delete_fqns,
            BTreeSet::from(["requirements.stakeholder.later".to_string()])
        );
        let rows: Vec<(&str, &str)> = records
            .iter()
            .filter_map(|r| match r {
                crate::schema::Record::Stakeholder { name, body, .. } => {
                    Some((name.as_str(), body.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            rows,
            [("earlier", "applied but not committed"), ("later", ""),]
        );
    }
}

/// Pure-in-memory integration tests wiring the session wire codecs to the
/// socket addressing's project-id hash.
mod int {
    use super::*;

    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::thread;

    use serde_json::json;

    use super::super::server::{SessionIo, SessionServer, SpecLockHold};
    use crate::git::{FreshnessSnapshot, GitState};
    use crate::layers::{Layer, NodeFile, node_file_path};
    use crate::schema::Record;
    use crate::testutil::node;

    #[test]
    fn request_project_hash_agrees_with_decoded_caller_and_survives_response_codec() {
        let project_id = "restore-required-worktree-session";
        let request = protocol::Request {
            operation: "project_info".to_string(),
            args: json!({"project": project_id}),
            caller: json!({
                "project": project_id,
                "project_hash": socket::project_hash(project_id),
            }),
            durable: true,
        };
        let line = protocol::encode_request(&request).unwrap();
        let decoded = protocol::decode_request(&line).unwrap();
        assert_eq!(decoded, request);
        assert!(
            decoded.durable,
            "durable flag must survive the request codec"
        );
        let caller_id = decoded.caller["project"].as_str().unwrap();
        assert_eq!(
            decoded.caller["project_hash"],
            json!(socket::project_hash(caller_id))
        );

        let response = protocol::Response {
            status: "ok".to_string(),
            result: Some(json!({"project_hash": decoded.caller["project_hash"].clone()})),
            error: None,
            rows: Vec::new(),
            columns: Vec::new(),
        };
        let decoded_response =
            protocol::decode_response(&protocol::encode_response(&response).unwrap()).unwrap();
        assert_eq!(decoded_response, response);
        let echoed = decoded_response.result.unwrap()["project_hash"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(echoed, socket::project_hash(caller_id));
    }

    #[test]
    fn distinct_project_hashes_stay_distinct_through_streamed_response_rows() {
        let project_ids = ["main", "MAIN", "main2"];
        let rows: Vec<_> = project_ids
            .iter()
            .map(|id| json!({"project": id, "project_hash": socket::project_hash(id)}))
            .collect();
        let response = protocol::Response {
            status: "rows".to_string(),
            result: None,
            error: None,
            rows,
            columns: Vec::new(),
        };
        let decoded =
            protocol::decode_response(&protocol::encode_response(&response).unwrap()).unwrap();
        assert_eq!(decoded, response);
        let hashes: Vec<_> = decoded
            .rows
            .iter()
            .map(|row| {
                let id = row["project"].as_str().unwrap();
                let hash = row["project_hash"].as_str().unwrap();
                assert_eq!(hash, socket::project_hash(id));
                hash.to_string()
            })
            .collect();
        assert_ne!(hashes[0], hashes[1]);
        assert_ne!(hashes[0], hashes[2]);
        assert_ne!(hashes[1], hashes[2]);
    }

    /// One observable call of [`FakeIo`], in the order it happened.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        /// `append_transient_records` was called.
        Transient,
        /// `apply_projection` was called with its delete FQNs and the
        /// stakeholder names of the records it was handed.
        Projection {
            deletes: BTreeSet<String>,
            stakeholders: Vec<String>,
        },
        /// `commit_pending` entered for the write with this node name.
        CommitStarted(String),
        /// `commit_pending` completed for the write with this node name.
        CommitDone(String),
        /// `acquire_spec_lock` was called.
        SpecLockAcquired,
        /// `membership_guard` was called with this project; `None` is the
        /// universal project-context guard.
        MembershipGuard(Option<String>),
        /// `db_present` was called and answered this.
        DbPresent(bool),
        /// `git_state` was called and returned this state.
        GitState(GitState),
        /// `freshness_snapshot` was called with this captured current state.
        FreshnessSnapshot(GitState),
        /// `assembled_records` was called for this project, substituting this
        /// file when one was supplied.
        AssembledRecords {
            project: String,
            substitute: Option<PathBuf>,
        },
        /// `write_jsonl_atomic` was called for this path with this many records.
        WriteJsonlAtomic { path: PathBuf, records: usize },
        /// `canonical_path` was called with this path.
        CanonicalPath(PathBuf),
        /// `reproject_plan_completion` was called with this many records.
        ReprojectPlanCompletion { records: usize },
        /// `record_pending_removal_on` was called with this FQN.
        PendingRemoval(String),
    }

    /// The pure-in-memory [`SessionIo`] seam fake: a mutable node-file base,
    /// an event log, and a per-write commit gate.
    ///
    /// A write named in `gated` makes `commit_pending` announce its start and
    /// block until the test sends one release token on the gate channel; every
    /// other commit completes at once. A completed commit overlays the pending
    /// write onto the fake's base through [`durable::applied_base`], standing
    /// in for the real node-file write and git commit.
    struct FakeIo {
        disk: RefCell<Vec<NodeFile>>,
        gated: BTreeSet<String>,
        query_result: server::QueryRows,
        recorded_scan: Option<crate::git::RecordedScan>,
        pending_state: bool,
        schema_probe: Result<(), crate::splice::seed::SeedFallback>,
        authored_digest_probe: Result<String, crate::splice::seed::SeedFallback>,
        events: mpsc::Sender<Event>,
        release: mpsc::Receiver<()>,
        /// The error `acquire_spec_lock` returns when set; `None` acquires at
        /// once with [`SpecLockHold::no_lock`].
        spec_lock_error: Option<String>,
        /// Whether `db_present` answers true.
        has_db: bool,
        /// The git state `git_state` returns.
        git_state: GitState,
        /// Optional raw→canonical root mapping applied by `canonical_path`: a
        /// path equal to or under the raw root resolves to the same suffix
        /// under the canonical root.
        canonical_root: Option<(PathBuf, PathBuf)>,
        /// The freshness snapshot `freshness_snapshot` returns; `None` builds
        /// [`FreshnessSnapshot::Fresh`] from the captured `current` state.
        freshness: Option<FreshnessSnapshot>,
        /// The fake's transient JSONL files, keyed by path: the base
        /// `assembled_records` assembles and `write_jsonl_atomic` updates.
        jsonl: RefCell<BTreeMap<PathBuf, Vec<Record>>>,
        /// Every record set handed to `reproject_plan_completion`, in call order.
        reprojected: RefCell<Vec<(PathBuf, Vec<Record>)>>,
        /// Every FQN handed to `record_pending_removal_on`, in call order.
        pending_removals: RefCell<Vec<String>>,
    }

    /// The test end of a [`FakeIo`]: the event log to read and the commit gate
    /// to release.
    struct FakeControl {
        events: mpsc::Receiver<Event>,
        release: mpsc::Sender<()>,
    }

    impl FakeIo {
        fn new(disk: Vec<NodeFile>, gated: &[&str]) -> (FakeIo, FakeControl) {
            let (events, events_rx) = mpsc::channel();
            let (release_tx, release) = mpsc::channel();
            let mut row = serde_json::Map::new();
            row.insert(
                "value".to_string(),
                serde_json::Value::String("1".to_string()),
            );
            (
                FakeIo {
                    disk: RefCell::new(disk),
                    gated: gated.iter().map(|name| name.to_string()).collect(),
                    query_result: (vec!["value".to_string()], vec![row]),
                    recorded_scan: None,
                    pending_state: false,
                    schema_probe: Ok(()),
                    authored_digest_probe: Ok(String::new()),
                    events,
                    release,
                    spec_lock_error: None,
                    has_db: false,
                    git_state: GitState {
                        sha: Some("abc123".to_string()),
                        clean: true,
                        content_key: Some("tree-key".to_string()),
                    },
                    canonical_root: None,
                    freshness: None,
                    jsonl: RefCell::new(BTreeMap::new()),
                    reprojected: RefCell::new(Vec::new()),
                    pending_removals: RefCell::new(Vec::new()),
                },
                FakeControl {
                    events: events_rx,
                    release: release_tx,
                },
            )
        }
    }

    /// A query result of the named `columns` carrying the object `rows` given.
    fn query_result(columns: &[&str], rows: &[serde_json::Value]) -> server::QueryRows {
        (
            columns.iter().map(|column| column.to_string()).collect(),
            rows.iter()
                .map(|row| row.as_object().expect("row is an object").clone())
                .collect(),
        )
    }

    impl FakeControl {
        /// Blocks until the fake records its next event.
        fn next(&self) -> Event {
            self.events.recv().expect("fake event channel is open")
        }

        /// Takes every event recorded so far.
        fn recorded(&self) -> Vec<Event> {
            let mut events = Vec::new();
            while let Ok(event) = self.events.try_recv() {
                events.push(event);
            }
            events
        }

        /// Releases one gated commit.
        fn release(&self) {
            self.release
                .send(())
                .expect("fake commit gate channel is open");
        }
    }

    impl SessionIo for FakeIo {
        fn open_handle(_apg_root: &Path) -> anyhow::Result<Self> {
            anyhow::bail!("FakeIo cannot open a handle")
        }

        fn query_rows(&self, _cypher: &str) -> anyhow::Result<server::QueryRows> {
            Ok(self.query_result.clone())
        }

        fn code_universes(&self) -> anyhow::Result<(BTreeSet<String>, BTreeSet<String>)> {
            Ok((BTreeSet::new(), BTreeSet::new()))
        }

        fn read_existing_nodes(&self, _apg_root: &Path) -> anyhow::Result<Vec<NodeFile>> {
            Ok(self.disk.borrow().clone())
        }

        fn append_transient_records(
            &self,
            _apg_root: &Path,
            _records: &mut Vec<Record>,
        ) -> anyhow::Result<()> {
            let _ = self.events.send(Event::Transient);
            Ok(())
        }

        fn apply_projection(
            &self,
            deletes: &BTreeSet<String>,
            records: &[Record],
        ) -> anyhow::Result<()> {
            let stakeholders = records
                .iter()
                .filter_map(|record| match record {
                    Record::Stakeholder { name, .. } => Some(name.clone()),
                    _ => None,
                })
                .collect();
            let _ = self.events.send(Event::Projection {
                deletes: deletes.clone(),
                stakeholders,
            });
            Ok(())
        }

        fn reproject_plan_completion(
            &self,
            apg_root: &Path,
            records: &[Record],
        ) -> anyhow::Result<()> {
            let _ = self.events.send(Event::ReprojectPlanCompletion {
                records: records.len(),
            });
            self.reprojected
                .borrow_mut()
                .push((apg_root.to_path_buf(), records.to_vec()));
            Ok(())
        }

        fn record_pending_removal_on(&self, fqn: &str) -> anyhow::Result<()> {
            let _ = self.events.send(Event::PendingRemoval(fqn.to_string()));
            self.pending_removals.borrow_mut().push(fqn.to_string());
            Ok(())
        }

        fn commit_pending(&self, pending: &durable::PendingWrite) -> anyhow::Result<()> {
            let name = pending
                .writes
                .first()
                .map(|node| node.name.clone())
                .unwrap_or_default();
            let _ = self.events.send(Event::CommitStarted(name.clone()));
            if self.gated.contains(&name) {
                self.release
                    .recv()
                    .expect("a gated commit waits for its release token");
            }
            let committed = durable::applied_base(
                &pending.apg_root,
                &self.disk.borrow(),
                std::slice::from_ref(pending),
                |path| path.to_path_buf(),
            );
            *self.disk.borrow_mut() = committed;
            let _ = self.events.send(Event::CommitDone(name));
            Ok(())
        }

        fn refresh_scan(
            &self,
            _git_sha: Option<&str>,
            _git_clean: Option<bool>,
            _content_key: Option<&str>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn recorded_scan(&self) -> anyhow::Result<Option<crate::git::RecordedScan>> {
            Ok(self.recorded_scan.clone())
        }

        fn pending_state(&self) -> anyhow::Result<bool> {
            Ok(self.pending_state)
        }

        fn checkpoint(&self) -> anyhow::Result<()> {
            Ok(())
        }

        fn schema_compatible(&self) -> Result<(), crate::splice::seed::SeedFallback> {
            self.schema_probe.clone()
        }

        fn authored_digest(&self) -> Result<String, crate::splice::seed::SeedFallback> {
            self.authored_digest_probe.clone()
        }

        fn acquire_spec_lock(&self, _apg_root: &Path) -> anyhow::Result<SpecLockHold> {
            let _ = self.events.send(Event::SpecLockAcquired);
            if let Some(message) = &self.spec_lock_error {
                anyhow::bail!("{message}");
            }
            Ok(SpecLockHold::no_lock())
        }

        fn try_acquire_spec_lock(&self, _apg_root: &Path) -> anyhow::Result<Option<SpecLockHold>> {
            let _ = self.events.send(Event::SpecLockAcquired);
            if let Some(message) = &self.spec_lock_error {
                anyhow::bail!("{message}");
            }
            Ok(Some(SpecLockHold::no_lock()))
        }

        fn membership_guard(&self, _apg_root: &Path, project: Option<&str>) -> anyhow::Result<()> {
            let _ = self
                .events
                .send(Event::MembershipGuard(project.map(str::to_string)));
            Ok(())
        }

        fn db_present(&self, _apg_root: &Path) -> bool {
            let _ = self.events.send(Event::DbPresent(self.has_db));
            self.has_db
        }

        fn git_state(&self, _apg_root: &Path) -> GitState {
            let _ = self.events.send(Event::GitState(self.git_state.clone()));
            self.git_state.clone()
        }

        fn freshness_snapshot(&self, _apg_root: &Path, current: GitState) -> FreshnessSnapshot {
            let _ = self.events.send(Event::FreshnessSnapshot(current.clone()));
            match &self.freshness {
                Some(snapshot) => snapshot.clone(),
                None => FreshnessSnapshot::Fresh {
                    current,
                    recorded: None,
                },
            }
        }

        fn assembled_records(
            &self,
            _apg_root: &Path,
            project: &str,
            substitute: Option<(&Path, &[Record])>,
        ) -> anyhow::Result<Vec<Record>> {
            let substitute_path = substitute.map(|(path, _)| path.to_path_buf());
            let _ = self.events.send(Event::AssembledRecords {
                project: project.to_string(),
                substitute: substitute_path,
            });
            let mut files = self.jsonl.borrow().clone();
            if let Some((path, records)) = substitute {
                files.insert(path.to_path_buf(), records.to_vec());
            }
            Ok(files.into_values().flatten().collect())
        }

        fn write_jsonl_atomic(&self, path: &Path, records: &[Record]) -> anyhow::Result<()> {
            let _ = self.events.send(Event::WriteJsonlAtomic {
                path: path.to_path_buf(),
                records: records.len(),
            });
            if records.is_empty() {
                self.jsonl.borrow_mut().remove(path);
            } else {
                self.jsonl
                    .borrow_mut()
                    .insert(path.to_path_buf(), records.to_vec());
            }
            Ok(())
        }

        fn canonical_path(&self, path: &Path) -> PathBuf {
            let _ = self.events.send(Event::CanonicalPath(path.to_path_buf()));
            match &self.canonical_root {
                Some((raw, canonical)) => match path.strip_prefix(raw) {
                    Ok(suffix) => canonical.join(suffix),
                    Err(_) => path.to_path_buf(),
                },
                None => path.to_path_buf(),
            }
        }
    }

    /// A `Projection` event with the delete FQNs and stakeholder names given.
    fn projection(deletes: &[&str], stakeholders: &[&str]) -> Event {
        Event::Projection {
            deletes: deletes.iter().map(|s| s.to_string()).collect(),
            stakeholders: stakeholders.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// A [`SessionServer`] over `io`, rooted at an in-memory `/repo` layout
    /// path, with an unread request queue and no pending writes.
    fn server_over(io: FakeIo) -> SessionServer<FakeIo> {
        let (requests, incoming) = mpsc::channel();
        SessionServer {
            handle: Some(io),
            requests,
            incoming,
            apg_root: PathBuf::from("/repo"),
            pending: Vec::new(),
        }
    }

    /// A `write` request carrying `writes` and `deletes`.
    fn write_request(writes: &[NodeFile], deletes: &[PathBuf], durable: bool) -> protocol::Request {
        protocol::Request {
            operation: "write".to_string(),
            args: json!({
                "writes": serde_json::to_value(writes).unwrap(),
                "deletes": serde_json::to_value(deletes).unwrap(),
            }),
            caller: serde_json::Value::Null,
            durable,
        }
    }

    /// A `query` request with `durable` set as given.
    fn query_request(durable: bool) -> protocol::Request {
        protocol::Request {
            operation: "query".to_string(),
            args: json!({"cypher": "MATCH (n) RETURN n"}),
            caller: serde_json::Value::Null,
            durable,
        }
    }

    /// A `nodes` request with `durable` set as given.
    fn nodes_request(durable: bool) -> protocol::Request {
        protocol::Request {
            operation: "nodes".to_string(),
            args: json!({}),
            caller: serde_json::Value::Null,
            durable,
        }
    }

    /// A `transient` request carrying `records` for `project` at `path`.
    fn transient_request(path: &str, project: &str, records: &[Record]) -> protocol::Request {
        protocol::Request {
            operation: "transient".to_string(),
            args: json!({
                "path": path,
                "project": project,
                "records": serde_json::to_value(records).unwrap(),
            }),
            caller: serde_json::Value::Null,
            durable: false,
        }
    }

    /// A `reproject` request carrying `records`, with `durable` set as given.
    fn reproject_request(records: &[Record], durable: bool) -> protocol::Request {
        protocol::Request {
            operation: "reproject".to_string(),
            args: json!({"records": serde_json::to_value(records).unwrap()}),
            caller: serde_json::Value::Null,
            durable,
        }
    }

    /// A `pending-removal` request for `fqn`.
    fn pending_removal_request(fqn: &str) -> protocol::Request {
        protocol::Request {
            operation: "pending-removal".to_string(),
            args: json!({"fqn": fqn}),
            caller: serde_json::Value::Null,
            durable: false,
        }
    }

    /// Asserts a single `ok` response line.
    fn assert_ok(responses: &[protocol::Response]) {
        assert_eq!(responses.len(), 1, "{responses:?}");
        assert_eq!(responses[0].status, "ok", "{responses:?}");
    }

    #[test]
    fn non_durable_write_returns_before_its_durable_step_with_the_write_pending() {
        let (io, fake) = FakeIo::new(Vec::new(), &[]);
        let mut server = server_over(io);
        let written = node("requirements", "stakeholder", "pending");

        let responses = server.dispatch(&write_request(std::slice::from_ref(&written), &[], false));

        assert_ok(&responses);
        assert_eq!(server.pending.len(), 1, "{:?}", server.pending);
        assert_eq!(server.pending[0].apg_root, PathBuf::from("/repo"));
        assert_eq!(server.pending[0].writes, vec![written]);
        assert!(server.pending[0].deletes.is_empty());
        assert_eq!(
            fake.recorded(),
            vec![
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::Transient,
                projection(&["requirements.stakeholder.pending"], &["pending"]),
            ]
        );
    }

    #[test]
    fn durable_write_waits_on_its_own_commit_gate_before_returning() {
        let (io, fake) = FakeIo::new(Vec::new(), &["durable"]);
        let mut server = server_over(io);
        assert_ok(&server.dispatch(&write_request(
            &[node("requirements", "stakeholder", "earlier")],
            &[],
            false,
        )));
        assert_eq!(
            fake.recorded(),
            vec![
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::Transient,
                projection(&["requirements.stakeholder.earlier"], &["earlier"]),
            ]
        );

        let (done_tx, done_rx) = mpsc::channel();
        let dispatch = thread::spawn(move || {
            let responses = server.dispatch(&write_request(
                &[node("requirements", "stakeholder", "durable")],
                &[],
                true,
            ));
            let _ = done_tx.send(responses);
            server
        });

        assert_eq!(fake.next(), Event::CanonicalPath(PathBuf::from("/repo")));
        assert_eq!(fake.next(), Event::CanonicalPath(PathBuf::from("/repo")));
        assert_eq!(fake.next(), Event::Transient);
        assert_eq!(
            fake.next(),
            projection(
                &["requirements.stakeholder.durable"],
                &["durable", "earlier"]
            )
        );
        // The earlier pending write commits freely; the durable write's own
        // commit is gated.
        assert_eq!(fake.next(), Event::CommitStarted("earlier".to_string()));
        assert_eq!(fake.next(), Event::CommitDone("earlier".to_string()));
        assert_eq!(fake.next(), Event::CommitStarted("durable".to_string()));
        // Pre-barrier seam: while the durable step is gated, the write is
        // already applied on the session handle — the Projection event above
        // carried both the durable and the earlier pending stakeholder — and
        // no commit has completed yet.
        assert!(
            done_rx.try_recv().is_err(),
            "the durable write must not return while its commit is gated"
        );
        let gated_events = fake.recorded();
        assert!(
            gated_events.is_empty(),
            "no commit completes while the gate is held: {gated_events:?}"
        );

        fake.release();
        let responses = done_rx
            .recv()
            .expect("the durable write replies once its commit completes");
        assert_ok(&responses);
        let server = dispatch.join().expect("dispatch thread");
        assert!(server.pending.is_empty(), "{:?}", server.pending);
        let disk = server
            .handle
            .as_ref()
            .expect("fake handle")
            .disk
            .borrow()
            .clone();
        let names: Vec<&str> = disk.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(
            names,
            ["durable", "earlier"],
            "after release the committed state holds every applied write"
        );
        assert_eq!(fake.next(), Event::CommitDone("durable".to_string()));
        assert!(fake.recorded().is_empty(), "{:?}", fake.recorded());
    }

    #[test]
    fn durable_query_waits_on_the_commit_gate_for_every_earlier_pending_write_before_replying() {
        let (io, fake) = FakeIo::new(Vec::new(), &["first", "second"]);
        let mut server = server_over(io);
        for name in ["first", "second"] {
            assert_ok(&server.dispatch(&write_request(
                &[node("requirements", "stakeholder", name)],
                &[],
                false,
            )));
        }
        assert_eq!(server.pending.len(), 2, "{:?}", server.pending);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::Transient,
                projection(&["requirements.stakeholder.first"], &["first"]),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::Transient,
                projection(&["requirements.stakeholder.second"], &["first", "second"]),
            ]
        );

        let (done_tx, done_rx) = mpsc::channel();
        let dispatch = thread::spawn(move || {
            let responses = server.dispatch(&query_request(true));
            let _ = done_tx.send(responses);
            server
        });

        assert_eq!(fake.next(), Event::CommitStarted("first".to_string()));
        assert!(
            done_rx.try_recv().is_err(),
            "the durable read must not reply while a pending commit is gated"
        );
        fake.release();
        assert_eq!(fake.next(), Event::CommitDone("first".to_string()));
        assert_eq!(fake.next(), Event::CommitStarted("second".to_string()));
        assert!(
            done_rx.try_recv().is_err(),
            "the durable read must wait for every pending commit, not only the first"
        );
        fake.release();
        let responses = done_rx
            .recv()
            .expect("the durable read replies after every pending commit");
        let server = dispatch.join().expect("dispatch thread");
        assert!(server.pending.is_empty(), "{:?}", server.pending);
        let disk = server
            .handle
            .as_ref()
            .expect("fake handle")
            .disk
            .borrow()
            .clone();
        let names: Vec<&str> = disk.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(
            names,
            ["first", "second"],
            "after release the committed state holds every drained pending write"
        );
        assert_eq!(responses.len(), 2, "{responses:?}");
        assert_eq!(responses[0].status, "rows", "{responses:?}");
        assert_eq!(responses[0].rows, vec![json!({"value": "1"})]);
        assert!(responses[0].columns.is_empty(), "{responses:?}");
        assert_eq!(responses[1].status, "ok", "{responses:?}");
        assert_eq!(
            responses[1].columns,
            vec!["value".to_string()],
            "{responses:?}"
        );
        assert_eq!(fake.next(), Event::CommitDone("second".to_string()));
        assert!(fake.recorded().is_empty(), "{:?}", fake.recorded());
    }

    #[test]
    fn query_dispatch_streams_each_row_then_a_terminal_ok_carrying_columns_in_return_order() {
        let (mut io, _fake) = FakeIo::new(Vec::new(), &[]);
        io.query_result = query_result(
            &["n.fqn", "count"],
            &[
                json!({"n.fqn": "requirements.stakeholder.first", "count": 2}),
                json!({"n.fqn": "requirements.stakeholder.second", "count": 1}),
            ],
        );
        let mut server = server_over(io);

        let responses = server.dispatch(&query_request(false));

        assert_eq!(responses.len(), 3, "{responses:?}");
        assert_eq!(responses[0].status, "rows", "{responses:?}");
        assert_eq!(
            responses[0].rows,
            vec![json!({"n.fqn": "requirements.stakeholder.first", "count": 2})]
        );
        assert!(responses[0].columns.is_empty(), "{responses:?}");
        assert_eq!(responses[1].status, "rows", "{responses:?}");
        assert_eq!(
            responses[1].rows,
            vec![json!({"n.fqn": "requirements.stakeholder.second", "count": 1})]
        );
        assert!(responses[1].columns.is_empty(), "{responses:?}");
        assert_eq!(responses[2].status, "ok", "{responses:?}");
        assert!(responses[2].rows.is_empty(), "{responses:?}");
        assert_eq!(
            responses[2].columns,
            vec!["n.fqn".to_string(), "count".to_string()],
            "{responses:?}"
        );
    }

    #[test]
    fn zero_row_query_answers_only_an_ok_carrying_columns() {
        let (mut io, _fake) = FakeIo::new(Vec::new(), &[]);
        io.query_result = query_result(&["n.fqn", "count"], &[]);
        let mut server = server_over(io);

        let responses = server.dispatch(&query_request(false));

        assert_eq!(responses.len(), 1, "{responses:?}");
        assert_eq!(responses[0].status, "ok", "{responses:?}");
        assert!(responses[0].rows.is_empty(), "{responses:?}");
        assert_eq!(
            responses[0].columns,
            vec!["n.fqn".to_string(), "count".to_string()],
            "{responses:?}"
        );
    }

    #[test]
    fn durable_nodes_read_drains_the_pending_queue_before_replying() {
        let (io, fake) = FakeIo::new(Vec::new(), &[]);
        let mut server = server_over(io);
        let written = node("requirements", "stakeholder", "flushed");
        assert_ok(&server.dispatch(&write_request(std::slice::from_ref(&written), &[], false)));
        assert_eq!(server.pending.len(), 1, "{:?}", server.pending);

        let responses = server.dispatch(&nodes_request(true));

        assert_eq!(responses.len(), 1, "{responses:?}");
        assert_eq!(responses[0].status, "ok", "{responses:?}");
        let result: Vec<NodeFile> =
            serde_json::from_value(responses[0].result.clone().expect("nodes result")).unwrap();
        assert_eq!(result, vec![written]);
        assert!(server.pending.is_empty(), "{:?}", server.pending);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::Transient,
                projection(&["requirements.stakeholder.flushed"], &["flushed"]),
                Event::CommitStarted("flushed".to_string()),
                Event::CommitDone("flushed".to_string()),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
            ]
        );
    }

    #[test]
    fn delete_is_applied_at_once_and_queued_for_its_durable_step() {
        let (io, fake) = FakeIo::new(
            vec![
                node("requirements", "stakeholder", "doomed"),
                node("requirements", "stakeholder", "keeper"),
            ],
            &[],
        );
        let mut server = server_over(io);
        let doomed_path = node_file_path(
            Path::new("/repo"),
            Layer::Requirements,
            "stakeholder",
            "doomed",
        );

        let responses = server.dispatch(&write_request(
            &[],
            std::slice::from_ref(&doomed_path),
            false,
        ));

        assert_ok(&responses);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(doomed_path.clone()),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::Transient,
                projection(&["requirements.stakeholder.doomed"], &["keeper"]),
            ]
        );
        assert_eq!(server.pending.len(), 1, "{:?}", server.pending);
        assert!(server.pending[0].writes.is_empty());
        assert_eq!(server.pending[0].deletes, vec![doomed_path]);
    }

    #[test]
    fn idle_drain_flushes_every_pending_write_in_order() {
        let (io, fake) = FakeIo::new(Vec::new(), &[]);
        let mut server = server_over(io);
        for name in ["first", "second", "third"] {
            assert_ok(&server.dispatch(&write_request(
                &[node("requirements", "stakeholder", name)],
                &[],
                false,
            )));
        }
        assert_eq!(server.pending.len(), 3, "{:?}", server.pending);
        let before = fake.recorded();
        assert!(
            !before
                .iter()
                .any(|event| matches!(event, Event::CommitStarted(_) | Event::CommitDone(_))),
            "{before:?}"
        );

        let handle = server.handle.as_ref().expect("fake handle");
        durable::drain_pending_with(&mut server.pending, |pending| {
            handle.commit_pending(pending)
        })
        .unwrap();

        assert!(server.pending.is_empty(), "{:?}", server.pending);
        let commits: Vec<String> = fake
            .recorded()
            .iter()
            .filter_map(|event| match event {
                Event::CommitStarted(name) => Some(format!("start:{name}")),
                Event::CommitDone(name) => Some(format!("done:{name}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            commits,
            [
                "start:first",
                "done:first",
                "start:second",
                "done:second",
                "start:third",
                "done:third",
            ]
        );
        let disk = server
            .handle
            .as_ref()
            .expect("fake handle")
            .disk
            .borrow()
            .clone();
        let names: Vec<&str> = disk.iter().map(|node| node.name.as_str()).collect();
        assert_eq!(names, ["first", "second", "third"]);
    }

    #[test]
    fn refused_change_is_never_applied_and_leaves_nothing_pending() {
        let (io, fake) = FakeIo::new(Vec::new(), &[]);
        let mut server = server_over(io);

        let responses = server.dispatch(&write_request(
            &[node("requirements", "stakeholder", "Bad_Name")],
            &[],
            true,
        ));

        assert_eq!(responses.len(), 1, "{responses:?}");
        assert_eq!(responses[0].status, "error", "{responses:?}");
        let error = responses[0].error.clone().expect("error message");
        assert!(error.starts_with("write failed: "), "{error}");
        assert!(error.contains("Bad_Name"), "{error}");
        assert!(server.pending.is_empty(), "{:?}", server.pending);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
            ]
        );
    }

    #[test]
    fn nodes_arm_answers_the_applied_base_without_acquiring_the_spec_lock() {
        let (io, fake) = FakeIo::new(Vec::new(), &[]);
        let mut server = server_over(io);
        let written = node("requirements", "stakeholder", "unguarded");
        assert_ok(&server.dispatch(&write_request(std::slice::from_ref(&written), &[], false)));

        let responses = server.dispatch(&nodes_request(false));

        assert_eq!(responses.len(), 1, "{responses:?}");
        assert_eq!(responses[0].status, "ok", "{responses:?}");
        let result: Vec<NodeFile> =
            serde_json::from_value(responses[0].result.clone().expect("nodes result")).unwrap();
        assert_eq!(result, vec![written]);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::Transient,
                projection(&["requirements.stakeholder.unguarded"], &["unguarded"]),
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from("/repo")),
            ]
        );
    }

    #[test]
    fn transient_arm_acquires_the_spec_lock_before_gating_freshness_assembly_projection_and_reproject()
     {
        let (mut io, fake) = FakeIo::new(Vec::new(), &[]);
        io.has_db = true;
        let expected_git_state = io.git_state.clone();
        let mut server = server_over(io);
        // A non-durable write leaves its durable step pending.
        assert_ok(&server.dispatch(&write_request(
            &[node("requirements", "stakeholder", "earlier")],
            &[],
            false,
        )));
        assert_eq!(server.pending.len(), 1, "{:?}", server.pending);
        let _ = fake.recorded();
        let path = "/repo/.trans/plan/proj.jsonl";
        let records = vec![
            Record::Stakeholder {
                fqn: "proj/stakeholder.watcher".to_string(),
                name: "watcher".to_string(),
                body: String::new(),
                properties: Default::default(),
            },
            Record::PlanPhase {
                fqn: "proj/plan.phase-1".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "d".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
        ];

        // A non-durable transient request leaves the earlier pending write
        // queued and records no commit events.
        let responses = server.dispatch(&transient_request(path, "proj", &records));

        assert_ok(&responses);
        assert_eq!(server.pending.len(), 1, "{:?}", server.pending);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::SpecLockAcquired,
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from(path)),
                Event::MembershipGuard(Some("proj".to_string())),
                Event::DbPresent(true),
                Event::GitState(expected_git_state.clone()),
                Event::FreshnessSnapshot(expected_git_state.clone()),
                Event::AssembledRecords {
                    project: "proj".to_string(),
                    substitute: None,
                },
                Event::AssembledRecords {
                    project: "proj".to_string(),
                    substitute: Some(PathBuf::from(path)),
                },
                Event::WriteJsonlAtomic {
                    path: PathBuf::from(path),
                    records: 2,
                },
                projection(&[], &["watcher"]),
                Event::ReprojectPlanCompletion { records: 2 },
            ]
        );

        // A durable transient request drains the pending write's durable step
        // after the spec lock and guard, before the database probe and snapshot.
        let mut durable = transient_request(path, "proj", &records);
        durable.durable = true;
        assert_ok(&server.dispatch(&durable));
        assert!(server.pending.is_empty(), "{:?}", server.pending);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::SpecLockAcquired,
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from(path)),
                Event::MembershipGuard(Some("proj".to_string())),
                Event::CommitStarted("earlier".to_string()),
                Event::CommitDone("earlier".to_string()),
                Event::DbPresent(true),
                Event::GitState(expected_git_state.clone()),
                Event::FreshnessSnapshot(expected_git_state),
                Event::AssembledRecords {
                    project: "proj".to_string(),
                    substitute: None,
                },
                Event::AssembledRecords {
                    project: "proj".to_string(),
                    substitute: Some(PathBuf::from(path)),
                },
                Event::WriteJsonlAtomic {
                    path: PathBuf::from(path),
                    records: 2,
                },
                projection(&[], &["watcher"]),
                Event::ReprojectPlanCompletion { records: 2 },
            ]
        );
        let handle = server.handle.as_ref().expect("fake handle");
        assert_eq!(handle.jsonl.borrow().get(Path::new(path)), Some(&records));
        assert_eq!(
            *handle.reprojected.borrow(),
            vec![
                (PathBuf::from("/repo"), records.clone()),
                (PathBuf::from("/repo"), records)
            ]
        );
    }

    #[test]
    fn transient_arm_uses_the_project_context_guard_for_the_invariants_ledger() {
        let (io, fake) = FakeIo::new(Vec::new(), &[]);
        let mut server = server_over(io);
        let path = "/repo/.trans/_invariants.jsonl";
        let records = vec![Record::Feedback {
            fqn: "proj/feedback-1".to_string(),
            body: "body".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        }];

        let responses = server.dispatch(&transient_request(path, "proj", &records));

        assert_ok(&responses);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::SpecLockAcquired,
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from(path)),
                Event::MembershipGuard(None),
                Event::DbPresent(false),
                Event::WriteJsonlAtomic {
                    path: PathBuf::from(path),
                    records: 1,
                },
            ]
        );
        let handle = server.handle.as_ref().expect("fake handle");
        assert_eq!(handle.jsonl.borrow().get(Path::new(path)), Some(&records));
    }

    #[test]
    fn transient_arm_refuses_a_stale_freshness_snapshot_before_assembling_or_writing() {
        let (mut io, fake) = FakeIo::new(Vec::new(), &[]);
        io.has_db = true;
        let current = io.git_state.clone();
        io.freshness = Some(FreshnessSnapshot::Stale {
            current: current.clone(),
            recorded: None,
            differing: vec!["git sha"],
        });
        let mut server = server_over(io);
        let path = "/repo/.trans/plan/proj.jsonl";
        let records = vec![Record::Requirement {
            fqn: "proj/requirement.r".to_string(),
            id: "R1".to_string(),
            title: "T".to_string(),
            body: String::new(),
            feature: String::new(),
            properties: Default::default(),
        }];

        let responses = server.dispatch(&transient_request(path, "proj", &records));

        assert_eq!(responses.len(), 1, "{responses:?}");
        assert_eq!(responses[0].status, "error", "{responses:?}");
        let error = responses[0].error.clone().expect("error message");
        assert!(error.contains("graph is stale"), "{error}");
        assert!(error.contains("differing: git sha"), "{error}");
        assert_eq!(
            fake.recorded(),
            vec![
                Event::SpecLockAcquired,
                Event::CanonicalPath(PathBuf::from("/repo")),
                Event::CanonicalPath(PathBuf::from(path)),
                Event::MembershipGuard(Some("proj".to_string())),
                Event::DbPresent(true),
                Event::GitState(current.clone()),
                Event::FreshnessSnapshot(current),
            ]
        );
        let handle = server.handle.as_ref().expect("fake handle");
        assert!(handle.jsonl.borrow().is_empty());
    }

    #[test]
    fn transient_arm_canonicalises_the_layout_root_and_request_path_before_merging_the_transient_union()
     {
        let (mut io, fake) = FakeIo::new(Vec::new(), &[]);
        io.has_db = true;
        io.canonical_root = Some((PathBuf::from("/repo-link"), PathBuf::from("/repo")));
        let expected_git_state = io.git_state.clone();
        let mut server = server_over(io);
        // Both the session root and the second request path arrive in the raw
        // spelling, so only canonicalising both before the transient-tree check
        // and the substitute keeps the union merging.
        server.apg_root = PathBuf::from("/repo-link");
        let phase_fqn = "proj/plan.phase-1";
        let task_fqn = "proj/plan.phase-1.task-1";
        let phase_records = vec![
            Record::PlanPhase {
                fqn: phase_fqn.to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "d".to_string(),
                status: "pending".to_string(),
                completion: None,
            },
            Record::Contains {
                from: phase_fqn.to_string(),
                to: task_fqn.to_string(),
                properties: Default::default(),
            },
        ];
        let first_path = "/repo/.trans/plan/phase-1.jsonl";
        assert_ok(&server.dispatch(&transient_request(first_path, "proj", &phase_records)));
        let _ = fake.recorded();

        let task_records = vec![Record::Task {
            fqn: task_fqn.to_string(),
            title: "T1".to_string(),
            status: "planned".to_string(),
        }];
        let second_path = "/repo-link/.trans/plan/tasks-1.jsonl";
        let canonical_second_path = "/repo/.trans/plan/tasks-1.jsonl";
        let responses = server.dispatch(&transient_request(second_path, "proj", &task_records));

        assert_ok(&responses);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::SpecLockAcquired,
                Event::CanonicalPath(PathBuf::from("/repo-link")),
                Event::CanonicalPath(PathBuf::from(second_path)),
                Event::MembershipGuard(Some("proj".to_string())),
                Event::DbPresent(true),
                Event::GitState(expected_git_state.clone()),
                Event::FreshnessSnapshot(expected_git_state),
                Event::AssembledRecords {
                    project: "proj".to_string(),
                    substitute: None,
                },
                Event::AssembledRecords {
                    project: "proj".to_string(),
                    substitute: Some(PathBuf::from(canonical_second_path)),
                },
                Event::WriteJsonlAtomic {
                    path: PathBuf::from(canonical_second_path),
                    records: 1,
                },
                projection(&[], &[]),
                Event::ReprojectPlanCompletion { records: 3 },
            ]
        );
        let handle = server.handle.as_ref().expect("fake handle");
        let reprojected = handle.reprojected.borrow();
        let (root, union) = reprojected.last().expect("reproject was called");
        assert_eq!(root, &PathBuf::from("/repo"));
        assert!(
            union.contains(&Record::Contains {
                from: phase_fqn.to_string(),
                to: task_fqn.to_string(),
                properties: Default::default(),
            }),
            "phase→task Contains edge must survive the second transient write: {union:?}"
        );
    }

    #[test]
    fn spec_lock_failure_refuses_each_guarded_arm_before_any_other_seam_call() {
        let record = Record::Feedback {
            fqn: "proj/feedback-1".to_string(),
            body: "body".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        };
        let cases = [
            (
                transient_request(
                    "/repo/.trans/plan/proj.jsonl",
                    "proj",
                    std::slice::from_ref(&record),
                ),
                "transient write failed: lock busy",
            ),
            (
                reproject_request(std::slice::from_ref(&record), false),
                "reproject failed: lock busy",
            ),
            (
                pending_removal_request("requirements.stakeholder.gone"),
                "pending-removal failed: lock busy",
            ),
        ];
        for (request, expected) in cases {
            let (mut io, fake) = FakeIo::new(Vec::new(), &[]);
            io.spec_lock_error = Some("lock busy".to_string());
            let mut server = server_over(io);

            let responses = server.dispatch(&request);

            assert_eq!(responses.len(), 1, "{responses:?}");
            assert_eq!(responses[0].status, "error", "{responses:?}");
            assert_eq!(
                responses[0].error.as_deref(),
                Some(expected),
                "{responses:?}"
            );
            assert_eq!(fake.recorded(), vec![Event::SpecLockAcquired]);
            let handle = server.handle.as_ref().expect("fake handle");
            assert!(handle.jsonl.borrow().is_empty());
            assert!(handle.reprojected.borrow().is_empty());
            assert!(handle.pending_removals.borrow().is_empty());
        }
    }

    #[test]
    fn durable_reproject_acquires_the_spec_lock_before_draining_and_reprojecting() {
        let (io, fake) = FakeIo::new(Vec::new(), &[]);
        let mut server = server_over(io);
        assert_ok(&server.dispatch(&write_request(
            &[node("requirements", "stakeholder", "earlier")],
            &[],
            false,
        )));
        let _ = fake.recorded();
        let records = vec![Record::Feedback {
            fqn: "proj/feedback-1".to_string(),
            body: "body".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        }];

        let responses = server.dispatch(&reproject_request(&records, true));

        assert_ok(&responses);
        assert!(server.pending.is_empty(), "{:?}", server.pending);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::SpecLockAcquired,
                Event::CommitStarted("earlier".to_string()),
                Event::CommitDone("earlier".to_string()),
                Event::ReprojectPlanCompletion { records: 1 },
            ]
        );
        let handle = server.handle.as_ref().expect("fake handle");
        assert_eq!(
            *handle.reprojected.borrow(),
            vec![(PathBuf::from("/repo"), records)]
        );
    }

    #[test]
    fn pending_removal_arm_acquires_the_spec_lock_before_recording() {
        let (io, fake) = FakeIo::new(Vec::new(), &[]);
        let mut server = server_over(io);

        let responses = server.dispatch(&pending_removal_request("requirements.stakeholder.gone"));

        assert_ok(&responses);
        assert_eq!(
            fake.recorded(),
            vec![
                Event::SpecLockAcquired,
                Event::PendingRemoval("requirements.stakeholder.gone".to_string()),
            ]
        );
        let handle = server.handle.as_ref().expect("fake handle");
        assert_eq!(
            *handle.pending_removals.borrow(),
            vec!["requirements.stakeholder.gone".to_string()]
        );
    }
}
