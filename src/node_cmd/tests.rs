use super::*;
use crate::testutil::{av, in_edge, node, out_edge};

/// Fixture base: a requirements requirement `r` and a domain service `svc`
/// joined by one paired `driven-by` edge (out-half on the service, in-half on
/// the requirement).
fn driven_by_pair() -> Vec<NodeFile> {
    let mut requirement = node("requirements", "requirement", "r");
    requirement
        .in_edges
        .push(in_edge("driven-by", "domain.service.svc"));
    let mut service = node("domain", "service", "svc");
    service
        .out
        .push(out_edge("driven-by", "requirements.requirement.r"));
    vec![requirement, service]
}

/// Fixture base: a solution component `comp` and a domain service `svc` with
/// no edge between them yet.
fn component_and_service() -> Vec<NodeFile> {
    vec![
        node("solution", "component", "comp"),
        node("domain", "service", "svc"),
    ]
}

/// One open transient `Feedback` record for the record-set fixtures.
fn feedback_record(fqn: &str) -> Record {
    Record::Feedback {
        fqn: fqn.to_string(),
        body: "reviews the target".to_string(),
        status: "open".to_string(),
        disposition: String::new(),
    }
}

/// One `Reviews` transient edge record.
fn reviews_record(from: &str, to: &str) -> Record {
    Record::Reviews {
        from: from.to_string(),
        to: to.to_string(),
    }
}

/// The derived node-file path and canonical bytes the durable step stages for
/// `node`.
fn derived_write(root: &Path, node: &NodeFile) -> (PathBuf, Vec<u8>) {
    let layer = resolve_layer(&node.layer).expect("fixture layer is a catalog layer");
    (
        layers::node_file_path(root, layer, &node.node_type, &node.name),
        serde_json::to_string_pretty(node).unwrap().into_bytes(),
    )
}

/// Land one built [`Change`] through the sink-routed write path:
/// [`layers::write::write_project_with_sink`] runs the membership guard, the
/// write gates and the durable step (`write_set_with`: writes staged at their
/// derived `apg/layers/**` paths, deletes, exactly one commit) over `sink`.
fn land_change_through_sink(
    sink: &layers::write::MemWriteSink,
    root: &Path,
    change: Change,
) -> anyhow::Result<()> {
    let authored_layers = change.authored_layers;
    let writes = change.writes;
    let deletes = change.deletes;
    layers::write::write_project_with_sink(sink, root, &authored_layers, move |_| {
        Ok(crate::session::durable::PendingWrite {
            apg_root: root.to_path_buf(),
            writes,
            deletes,
        })
    })?;
    Ok(())
}

/// Assert the durable step's recorded writes, deletes and single commit for a
/// landed change: every write at its derived path with its canonical bytes,
/// every delete path, exactly one commit carrying both path lists, and the
/// sink's file map reflecting the landed state.
fn assert_landed(
    sink: &layers::write::MemWriteSink,
    expected_writes: &[(PathBuf, Vec<u8>)],
    expected_deletes: &[PathBuf],
) {
    assert_eq!(sink.writes(), expected_writes.to_vec());
    assert_eq!(sink.deletes(), expected_deletes.to_vec());
    let write_paths: Vec<PathBuf> = expected_writes.iter().map(|(p, _)| p.clone()).collect();
    assert_eq!(
        sink.commits(),
        vec![(write_paths, expected_deletes.to_vec())]
    );
    for (path, bytes) in expected_writes {
        assert_eq!(
            sink.file(path),
            Some(bytes.clone()),
            "the write lands at {}",
            path.display()
        );
    }
    for path in expected_deletes {
        assert_eq!(
            sink.file(path),
            None,
            "the delete removes {}",
            path.display()
        );
    }
}

/// The sink's committed node set — the base the next mutation builds over.
fn committed_base(sink: &layers::write::MemWriteSink, root: &Path) -> Vec<NodeFile> {
    layers::write::WriteSink::read_existing_nodes(sink, root)
        .expect("mem sink reads its node files")
}

mod unit {
    use super::*;

    /// The shared property-edit helper MERGEs and unsets: `{a:0,b:2}` with
    /// `--property a=1` yields `{a:1,b:2}`; adding `--unset-property b` yields
    /// `{a:1}`; omitting `--unset-property` never drops a key. `edge_update`
    /// reuses this helper.
    #[test]
    fn edit_properties_merges_and_unsets() {
        let base = BTreeMap::from([
            ("a".to_string(), "0".to_string()),
            ("b".to_string(), "2".to_string()),
        ]);
        let set_only = edit_properties(&base, &parse_args(&av(&["--property", "a=1"]))).unwrap();
        assert_eq!(
            set_only,
            BTreeMap::from([
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "2".to_string()),
            ]),
            "MERGE overwrites only the passed key"
        );
        let with_unset = edit_properties(
            &base,
            &parse_args(&av(&["--property", "a=1", "--unset-property", "b"])),
        )
        .unwrap();
        assert_eq!(
            with_unset,
            BTreeMap::from([("a".to_string(), "1".to_string())]),
            "an explicit unset removes exactly the named key"
        );
        // Omitting --unset-property leaves every existing key alone.
        assert_eq!(
            edit_properties(&base, &parse_args(&av(&[]))).unwrap(),
            base,
            "no edit must not drop a key"
        );
    }

    /// An `--unset-property` naming an absent key is refused, never a silent
    /// success: the error lists the present keys and, for a `_`/`-` near-miss,
    /// names the stored spelling.
    #[test]
    fn edit_properties_refuses_unset_of_absent_key() {
        let base = BTreeMap::from([("owner-team".to_string(), "domain.group.x".to_string())]);
        let err = edit_properties(&base, &parse_args(&av(&["--unset-property", "owner_team"])))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no such property"), "{err}");
        assert!(err.contains("did you mean `owner-team`"), "{err}");

        let err = edit_properties(&base, &parse_args(&av(&["--unset-property", "zzz"])))
            .unwrap_err()
            .to_string();
        assert!(err.contains("present: [owner-team]"), "{err}");
        assert!(!err.contains("did you mean"), "{err}");
    }

    /// `node update` admission resolves existence against the supplied committed
    /// model and validates the merged candidate with the write funnel's per-node
    /// rules: a merge that breaks an `Entity`'s `kind` is refused in the builder,
    /// before anything is written, and the node's own presence in the model never
    /// trips the uniqueness rule an in-place overwrite must not.
    #[test]
    fn node_update_change_validates_the_merged_candidate_against_the_model() {
        let base = vec![NodeFile {
            layer: "domain".to_string(),
            node_type: "entity".to_string(),
            name: "order".to_string(),
            body: "The order aggregate.".to_string(),
            properties: BTreeMap::from([("kind".to_string(), "entity".to_string())]),
            out: Vec::new(),
            in_edges: Vec::new(),
        }];
        let err = node_update_change(
            &base,
            &av(&["domain", "entity", "order", "--property", "kind=bogus"]),
        )
        .err()
        .expect("an invalid merged candidate is refused")
        .to_string();
        assert!(
            err.contains("Entity `kind` `bogus` is invalid"),
            "the kind rule refuses the merged candidate: {err}"
        );

        let change = node_update_change(
            &base,
            &av(&["domain", "entity", "order", "--body", "The placed order."]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 1, "one node file is written");
        assert_eq!(change.writes[0].body, "The placed order.");
        assert_eq!(
            change.writes[0].properties.get("kind").map(String::as_str),
            Some("entity"),
            "an omitted property is preserved"
        );
        assert_eq!(change.message, "Updated node domain.entity.order");
    }

    /// `node rm` authors only the removed node's own layer: removing a
    /// requirements node referenced by a domain service's `driven-by` edge
    /// rewrites the domain file to drop the incident edge half, yet the
    /// authored layer set stays `{requirements}` — the cleanup rewrite is not
    /// a domain write.
    #[test]
    fn node_rm_authors_only_the_removed_layer() {
        let base = vec![
            NodeFile {
                layer: "requirements".to_string(),
                node_type: "requirement".to_string(),
                name: "fast-writes".to_string(),
                body: "Writes stay fast.".to_string(),
                properties: BTreeMap::new(),
                out: Vec::new(),
                in_edges: vec![InEdge {
                    kind: "driven-by".to_string(),
                    source: "domain.service.orders".to_string(),
                    properties: Default::default(),
                }],
            },
            NodeFile {
                layer: "domain".to_string(),
                node_type: "service".to_string(),
                name: "orders".to_string(),
                body: "The orders service.".to_string(),
                properties: BTreeMap::new(),
                out: vec![OutEdge {
                    kind: "driven-by".to_string(),
                    target: "requirements.requirement.fast-writes".to_string(),
                    properties: Default::default(),
                }],
                in_edges: Vec::new(),
            },
        ];
        let change = node_rm_change(
            &base,
            &[],
            Path::new("/apg"),
            &av(&["requirements", "requirement", "fast-writes"]),
        )
        .unwrap();
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Requirements]),
            "only the removed node's layer is authored — the domain cleanup rewrite contributes none"
        );
        assert_eq!(
            change.writes.len(),
            1,
            "the referencing domain file is rewritten"
        );
        assert_eq!(change.writes[0].name, "orders");
        assert!(
            change.writes[0].out.is_empty(),
            "the domain service's out-half is dropped"
        );
        assert!(
            change.deletes.iter().any(|p| p
                .to_string_lossy()
                .ends_with("requirements/requirement/fast-writes.json")),
            "the removed node's file is deleted: {:?}",
            change.deletes
        );
    }

    /// `resolve_layer` maps every catalog layer's directory name to its
    /// [`Layer`] and refuses an unknown directory exactly (no case folding).
    #[test]
    fn resolve_layer_maps_every_catalog_directory_and_refuses_unknown() {
        for layer in Layer::ALL {
            assert_eq!(
                resolve_layer(layer.layer_dir()).unwrap(),
                layer,
                "layer directory `{}`",
                layer.layer_dir()
            );
        }
        let err = resolve_layer("bogus").unwrap_err().to_string();
        assert!(err.contains("unknown layer `bogus`"), "{err}");
        let err = resolve_layer("Requirements").unwrap_err().to_string();
        assert!(
            err.contains("unknown layer `Requirements`"),
            "layer matching is exact: {err}"
        );
    }

    /// `parse_properties` reads the repeatable `--property k=v` pairs: a
    /// value may contain `=` (split once), a pair with no `=` is ignored, and
    /// no flag gives an empty map.
    #[test]
    fn parse_properties_fills_the_metadata_map_from_kv_pairs() {
        let props = parse_properties(&parse_args(&av(&[
            "--property",
            "a=1",
            "--property",
            "b=2=3",
            "--property",
            "no-equals",
        ])));
        assert_eq!(
            props,
            BTreeMap::from([
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "2=3".to_string()),
            ])
        );
        assert!(parse_properties(&parse_args(&av(&[]))).is_empty());
    }

    /// `parse_unset_properties` collects the repeatable `--unset-property`
    /// keys into a de-duplicated set; no flag gives an empty set.
    #[test]
    fn parse_unset_properties_collects_the_named_keys() {
        let unset = parse_unset_properties(&parse_args(&av(&[
            "--unset-property",
            "b",
            "--unset-property",
            "a",
            "--unset-property",
            "b",
        ])));
        assert_eq!(unset, BTreeSet::from(["a".to_string(), "b".to_string()]));
        assert!(parse_unset_properties(&parse_args(&av(&[]))).is_empty());
    }

    /// `node add` admission resolves existence against the supplied base
    /// alone: an identity present in the base refuses (no implicit upsert),
    /// an absent one is admitted, and the same name in another layer is not a
    /// collision.
    #[test]
    fn node_add_change_admits_over_the_supplied_base_and_refuses_an_existing_identity() {
        let base = vec![node("requirements", "requirement", "existing")];
        let err = node_add_change(&base, &av(&["requirements", "requirement", "existing"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(
            err.contains("`requirements.requirement.existing` already exists"),
            "{err}"
        );
        assert!(
            err.contains("apg node update") && err.contains("apg node rm"),
            "the refusal names update and rm: {err}"
        );

        let change = node_add_change(
            &base,
            &av(&[
                "requirements",
                "requirement",
                "fresh",
                "--body",
                "The requirement holds.",
                "--property",
                "x=1",
            ]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 1);
        let written = &change.writes[0];
        assert_eq!(
            (
                written.layer.as_str(),
                written.node_type.as_str(),
                written.name.as_str()
            ),
            ("requirements", "requirement", "fresh")
        );
        assert_eq!(written.body, "The requirement holds.");
        assert_eq!(
            written.properties,
            BTreeMap::from([("x".to_string(), "1".to_string())])
        );
        assert!(written.out.is_empty() && written.in_edges.is_empty());
        assert!(change.deletes.is_empty());
        assert!(change.warnings.is_empty());
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Requirements])
        );
        assert_eq!(change.message, "Added node requirements.requirement.fresh");

        // The base's requirements node does not block the same name in domain.
        let change = node_add_change(
            &base,
            &av(&[
                "domain",
                "service",
                "existing",
                "--body",
                "The service handles orders.",
            ]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 1);
        assert_eq!(change.authored_layers, BTreeSet::from([Layer::Domain]));
    }

    /// `node add` refusals: missing usage, unknown layer, a type outside the
    /// layer's catalog, an allowlist-violating name, a missing required `kind`
    /// attribute, and a tier-1-3 wording violation (a constraint is exempt).
    #[test]
    fn node_add_change_refuses_usage_unknown_layer_and_invalid_candidates() {
        let usage = node_add_change(&[], &av(&["requirements", "requirement"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(
            usage.starts_with("usage: apg node add <layer> <type> <name>"),
            "{usage}"
        );

        let unknown = node_add_change(&[], &av(&["bogus", "thing", "x"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(unknown.contains("unknown layer `bogus`"), "{unknown}");

        let bad_type = node_add_change(&[], &av(&["requirements", "service", "x"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(
            bad_type.contains("type `service` does not exist in layer `requirements`"),
            "{bad_type}"
        );

        let bad_name = node_add_change(&[], &av(&["requirements", "requirement", "Bad Name"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(bad_name.contains("name allowlist"), "{bad_name}");

        let missing_kind = node_add_change(&[], &av(&["domain", "entity", "order"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(
            missing_kind.contains("Entity requires `kind`"),
            "{missing_kind}"
        );

        let wording = node_add_change(
            &[],
            &av(&[
                "requirements",
                "requirement",
                "later",
                "--body",
                "The requirement will hold.",
            ]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            wording.contains("requirements.requirement.later") && wording.contains("will"),
            "{wording}"
        );
        let constraint = node_add_change(
            &[],
            &av(&[
                "requirements",
                "constraint",
                "wording",
                "--body",
                "A rule that will not hold.",
            ]),
        )
        .unwrap();
        assert_eq!(constraint.writes.len(), 1, "a constraint body is exempt");
    }

    /// Whole-model minimums stay with `apg spec lint` and the merge gate: the
    /// builder's admission over the supplied base enforces only the
    /// candidate's own per-node rules, so a lone requirement with no
    /// stakeholder and no driving service, or a lone service with no
    /// requirement and no group, is admitted over an empty base.
    #[test]
    fn node_add_change_admission_holds_no_whole_model_minimum() {
        let empty: Vec<NodeFile> = Vec::new();
        let lone_requirement = node_add_change(
            &empty,
            &av(&[
                "requirements",
                "requirement",
                "lone",
                "--body",
                "The requirement holds.",
            ]),
        )
        .unwrap();
        assert_eq!(lone_requirement.writes.len(), 1);
        assert_eq!(
            lone_requirement.authored_layers,
            BTreeSet::from([Layer::Requirements])
        );

        let lone_service = node_add_change(
            &empty,
            &av(&[
                "domain",
                "service",
                "lone",
                "--body",
                "The service handles orders.",
            ]),
        )
        .unwrap();
        assert_eq!(lone_service.writes.len(), 1);
        assert_eq!(
            lone_service.authored_layers,
            BTreeSet::from([Layer::Domain])
        );
    }

    /// `node update` refuses an identity absent from the supplied base, a
    /// short usage, and an unknown layer (before any existence check).
    #[test]
    fn node_update_change_refuses_absent_identity_usage_and_unknown_layer() {
        let absent = node_update_change(
            &[],
            &av(&["domain", "entity", "order", "--body", "The order."]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            absent.contains("node `domain.entity.order` does not exist — use `apg node add`"),
            "{absent}"
        );

        let usage = node_update_change(&[], &av(&["domain", "entity"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(
            usage.starts_with("usage: apg node update <layer> <type> <name>"),
            "{usage}"
        );

        let unknown = node_update_change(&[], &av(&["bogus", "entity", "order"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(unknown.contains("unknown layer `bogus`"), "{unknown}");
    }

    /// `node update` is a strict surface: it preserves identity and every
    /// out/in edge, replaces the body when `--body` is passed, and merges
    /// properties over the supplied base node.
    #[test]
    fn node_update_change_preserves_identity_and_edges() {
        let child = node("requirements", "requirement", "child");
        let mut parent = node("requirements", "requirement", "parent");
        parent.body = "The parent requirement.".to_string();
        parent.properties = BTreeMap::from([("owner-team".to_string(), "core".to_string())]);
        parent
            .out
            .push(out_edge("contains", "requirements.requirement.child"));
        parent
            .in_edges
            .push(in_edge("requires", "requirements.stakeholder.owner"));
        let base = vec![parent.clone(), child];

        let change = node_update_change(
            &base,
            &av(&[
                "requirements",
                "requirement",
                "parent",
                "--body",
                "The updated requirement.",
                "--property",
                "owner-team=platform",
            ]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 1);
        let written = &change.writes[0];
        assert_eq!(
            (
                written.layer.as_str(),
                written.node_type.as_str(),
                written.name.as_str()
            ),
            ("requirements", "requirement", "parent"),
            "identity is immutable"
        );
        assert_eq!(written.body, "The updated requirement.");
        assert_eq!(
            written.properties.get("owner-team").map(String::as_str),
            Some("platform")
        );
        assert_eq!(written.out, parent.out, "out edges are preserved");
        assert_eq!(written.in_edges, parent.in_edges, "in edges are preserved");
        assert_eq!(
            change.message,
            "Updated node requirements.requirement.parent"
        );
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Requirements])
        );
        assert!(change.deletes.is_empty());
    }

    /// `node rm` refuses an identity absent from the supplied base, a short
    /// usage, and an unknown layer.
    #[test]
    fn node_rm_change_refuses_absent_identity_usage_and_unknown_layer() {
        let absent = node_rm_change(
            &[],
            &[],
            Path::new("/apg"),
            &av(&["requirements", "requirement", "gone"]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            absent.contains(
                "node `requirements.requirement.gone` does not exist — use `apg node add`"
            ),
            "{absent}"
        );

        let usage = node_rm_change(
            &[],
            &[],
            Path::new("/apg"),
            &av(&["requirements", "requirement"]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            usage.starts_with("usage: apg node rm <layer> <type> <name>"),
            "{usage}"
        );

        let unknown = node_rm_change(
            &[],
            &[],
            Path::new("/apg"),
            &av(&["bogus", "requirement", "gone"]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(unknown.contains("unknown layer `bogus`"), "{unknown}");
    }

    /// `node rm`'s message reports the deleted-feedback count from the
    /// caller-supplied record set through the same [`feedback_reviewing`]
    /// selection the removal deletes by: two distinct Feedback items reviewing
    /// the removed FQN (with a duplicate Reviews row) count as two, an empty
    /// set as zero.
    #[test]
    fn node_rm_change_reports_the_deleted_feedback_count() {
        let base = vec![node("requirements", "requirement", "fast-writes")];
        let target = "requirements.requirement.fast-writes";
        let other = "requirements.requirement.other";
        let feedback = vec![
            feedback_record("ret/feedback-1"),
            feedback_record("ret/feedback-2"),
            feedback_record("ret/feedback-3"),
            reviews_record("ret/feedback-1", target),
            reviews_record("ret/feedback-1", target),
            reviews_record("ret/feedback-2", target),
            reviews_record("ret/feedback-3", other),
        ];
        let args = av(&["requirements", "requirement", "fast-writes"]);
        let change = node_rm_change(&base, &feedback, Path::new("/apg"), &args).unwrap();
        assert_eq!(
            change.message,
            "Removed node requirements.requirement.fast-writes (deleted 2 feedback record(s))"
        );
        assert!(change.warnings.is_empty());
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Requirements])
        );

        let change = node_rm_change(&base, &[], Path::new("/apg"), &args).unwrap();
        assert_eq!(
            change.message,
            "Removed node requirements.requirement.fast-writes (deleted 0 feedback record(s))"
        );
    }

    /// [`feedback_reviewing`] over caller-supplied Record sets: only Feedback
    /// rows with a `Reviews` edge targeting the given FQN are selected,
    /// sorted and de-duplicated; a Reviews row with no matching Feedback and a
    /// Feedback row reviewing another target contribute nothing, and an empty
    /// record set selects zero.
    #[test]
    fn feedback_reviewing_selects_sorted_deduplicated_feedback_for_the_target() {
        let target = "requirements.requirement.fast-writes";
        let other = "requirements.requirement.other";
        let feedback = vec![
            Record::Module {
                fqn: "rust.apg".to_string(),
            },
            feedback_record("ret/feedback-2"),
            feedback_record("ret/feedback-1"),
            feedback_record("ret/feedback-3"),
            reviews_record("ret/feedback-1", target),
            reviews_record("ret/feedback-1", target),
            reviews_record("ret/feedback-2", target),
            reviews_record("ret/feedback-3", other),
            reviews_record("ret/ghost", target),
        ];
        assert_eq!(
            feedback_reviewing(&feedback, target),
            vec!["ret/feedback-1".to_string(), "ret/feedback-2".to_string()]
        );
        assert!(
            feedback_reviewing(&[], target).is_empty(),
            "an empty record set selects zero"
        );
        assert!(
            feedback_reviewing(
                &[
                    feedback_record("ret/feedback-9"),
                    reviews_record("ret/feedback-9", other),
                ],
                target
            )
            .is_empty()
        );
    }

    /// `edge add` writes both halves from the supplied base — the out-half on
    /// the source, the matching in-half on the target — and accounts both
    /// endpoint layers as authored.
    #[test]
    fn edge_add_change_writes_both_halves_and_accounts_both_endpoint_layers() {
        let base = component_and_service();
        let change = edge_add_change(
            &base,
            &av(&[
                "realises",
                "solution.component.comp",
                "domain.service.svc",
                "--property",
                "note=primary",
            ]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 2);
        let component = &change.writes[0];
        assert_eq!(
            (component.layer.as_str(), component.name.as_str()),
            ("solution", "comp")
        );
        assert_eq!(component.out.len(), 1);
        assert_eq!(component.out[0].kind, "realises");
        assert_eq!(component.out[0].target, "domain.service.svc");
        assert_eq!(
            component.out[0].properties.get("note").map(String::as_str),
            Some("primary")
        );
        let service = &change.writes[1];
        assert_eq!(
            (service.layer.as_str(), service.name.as_str()),
            ("domain", "svc")
        );
        assert_eq!(service.in_edges.len(), 1);
        assert_eq!(service.in_edges[0].kind, "realises");
        assert_eq!(service.in_edges[0].source, "solution.component.comp");
        assert_eq!(
            service.in_edges[0]
                .properties
                .get("note")
                .map(String::as_str),
            Some("primary")
        );
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Solution, Layer::Domain])
        );
        assert!(change.deletes.is_empty());
        assert!(change.warnings.is_empty());
        assert_eq!(
            change.message,
            "Added edge realises solution.component.comp -> domain.service.svc"
        );
    }

    /// `edge add` refusals: missing usage, an absent source resolved against
    /// the supplied base, an unparseable source FQN, and a duplicate
    /// `(kind, from, to)` triple on the source's out-half.
    #[test]
    fn edge_add_change_refuses_usage_absent_source_and_duplicate_triple() {
        let usage = edge_add_change(&[], &av(&["driven-by", "domain.service.svc"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(
            usage.starts_with("usage: apg edge add <kind> <from> <to>"),
            "{usage}"
        );

        let absent = edge_add_change(
            &[],
            &av(&[
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            absent.contains("node `domain.service.svc` does not exist — use `apg node add`"),
            "{absent}"
        );

        let bad_from = edge_add_change(
            &[],
            &av(&["driven-by", "not-an-fqn", "requirements.requirement.r"]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            bad_from.contains("is not a node FQN of the form <layer>.<type>.<name>"),
            "{bad_from}"
        );

        let base = driven_by_pair();
        let duplicate = edge_add_change(
            &base,
            &av(&[
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            duplicate.contains(
                "`edge driven-by domain.service.svc -> requirements.requirement.r` already exists"
            ),
            "{duplicate}"
        );
        assert!(
            duplicate.contains("apg edge update") && duplicate.contains("apg edge rm"),
            "the refusal names update and rm: {duplicate}"
        );
    }

    /// `edge update` is properties-only: it merges both halves to the same map,
    /// preserves the edge's identity and any sibling edge, and accounts both
    /// endpoint layers.
    #[test]
    fn edge_update_change_merges_both_halves_and_preserves_identity() {
        let mut base = driven_by_pair();
        let svc = base.iter_mut().find(|n| n.name == "svc").unwrap();
        svc.out[0].properties = BTreeMap::from([
            ("a".to_string(), "0".to_string()),
            ("b".to_string(), "2".to_string()),
        ]);
        svc.out
            .push(out_edge("driven-by", "requirements.requirement.r2"));
        svc.out[1].properties = BTreeMap::from([("keep".to_string(), "yes".to_string())]);
        let req = base.iter_mut().find(|n| n.name == "r").unwrap();
        req.in_edges[0].properties = BTreeMap::from([
            ("a".to_string(), "0".to_string()),
            ("b".to_string(), "2".to_string()),
        ]);

        let change = edge_update_change(
            &base,
            &av(&[
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
                "--property",
                "a=1",
                "--unset-property",
                "b",
            ]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 2);
        let svc_written = &change.writes[0];
        assert_eq!(
            (
                svc_written.layer.as_str(),
                svc_written.node_type.as_str(),
                svc_written.name.as_str()
            ),
            ("domain", "service", "svc"),
            "the source identity is immutable"
        );
        assert_eq!(svc_written.out.len(), 2, "the sibling edge is preserved");
        assert_eq!(svc_written.out[0].kind, "driven-by");
        assert_eq!(svc_written.out[0].target, "requirements.requirement.r");
        assert_eq!(
            svc_written.out[0].properties,
            BTreeMap::from([("a".to_string(), "1".to_string())])
        );
        assert_eq!(
            svc_written.out[1]
                .properties
                .get("keep")
                .map(String::as_str),
            Some("yes")
        );
        let req_written = &change.writes[1];
        assert_eq!(req_written.name, "r");
        assert_eq!(req_written.in_edges.len(), 1);
        assert_eq!(req_written.in_edges[0].kind, "driven-by");
        assert_eq!(req_written.in_edges[0].source, "domain.service.svc");
        assert_eq!(
            req_written.in_edges[0].properties,
            BTreeMap::from([("a".to_string(), "1".to_string())]),
            "both halves end with the identical map"
        );
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Domain, Layer::Requirements])
        );
        assert_eq!(
            change.message,
            "Updated edge driven-by domain.service.svc -> requirements.requirement.r"
        );
        assert!(change.deletes.is_empty());
    }

    /// `edge update` refusals: missing usage, an absent source, an edge triple
    /// not recorded on the source's out-half, and a source out-half whose
    /// target carries no matching in-half.
    #[test]
    fn edge_update_change_refuses_usage_absent_source_edge_and_pairing_mismatch() {
        let usage = edge_update_change(&[], &av(&["driven-by", "domain.service.svc"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(
            usage.starts_with("usage: apg edge update <kind> <from> <to>"),
            "{usage}"
        );

        let absent_source = edge_update_change(
            &[],
            &av(&[
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            absent_source.contains("node `domain.service.svc` does not exist"),
            "{absent_source}"
        );

        let base = component_and_service();
        let absent_edge = edge_update_change(
            &base,
            &av(&["realises", "solution.component.comp", "domain.service.svc"]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            absent_edge.contains(
                "edge realises solution.component.comp -> domain.service.svc does not exist — use `apg edge add`"
            ),
            "{absent_edge}"
        );

        let mut broken = driven_by_pair();
        broken
            .iter_mut()
            .find(|n| n.name == "r")
            .unwrap()
            .in_edges
            .clear();
        let mismatch = edge_update_change(
            &broken,
            &av(&[
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
                "--property",
                "a=1",
            ]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            mismatch.contains(
                "the target `requirements.requirement.r` has no matching in-half — the store is not pairing-consistent"
            ),
            "{mismatch}"
        );
    }

    /// `edge rm` drops both halves from the supplied base and accounts both
    /// endpoint layers.
    #[test]
    fn edge_rm_change_drops_both_halves_and_accounts_both_layers() {
        let base = driven_by_pair();
        let change = edge_rm_change(
            &base,
            &av(&[
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 2);
        assert!(
            change.writes[0].out.is_empty(),
            "the source out-half is dropped"
        );
        assert!(
            change.writes[1].in_edges.is_empty(),
            "the target in-half is dropped"
        );
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Domain, Layer::Requirements])
        );
        assert!(change.deletes.is_empty());
        assert_eq!(
            change.message,
            "Removed edge driven-by domain.service.svc -> requirements.requirement.r"
        );
    }

    /// `edge rm` refuses a short usage and a source absent from the supplied
    /// base.
    #[test]
    fn edge_rm_change_refuses_usage_and_absent_source() {
        let usage = edge_rm_change(&[], &av(&["driven-by", "domain.service.svc"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert!(
            usage.starts_with("usage: apg edge rm <kind> <from> <to>"),
            "{usage}"
        );

        let absent = edge_rm_change(
            &[],
            &av(&[
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(
            absent.contains("node `domain.service.svc` does not exist"),
            "{absent}"
        );
    }

    /// Code-FQN endpoint handling (`implemented-by` from a component, `details`
    /// from a note): an unparseable target resolves to no node file on
    /// `edge add`, so only the source file is written and only the source
    /// layer is authored.
    #[test]
    fn edge_add_change_resolves_a_code_fqn_target_to_no_node_file() {
        let code = "rust.apg.node_cmd.build_change_over";
        let base = vec![node("solution", "component", "comp")];
        let change = edge_add_change(
            &base,
            &av(&["implemented-by", "solution.component.comp", code]),
        )
        .unwrap();
        assert_eq!(
            change.writes.len(),
            1,
            "a code FQN target resolves to no node file"
        );
        assert_eq!(change.writes[0].name, "comp");
        assert_eq!(change.writes[0].out.len(), 1);
        assert_eq!(change.writes[0].out[0].target, code);
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Solution]),
            "a code-FQN target contributes no layer"
        );

        let base = vec![node("implementation", "note", "n")];
        let change =
            edge_add_change(&base, &av(&["details", "implementation.note.n", code])).unwrap();
        assert_eq!(change.writes.len(), 1);
        assert_eq!(change.writes[0].out[0].kind, "details");
        assert_eq!(change.writes[0].out[0].target, code);
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Implementation])
        );
    }

    /// A code-FQN target on `edge update` resolves to no target node file:
    /// only the source file is rewritten and only the source layer is authored.
    #[test]
    fn edge_update_change_resolves_a_code_fqn_target_to_no_node_file() {
        let code = "rust.apg.node_cmd.build_change_over";
        let mut comp = node("solution", "component", "comp");
        comp.out.push(out_edge("implemented-by", code));
        let base = vec![comp];
        let change = edge_update_change(
            &base,
            &av(&[
                "implemented-by",
                "solution.component.comp",
                code,
                "--property",
                "a=1",
            ]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 1, "no target in-half file exists");
        assert_eq!(
            change.writes[0].out[0]
                .properties
                .get("a")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(change.authored_layers, BTreeSet::from([Layer::Solution]));
        assert_eq!(
            change.message,
            format!("Updated edge implemented-by solution.component.comp -> {code}")
        );

        let mut note_node = node("implementation", "note", "n");
        note_node.out.push(out_edge("details", code));
        let base = vec![note_node];
        let change = edge_update_change(
            &base,
            &av(&[
                "details",
                "implementation.note.n",
                code,
                "--property",
                "a=1",
            ]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 1);
        assert_eq!(
            change.writes[0].out[0]
                .properties
                .get("a")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Implementation])
        );
    }

    /// A code-FQN target on `edge rm` resolves to no target node file: only the
    /// source file is rewritten, its out-half dropped, and only the source
    /// layer is authored.
    #[test]
    fn edge_rm_change_resolves_a_code_fqn_target_to_no_node_file() {
        let code = "rust.apg.node_cmd.build_change_over";
        let mut comp = node("solution", "component", "comp");
        comp.out.push(out_edge("implemented-by", code));
        let change = edge_rm_change(
            &[comp],
            &av(&["implemented-by", "solution.component.comp", code]),
        )
        .unwrap();
        assert_eq!(
            change.writes.len(),
            1,
            "a code FQN target resolves to no node file"
        );
        assert!(change.writes[0].out.is_empty());
        assert_eq!(change.authored_layers, BTreeSet::from([Layer::Solution]));

        let mut note_node = node("implementation", "note", "n");
        note_node.out.push(out_edge("details", code));
        let change = edge_rm_change(
            &[note_node],
            &av(&["details", "implementation.note.n", code]),
        )
        .unwrap();
        assert_eq!(change.writes.len(), 1);
        assert!(change.writes[0].out.is_empty());
        assert_eq!(
            change.authored_layers,
            BTreeSet::from([Layer::Implementation])
        );
    }

    /// `build_change_over` refuses a missing subcommand with the `apg
    /// <kind> <add|update|rm> …` usage and an unknown subcommand or kind by
    /// name, before any verb builder runs.
    #[test]
    fn build_change_over_refuses_missing_subcommand_and_unknown_verbs() {
        let root = Path::new("/apg");
        let missing = build_change_over(&[], &[], root, "node", &[])
            .err()
            .expect("expected refusal")
            .to_string();
        assert_eq!(missing, "usage: apg node <add|update|rm> …");
        let missing = build_change_over(&[], &[], root, "edge", &[])
            .err()
            .expect("expected refusal")
            .to_string();
        assert_eq!(missing, "usage: apg edge <add|update|rm> …");

        let unknown = build_change_over(&[], &[], root, "node", &av(&["bogus"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert_eq!(unknown, "unknown apg node subcommand: bogus");
        let unknown = build_change_over(&[], &[], root, "edge", &av(&["bogus"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert_eq!(unknown, "unknown apg edge subcommand: bogus");
        let unknown = build_change_over(&[], &[], root, "bogus", &av(&["add"]))
            .err()
            .expect("expected refusal")
            .to_string();
        assert_eq!(unknown, "unknown apg bogus subcommand: add");
    }
}

/// Two or more pure decision units wired together, still with no I/O.
mod int {
    use super::*;

    /// `build_change_over` dispatch over `node`/`edge` × `add`/`update`/`rm`:
    /// each arm routes to its change builder over the supplied base and
    /// returns that builder's change (message, writes, deletes and authored
    /// layers).
    #[test]
    fn build_change_over_dispatches_node_and_edge_verbs_over_the_supplied_base() {
        let root = Path::new("/mem/node-cmd-dispatch");
        let base = driven_by_pair();

        let added = build_change_over(
            &base,
            &[],
            root,
            "node",
            &av(&[
                "add",
                "requirements",
                "requirement",
                "new-req",
                "--body",
                "The new requirement holds.",
            ]),
        )
        .unwrap();
        assert_eq!(added.message, "Added node requirements.requirement.new-req");
        assert_eq!(added.writes.len(), 1);
        assert_eq!(added.authored_layers, BTreeSet::from([Layer::Requirements]));

        let updated = build_change_over(
            &base,
            &[],
            root,
            "node",
            &av(&[
                "update",
                "requirements",
                "requirement",
                "r",
                "--body",
                "The updated requirement.",
            ]),
        )
        .unwrap();
        assert_eq!(updated.message, "Updated node requirements.requirement.r");
        assert_eq!(updated.writes.len(), 1);
        assert_eq!(updated.writes[0].body, "The updated requirement.");
        assert_eq!(
            updated.authored_layers,
            BTreeSet::from([Layer::Requirements])
        );

        let removed = build_change_over(
            &base,
            &[],
            root,
            "node",
            &av(&["rm", "requirements", "requirement", "r"]),
        )
        .unwrap();
        assert_eq!(
            removed.message,
            "Removed node requirements.requirement.r (deleted 0 feedback record(s))"
        );
        assert_eq!(
            removed.deletes,
            vec![layers::node_file_path(
                root,
                Layer::Requirements,
                "requirement",
                "r"
            )]
        );
        assert_eq!(
            removed.writes.len(),
            1,
            "the referencing service file is rewritten"
        );

        let edge_base = component_and_service();
        let added = build_change_over(
            &edge_base,
            &[],
            root,
            "edge",
            &av(&[
                "add",
                "realises",
                "solution.component.comp",
                "domain.service.svc",
            ]),
        )
        .unwrap();
        assert_eq!(
            added.message,
            "Added edge realises solution.component.comp -> domain.service.svc"
        );
        assert_eq!(added.writes.len(), 2);
        assert_eq!(
            added.authored_layers,
            BTreeSet::from([Layer::Solution, Layer::Domain])
        );

        let updated = build_change_over(
            &base,
            &[],
            root,
            "edge",
            &av(&[
                "update",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
                "--property",
                "a=1",
            ]),
        )
        .unwrap();
        assert_eq!(
            updated.message,
            "Updated edge driven-by domain.service.svc -> requirements.requirement.r"
        );
        assert_eq!(updated.writes.len(), 2);

        let removed = build_change_over(
            &base,
            &[],
            root,
            "edge",
            &av(&[
                "rm",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .unwrap();
        assert_eq!(
            removed.message,
            "Removed edge driven-by domain.service.svc -> requirements.requirement.r"
        );
        assert_eq!(removed.writes.len(), 2);
    }

    /// Sequential changes compose over the sink's committed node set: each
    /// mutation is built over the base `read_existing_nodes` reads from the
    /// sink, landed through the sink-routed write path, and the next build
    /// sees exactly the committed state the previous mutation left — including
    /// the strict add refusal once the identity is committed, the edge update
    /// merging both halves, the edge rm dropping both, and the node rm
    /// freeing the identity for a later add.
    #[test]
    fn sequential_changes_compose_over_the_sink_committed_base() {
        let root = Path::new("/mem/node-cmd-compose");
        let sink = layers::write::MemWriteSink::new();
        assert!(committed_base(&sink, root).is_empty());

        let change = build_change_over(
            &committed_base(&sink, root),
            &[],
            root,
            "node",
            &av(&[
                "add",
                "requirements",
                "requirement",
                "r",
                "--body",
                "The requirement holds.",
            ]),
        )
        .unwrap();
        land_change_through_sink(&sink, root, change).unwrap();

        let base = committed_base(&sink, root);
        assert_eq!(base.len(), 1);
        assert_eq!(base[0].name, "r");

        let change = build_change_over(
            &base,
            &[],
            root,
            "node",
            &av(&[
                "add",
                "domain",
                "service",
                "svc",
                "--body",
                "The service handles orders.",
            ]),
        )
        .unwrap();
        land_change_through_sink(&sink, root, change).unwrap();

        let base = committed_base(&sink, root);
        assert_eq!(base.len(), 2);

        let change = build_change_over(
            &base,
            &[],
            root,
            "edge",
            &av(&[
                "add",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .unwrap();
        land_change_through_sink(&sink, root, change).unwrap();

        let base = committed_base(&sink, root);
        let service = base.iter().find(|n| n.name == "svc").unwrap();
        assert_eq!(
            service.out.len(),
            1,
            "the edge's out-half is committed to the service"
        );
        assert_eq!(service.out[0].kind, "driven-by");
        let requirement = base.iter().find(|n| n.name == "r").unwrap();
        assert_eq!(
            requirement.in_edges.len(),
            1,
            "the edge's in-half is committed to the requirement"
        );

        let change = build_change_over(
            &base,
            &[],
            root,
            "edge",
            &av(&[
                "update",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
                "--property",
                "a=1",
            ]),
        )
        .unwrap();
        land_change_through_sink(&sink, root, change).unwrap();

        let base = committed_base(&sink, root);
        let service = base.iter().find(|n| n.name == "svc").unwrap();
        assert_eq!(
            service.out[0].properties.get("a").map(String::as_str),
            Some("1")
        );
        let requirement = base.iter().find(|n| n.name == "r").unwrap();
        assert_eq!(
            requirement.in_edges[0]
                .properties
                .get("a")
                .map(String::as_str),
            Some("1")
        );

        let change = build_change_over(
            &base,
            &[],
            root,
            "edge",
            &av(&[
                "rm",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .unwrap();
        land_change_through_sink(&sink, root, change).unwrap();

        let base = committed_base(&sink, root);
        assert!(
            base.iter()
                .find(|n| n.name == "svc")
                .unwrap()
                .out
                .is_empty()
        );
        assert!(
            base.iter()
                .find(|n| n.name == "r")
                .unwrap()
                .in_edges
                .is_empty()
        );

        // The requirement is still committed, so a strict re-add refuses.
        let err = build_change_over(
            &base,
            &[],
            root,
            "node",
            &av(&[
                "add",
                "requirements",
                "requirement",
                "r",
                "--body",
                "The requirement holds.",
            ]),
        )
        .err()
        .expect("expected refusal")
        .to_string();
        assert!(err.contains("already exists"), "{err}");

        let change = build_change_over(
            &base,
            &[],
            root,
            "node",
            &av(&["rm", "requirements", "requirement", "r"]),
        )
        .unwrap();
        let removed_path = layers::node_file_path(root, Layer::Requirements, "requirement", "r");
        assert!(
            sink.deletes().is_empty(),
            "nothing deleted before the rm lands"
        );
        land_change_through_sink(&sink, root, change).unwrap();
        assert_eq!(sink.deletes(), vec![removed_path]);

        let base = committed_base(&sink, root);
        assert_eq!(base.len(), 1);
        assert_eq!(base[0].name, "svc");
        assert!(
            base[0].out.is_empty(),
            "the cleanup rewrite dropped the incident out-half"
        );

        let change = build_change_over(
            &base,
            &[],
            root,
            "node",
            &av(&[
                "add",
                "requirements",
                "requirement",
                "r",
                "--body",
                "The requirement returns.",
            ]),
        )
        .unwrap();
        land_change_through_sink(&sink, root, change).unwrap();
        let base = committed_base(&sink, root);
        assert_eq!(base.len(), 2);
    }

    /// Each verb's `Change` lands through the sink-routed write path
    /// (`write_project_with_sink` over [`layers::write::MemWriteSink`]): every
    /// write is staged at its derived `apg/layers/<layer>/<type>/<name>.json`
    /// path with the node's canonical bytes, every delete path is removed, and
    /// exactly one commit carries both path lists.
    #[test]
    fn each_verb_change_lands_through_the_sink_routed_write_path_at_derived_paths_with_one_commit()
    {
        let root = Path::new("/mem/node-cmd-sink");
        let pair = driven_by_pair();

        // node add: one write at the derived node-file path, no deletes.
        let sink = layers::write::MemWriteSink::new();
        let change = build_change_over(
            &[],
            &[],
            root,
            "node",
            &av(&[
                "add",
                "requirements",
                "requirement",
                "r",
                "--body",
                "The requirement holds.",
            ]),
        )
        .unwrap();
        let expected_writes: Vec<(PathBuf, Vec<u8>)> = change
            .writes
            .iter()
            .map(|n| derived_write(root, n))
            .collect();
        assert_eq!(
            expected_writes[0].0,
            layers::node_file_path(root, Layer::Requirements, "requirement", "r"),
            "the write lands at the derived node-file path"
        );
        let expected_deletes = change.deletes.clone();
        land_change_through_sink(&sink, root, change).unwrap();
        assert_landed(&sink, &expected_writes, &expected_deletes);

        // node update: one write at the derived path of the supplied base node.
        let sink = layers::write::MemWriteSink::new();
        let change = build_change_over(
            &pair,
            &[],
            root,
            "node",
            &av(&[
                "update",
                "requirements",
                "requirement",
                "r",
                "--body",
                "The updated requirement.",
            ]),
        )
        .unwrap();
        let expected_writes: Vec<(PathBuf, Vec<u8>)> = change
            .writes
            .iter()
            .map(|n| derived_write(root, n))
            .collect();
        assert_eq!(expected_writes.len(), 1);
        let expected_deletes = change.deletes.clone();
        land_change_through_sink(&sink, root, change).unwrap();
        assert_landed(&sink, &expected_writes, &expected_deletes);

        // node rm: the removed node file is deleted at its derived path and the
        // rewritten referencing file is staged at its derived path.
        let sink = layers::write::MemWriteSink::new();
        let removed_path = layers::node_file_path(root, Layer::Requirements, "requirement", "r");
        sink.seed_file(&removed_path, b"PRIOR".to_vec());
        let change = build_change_over(
            &pair,
            &[],
            root,
            "node",
            &av(&["rm", "requirements", "requirement", "r"]),
        )
        .unwrap();
        let expected_writes: Vec<(PathBuf, Vec<u8>)> = change
            .writes
            .iter()
            .map(|n| derived_write(root, n))
            .collect();
        let expected_deletes = change.deletes.clone();
        assert_eq!(expected_deletes, vec![removed_path]);
        land_change_through_sink(&sink, root, change).unwrap();
        assert_landed(&sink, &expected_writes, &expected_deletes);

        // edge add: both endpoint files are staged at their derived paths.
        let sink = layers::write::MemWriteSink::new();
        let change = build_change_over(
            &component_and_service(),
            &[],
            root,
            "edge",
            &av(&[
                "add",
                "realises",
                "solution.component.comp",
                "domain.service.svc",
            ]),
        )
        .unwrap();
        let expected_writes: Vec<(PathBuf, Vec<u8>)> = change
            .writes
            .iter()
            .map(|n| derived_write(root, n))
            .collect();
        assert_eq!(
            expected_writes
                .iter()
                .map(|(p, _)| p.clone())
                .collect::<Vec<_>>(),
            vec![
                layers::node_file_path(root, Layer::Solution, "component", "comp"),
                layers::node_file_path(root, Layer::Domain, "service", "svc"),
            ]
        );
        let expected_deletes = change.deletes.clone();
        land_change_through_sink(&sink, root, change).unwrap();
        assert_landed(&sink, &expected_writes, &expected_deletes);

        // edge update: both endpoint files staged at their derived paths.
        let sink = layers::write::MemWriteSink::new();
        let change = build_change_over(
            &pair,
            &[],
            root,
            "edge",
            &av(&[
                "update",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
                "--property",
                "a=1",
            ]),
        )
        .unwrap();
        let expected_writes: Vec<(PathBuf, Vec<u8>)> = change
            .writes
            .iter()
            .map(|n| derived_write(root, n))
            .collect();
        assert_eq!(expected_writes.len(), 2);
        let expected_deletes = change.deletes.clone();
        land_change_through_sink(&sink, root, change).unwrap();
        assert_landed(&sink, &expected_writes, &expected_deletes);

        // edge rm: both endpoint files are staged at their derived paths.
        let sink = layers::write::MemWriteSink::new();
        let change = build_change_over(
            &pair,
            &[],
            root,
            "edge",
            &av(&[
                "rm",
                "driven-by",
                "domain.service.svc",
                "requirements.requirement.r",
            ]),
        )
        .unwrap();
        let expected_writes: Vec<(PathBuf, Vec<u8>)> = change
            .writes
            .iter()
            .map(|n| derived_write(root, n))
            .collect();
        assert_eq!(expected_writes.len(), 2);
        let expected_deletes = change.deletes.clone();
        land_change_through_sink(&sink, root, change).unwrap();
        assert_landed(&sink, &expected_writes, &expected_deletes);
    }
}
