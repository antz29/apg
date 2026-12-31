use super::*;
use crate::artifacts::stamp::relevant_set::StampName;
use crate::schema::Record;
use crate::testutil::{code_universe, in_edge, node, out_edge, valid_model};

/// Fixture helper: push an out-edge onto the node identified by its
/// (layer, type, name). Not a test, so it stays outside the tier submodule.
fn add_out(
    nodes: &mut [NodeFile],
    layer: &str,
    node_type: &str,
    name: &str,
    kind: &str,
    target: &str,
) {
    nodes
        .iter_mut()
        .find(|n| n.layer == layer && n.node_type == node_type && n.name == name)
        .unwrap_or_else(|| panic!("fixture node {layer}.{node_type}.{name} is missing"))
        .out
        .push(out_edge(kind, target));
}

/// Fixture helper: drop one out-edge from the named node.
fn remove_out(
    nodes: &mut [NodeFile],
    layer: &str,
    node_type: &str,
    name: &str,
    kind: &str,
    target: &str,
) {
    nodes
        .iter_mut()
        .find(|n| n.layer == layer && n.node_type == node_type && n.name == name)
        .unwrap_or_else(|| panic!("fixture node {layer}.{node_type}.{name} is missing"))
        .out
        .retain(|edge| !(edge.kind == kind && edge.target == target));
}

/// The FQN → node-file view [`validate_cardinalities`] takes.
fn assembled_of(nodes: &[NodeFile]) -> BTreeMap<String, &NodeFile> {
    nodes
        .iter()
        .map(|n| (fqn(layer_of(&n.layer), &n.node_type, &n.name), n))
        .collect()
}

/// The sample spine tree the `ingest_nodes` rows mirror from the demoted
/// `layers_e2e` arms: a service `driven-by` a requirement, a component
/// `realises` the service, and the component is `implemented-by` a code FQN.
/// Fully paired in/out halves.
fn ingest_spine_tree() -> Vec<NodeFile> {
    let mut req = node("requirements", "requirement", "place-order");
    req.in_edges
        .push(in_edge("driven-by", "domain.service.checkout"));
    let mut svc = node("domain", "service", "checkout");
    svc.out.push(out_edge(
        "driven-by",
        "requirements.requirement.place-order",
    ));
    svc.in_edges
        .push(in_edge("realises", "solution.component.payments"));
    let mut comp = node("solution", "component", "payments");
    comp.out
        .push(out_edge("realises", "domain.service.checkout"));
    comp.out.push(out_edge("implemented-by", "apg.main"));
    vec![req, svc, comp]
}

/// Assert the cardinality errors contain exactly the named rule fragment.
fn assert_error(nodes: &[NodeFile], fragment: &str) {
    let errors = validate_cardinalities(&assembled_of(nodes), None, Context::Lint);
    assert!(
        errors.iter().any(|e| e.contains(fragment)),
        "expected an error containing `{fragment}`, got {errors:?}"
    );
}

/// A [`WriteSink`] spy delegating to a [`MemWriteSink`] and recording every
/// seam call it forwards, so a gate-refusal row asserts nothing was read,
/// staged, projected or committed before the refusal. It also carries the
/// injected gate state a write-after-non-durable-write row needs: a preceding
/// non-durable write's pending durable step (`set_pending_durable`) reads fresh
/// on the content key, while a real external edit (`set_external_edit`) reads
/// stale. The write gate no longer consults the pending step and no request
/// drains it. Not a test, so it stays outside the tier submodules.
struct SeamSpy<'a> {
    inner: &'a MemWriteSink,
    calls: std::cell::RefCell<Vec<&'static str>>,
    pending_durable: std::cell::Cell<bool>,
    external_edit: std::cell::Cell<bool>,
}

impl<'a> SeamSpy<'a> {
    fn new(inner: &'a MemWriteSink) -> Self {
        Self {
            inner,
            calls: std::cell::RefCell::new(Vec::new()),
            pending_durable: std::cell::Cell::new(false),
            external_edit: std::cell::Cell::new(false),
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.borrow().clone()
    }

    fn record(&self, call: &'static str) {
        self.calls.borrow_mut().push(call);
    }

    /// Model a preceding non-durable write whose durable step is still pending.
    fn set_pending_durable(&self, pending: bool) {
        self.pending_durable.set(pending);
    }

    /// Model a real external edit the durable read barrier cannot drain.
    fn set_external_edit(&self, external: bool) {
        self.external_edit.set(external);
    }
}

impl WriteSink for SeamSpy<'_> {
    fn read_existing_nodes(&self, apg_root: &std::path::Path) -> anyhow::Result<Vec<NodeFile>> {
        self.record("read_existing_nodes");
        self.inner.read_existing_nodes(apg_root)
    }

    fn read_prior(&self, path: &std::path::Path) -> Option<Vec<u8>> {
        self.record("read_prior");
        self.inner.read_prior(path)
    }

    fn write_file(&self, path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
        self.record("write_file");
        self.inner.write_file(path, bytes)
    }

    fn delete_file(&self, path: &std::path::Path) -> anyhow::Result<()> {
        self.record("delete_file");
        self.inner.delete_file(path)
    }

    fn restore_file(&self, path: &std::path::Path, prior: Option<&[u8]>) {
        self.record("restore_file");
        self.inner.restore_file(path, prior);
    }

    fn commit(
        &self,
        apg_root: &std::path::Path,
        writes: &[&std::path::Path],
        deletes: &[&std::path::Path],
    ) -> anyhow::Result<bool> {
        self.record("commit");
        self.inner.commit(apg_root, writes, deletes)
    }

    fn reanchor_scan_meta(&self, apg_root: &std::path::Path) -> anyhow::Result<()> {
        self.record("reanchor_scan_meta");
        self.inner.reanchor_scan_meta(apg_root)
    }

    fn apply_projection(
        &self,
        delete_fqns: &BTreeSet<String>,
        records: &[Record],
        project: ProjectionApply<'_>,
    ) -> anyhow::Result<()> {
        self.record("apply_projection");
        self.inner.apply_projection(delete_fqns, records, project)
    }

    fn global_delta_touched(&self, apg_root: &std::path::Path) -> anyhow::Result<bool> {
        self.record("global_delta_touched");
        self.inner.global_delta_touched(apg_root)
    }

    fn require_predecessor(
        &self,
        apg_root: &std::path::Path,
        required: &[StampName],
    ) -> anyhow::Result<()> {
        self.record("require_predecessor");
        self.inner.require_predecessor(apg_root, required)
    }

    fn db_present(&self, apg_root: &std::path::Path) -> bool {
        self.record("db_present");
        self.inner.db_present(apg_root)
    }

    fn refusal_message(&self, apg_root: &std::path::Path) -> Option<String> {
        self.record("refusal_message");
        if self.external_edit.get() {
            return Some("graph is stale — run 'apg scan'".to_string());
        }
        self.inner.refusal_message(apg_root)
    }

    fn require_project_context(&self, apg_root: &std::path::Path) -> anyhow::Result<()> {
        self.record("require_project_context");
        self.inner.require_project_context(apg_root)
    }

    fn request(
        &self,
        apg_root: &std::path::Path,
        request: &crate::session::protocol::Request,
    ) -> anyhow::Result<Vec<crate::session::protocol::Response>> {
        self.record("request");
        self.inner.request(apg_root, request)
    }

    fn install_mutation_hook(
        &self,
        point: MutationBoundary,
        hook: Box<dyn FnOnce() -> anyhow::Result<()>>,
    ) {
        self.inner.install_mutation_hook(point, hook);
    }

    fn fire_mutation_hook(&self, point: MutationBoundary) -> anyhow::Result<()> {
        self.record("fire_mutation_hook");
        self.inner.fire_mutation_hook(point)
    }
}

mod unit {
    use super::*;

    /// The catalog is the SPEC §3.1 table: per-layer dirs and node types,
    /// verbatim (a note is confined to the implementation layer; implementation
    /// holds only the attach-only pair).
    #[test]
    fn catalog_matches_the_spec_table() {
        let rows: Vec<(&str, &[&str])> = Layer::ALL
            .into_iter()
            .map(|l| (l.layer_dir(), l.node_types()))
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "requirements",
                    &["stakeholder", "user", "requirement", "constraint"][..]
                ),
                (
                    "domain",
                    &["group", "actor", "entity", "value", "service", "constraint"][..]
                ),
                (
                    "solution",
                    &[
                        "system",
                        "container",
                        "component",
                        "person",
                        "role",
                        "constraint"
                    ][..]
                ),
                (
                    "plans",
                    &["plan-phase", "task", "module", "file", "struct", "function"][..]
                ),
                ("implementation", &["note", "constraint"][..]),
                ("global", &["constraint"][..]),
            ]
        );
    }

    /// Storage policy (SPEC §3.1): the four file-backed layers are durable,
    /// plans is the only transient layer (`.trans/plans/` only, per branch),
    /// implementation is scanned code.
    #[test]
    fn storage_policy_marks_only_plans_transient() {
        for l in Layer::ALL {
            match l.storage() {
                StoragePolicy::Durable => assert!(
                    matches!(
                        l,
                        Layer::Requirements | Layer::Domain | Layer::Solution | Layer::Global
                    ),
                    "{l:?} must not be durable"
                ),
                StoragePolicy::TransientPlans => {
                    assert_eq!(l, Layer::Plans, "only plans is transient")
                }
                StoragePolicy::ScannedCode => {
                    assert_eq!(
                        l,
                        Layer::Implementation,
                        "only implementation is scanned code"
                    )
                }
            }
        }
    }

    /// Implementation holds exactly the attach-only types; global holds the
    /// laws (constraint) only.
    #[test]
    fn implementation_is_attach_only() {
        assert_eq!(Layer::Implementation.storage(), StoragePolicy::ScannedCode);
        assert_eq!(Layer::Implementation.node_types(), &["note", "constraint"]);
        assert_eq!(Layer::Global.node_types(), &["constraint"]);
    }

    /// Note confinement in the catalog
    /// (`global.constraint.note-implementation-only`): a `note` type is listed
    /// in NO layer but implementation, and implementation is exactly the
    /// attach-only `["note", "constraint"]` pair.
    #[test]
    fn note_is_listed_only_in_the_implementation_layer() {
        for layer in Layer::ALL {
            let has_note = layer.node_types().contains(&"note");
            if layer == Layer::Implementation {
                assert!(has_note, "implementation must host the attach-only `note`");
                assert_eq!(
                    Layer::Implementation.node_types(),
                    &["note", "constraint"],
                    "implementation is exactly the attach-only pair"
                );
            } else {
                assert!(
                    !has_note,
                    "{layer:?} must not list a `note` type — notes are implementation-only"
                );
            }
        }
    }

    /// The durable tree constant is exactly the catalog projection over the
    /// non-transient layers (plans has no durable dir; implementation's
    /// attach-only dirs are durable) — the durable dir list matches the
    /// layout constants, in layout order.
    #[test]
    fn layers_tree_rows_match_the_catalog() {
        let durable: Vec<(&str, &[&str])> = Layer::ALL
            .into_iter()
            .filter(|l| l.storage() != StoragePolicy::TransientPlans)
            .map(|l| (l.layer_dir(), l.node_types()))
            .collect();
        assert_eq!(LAYERS_TREE, durable.as_slice());
    }

    /// The `.trans` mirrors are complete: all six tiers in the §4.1 diagram
    /// order — plans first, then the five feedback mirrors incl. global —
    /// with unique dirs.
    #[test]
    fn trans_mirrors_cover_all_six_layers() {
        assert_eq!(
            TRANS_MIRRORS,
            [
                Layer::Plans,
                Layer::Requirements,
                Layer::Domain,
                Layer::Solution,
                Layer::Implementation,
                Layer::Global,
            ]
        );
        let dirs: Vec<&str> = TRANS_MIRRORS.iter().map(|l| l.layer_dir()).collect();
        let mut unique = dirs.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), dirs.len(), "mirror tier dirs must be unique");
    }

    /// The SPEC §3.3 name allowlist `[a-z0-9][a-z0-9-]*`: lowercase letters,
    /// digits, and hyphens (not first); a leading digit and a trailing hyphen
    /// are fine. Refuse — never sanitize.
    #[test]
    fn name_allowlist_refuses_invalid_names() {
        let empty = BTreeSet::new();
        let props = BTreeMap::new();
        for name in [
            "customer",
            "a",
            "0",
            "order-line",
            "a-b-c",
            "123",
            "line-",
            "x0",
        ] {
            assert!(
                validate_node(Layer::Domain, "value", name, &props, &empty).is_ok(),
                "{name} must pass the allowlist"
            );
        }
        for name in [
            "CamelCase",
            "with.dot",
            "with space",
            "with_underscore",
            "-lead",
            "",
            "UPPER",
        ] {
            assert!(
                validate_node(Layer::Domain, "value", name, &props, &empty).is_err(),
                "{name} must be refused (never sanitized)"
            );
        }
    }

    /// Type must exist in its layer (SPEC §3.3) — case-sensitive exact match
    /// against the catalog's lowercase type spellings. The cryptic DDD names
    /// are not types (SPEC §3.1 collapses them into Group).
    #[test]
    fn type_must_exist_in_its_layer() {
        let empty = BTreeSet::new();
        let props = BTreeMap::new();
        for bad in [
            "aggregate",
            "bounded-context",
            "subdomain",
            "domain-rule",
            "domain-process",
        ] {
            let err = validate_node(Layer::Domain, bad, "x", &props, &empty).unwrap_err();
            assert!(
                err.to_string().contains("does not exist in layer"),
                "{bad}: {err}"
            );
        }
        // Case-sensitive: the catalog spells types lowercase.
        assert!(validate_node(Layer::Domain, "Entity", "x", &props, &empty).is_err());
        // A type of another layer is refused here.
        assert!(validate_node(Layer::Domain, "stakeholder", "x", &props, &empty).is_err());
        // The exact lowercase spelling passes the type check; the Entity kind
        // rule is then what fires.
        let err = validate_node(Layer::Domain, "entity", "customer", &props, &empty).unwrap_err();
        assert!(err.to_string().contains("requires"), "{err}");
    }

    /// `validate_node` enforces note confinement
    /// (`global.constraint.note-implementation-only`): a `note` node is refused
    /// in requirements/domain/solution/global — and in plans, which hosts no
    /// note type — naming the confinement law; the implementation layer is the
    /// one layer that accepts it.
    #[test]
    fn validate_node_confines_note_to_the_implementation_layer() {
        let empty = BTreeSet::new();
        let props = BTreeMap::new();
        for layer in [
            Layer::Requirements,
            Layer::Domain,
            Layer::Solution,
            Layer::Global,
            Layer::Plans,
        ] {
            let err = validate_node(layer, "note", "x", &props, &empty).unwrap_err();
            assert!(
                err.to_string()
                    .contains("global.constraint.note-implementation-only"),
                "{layer:?} must refuse a note naming the confinement law: {err}"
            );
        }
        assert!(
            validate_node(Layer::Implementation, "note", "x", &props, &empty).is_ok(),
            "implementation is the one layer that accepts a note"
        );
    }

    /// Entity requires `kind` ∈ {entity, event} — the spec's only "requires".
    #[test]
    fn entity_kind_is_required_and_validated() {
        let empty = BTreeSet::new();
        let err = validate_node(
            Layer::Domain,
            "entity",
            "customer",
            &BTreeMap::new(),
            &empty,
        )
        .unwrap_err();
        assert!(err.to_string().contains("requires"), "{err}");
        for kind in ["entity", "event"] {
            let props = BTreeMap::from([("kind".to_string(), kind.to_string())]);
            assert!(
                validate_node(Layer::Domain, "entity", "customer", &props, &empty).is_ok(),
                "kind {kind} must be accepted"
            );
        }
        let props = BTreeMap::from([("kind".to_string(), "thing".to_string())]);
        let err = validate_node(Layer::Domain, "entity", "customer", &props, &empty).unwrap_err();
        assert!(err.to_string().contains("entity|event"), "{err}");
    }

    /// Group carries no classification (SPEC §3.1/§10): `attribute`/`root` are
    /// not validated — any value is plain metadata, never refused.
    #[test]
    fn group_carries_no_classification() {
        let empty = BTreeSet::new();
        // No properties at all — valid.
        assert!(validate_node(Layer::Domain, "group", "sales", &BTreeMap::new(), &empty).is_ok());
        for attr in ["core", "supporting", "generic", "dubious"] {
            let props = BTreeMap::from([("attribute".to_string(), attr.to_string())]);
            assert!(
                validate_node(Layer::Domain, "group", "sales", &props, &empty).is_ok(),
                "attribute {attr} is metadata — must be accepted"
            );
        }
        let props = BTreeMap::from([("root".to_string(), "SalesRoot".to_string())]);
        assert!(
            validate_node(Layer::Domain, "group", "sales", &props, &empty).is_ok(),
            "root is metadata — must be accepted"
        );
    }

    /// Container `kind` is removed (SPEC §10): any `kind` is plain metadata,
    /// never validated.
    #[test]
    fn container_kind_is_removed_metadata() {
        let empty = BTreeSet::new();
        assert!(
            validate_node(
                Layer::Solution,
                "container",
                "api",
                &BTreeMap::new(),
                &empty
            )
            .is_ok()
        );
        for kind in ["app", "service", "db", "queue", "web"] {
            let props = BTreeMap::from([("kind".to_string(), kind.to_string())]);
            assert!(
                validate_node(Layer::Solution, "container", "api", &props, &empty).is_ok(),
                "kind {kind} is metadata — must be accepted"
            );
        }
    }

    /// Unknown property keys are metadata — allowed, never identity (SPEC
    /// §4.1: short ids "may exist as metadata only"); a known key on a type
    /// that does not take it is left alone too.
    #[test]
    fn unknown_metadata_keys_are_allowed() {
        let empty = BTreeSet::new();
        let props = BTreeMap::from([
            ("id".to_string(), "R1".to_string()),
            ("kind".to_string(), "thing".to_string()),
        ]);
        assert!(validate_node(Layer::Requirements, "requirement", "login", &props, &empty).is_ok());
    }

    /// Names are unique per (layer, type) — the same name in two different
    /// types (or layers) is fine; a duplicate in the same (layer, type) is
    /// refused.
    #[test]
    fn names_unique_per_layer_and_type() {
        let existing: BTreeSet<(Layer, String, String)> =
            BTreeSet::from([(Layer::Domain, "entity".to_string(), "customer".to_string())]);
        let props = BTreeMap::from([("kind".to_string(), "entity".to_string())]);
        // Same name, different type in the same layer — fine.
        assert!(validate_node(Layer::Domain, "value", "customer", &props, &existing).is_ok());
        // Same name, different layer — fine.
        assert!(validate_node(Layer::Solution, "component", "customer", &props, &existing).is_ok());
        // Same (layer, type, name) — refused.
        let err =
            validate_node(Layer::Domain, "entity", "customer", &props, &existing).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");
    }

    /// contains/requirement-decomposition trees must be acyclic (SPEC §4). The
    /// helper validates the per-change edge set; every endpoint must resolve
    /// into the change universe (existing nodes plus co-proposed nodes).
    #[test]
    fn tree_acyclicity_refuses_contains_cycles() {
        let universe: BTreeSet<(Layer, String, String)> = BTreeSet::from([
            (
                Layer::Requirements,
                "requirement".to_string(),
                "r1".to_string(),
            ),
            (
                Layer::Requirements,
                "requirement".to_string(),
                "r2".to_string(),
            ),
            (
                Layer::Requirements,
                "requirement".to_string(),
                "r3".to_string(),
            ),
            (Layer::Domain, "group".to_string(), "g1".to_string()),
            (Layer::Domain, "group".to_string(), "g2".to_string()),
        ]);
        // A contains cycle (Group nesting) is refused.
        let contains_cycle: &[(&str, &str)] = &[
            ("domain.group.g1", "domain.group.g2"),
            ("domain.group.g2", "domain.group.g1"),
        ];
        let err = validate_trees_acyclic(contains_cycle, &universe).unwrap_err();
        assert!(err.to_string().contains("cycle"), "{err}");
        // A requirement-decomposition cycle is refused.
        let requirement_cycle: &[(&str, &str)] = &[
            ("requirements.requirement.r1", "requirements.requirement.r2"),
            ("requirements.requirement.r2", "requirements.requirement.r3"),
            ("requirements.requirement.r3", "requirements.requirement.r1"),
        ];
        let err = validate_trees_acyclic(requirement_cycle, &universe).unwrap_err();
        assert!(err.to_string().contains("cycle"), "{err}");
        // A self-loop is a cycle too ("a node cannot contain itself").
        let self_loop: &[(&str, &str)] =
            &[("requirements.requirement.r1", "requirements.requirement.r1")];
        assert!(validate_trees_acyclic(self_loop, &universe).is_err());
        // A DAG passes.
        let dag: &[(&str, &str)] = &[
            ("requirements.requirement.r1", "requirements.requirement.r2"),
            ("requirements.requirement.r2", "requirements.requirement.r3"),
        ];
        assert!(validate_trees_acyclic(dag, &universe).is_ok());
        // A dangling endpoint is refused (write-time error, SPEC §3.3).
        let dangling: &[(&str, &str)] = &[(
            "requirements.requirement.r1",
            "requirements.requirement.nope",
        )];
        let err = validate_trees_acyclic(dangling, &universe).unwrap_err();
        assert!(
            err.to_string().contains("not a node of the change"),
            "{err}"
        );
    }

    /// Every §4 edge kind accepts at least one valid (source, target) shape:
    /// each matrix row, both code-exempt kinds (`implemented-by` and `details`,
    /// each with a code-FQN target), and both `represents` rows.
    #[test]
    fn every_edge_kind_accepts_a_valid_shape() {
        let ok: &[(&str, &str, &str)] = &[
            (
                "requires",
                "requirements.stakeholder.s1",
                "requirements.requirement.r1",
            ),
            (
                "requires",
                "requirements.user.u1",
                "requirements.requirement.r1",
            ),
            (
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
            ),
            ("contains", "domain.group.g1", "domain.group.g2"),
            ("contains", "domain.group.g1", "domain.entity.e1"),
            ("contains", "domain.group.g1", "domain.service.svc1"),
            ("contains", "domain.entity.e1", "domain.value.v1"),
            ("contains", "solution.system.sys1", "solution.container.c1"),
            (
                "contains",
                "solution.container.c1",
                "solution.component.cmp1",
            ),
            (
                "driven-by",
                "domain.service.svc1",
                "requirements.requirement.r1",
            ),
            ("reads", "domain.service.svc1", "domain.entity.e1"),
            ("writes", "domain.service.svc1", "domain.entity.e1"),
            ("calls", "domain.actor.a1", "domain.service.svc1"),
            ("calls", "domain.service.svc1", "domain.service.svc2"),
            ("publishes", "domain.service.svc1", "domain.entity.e1"),
            ("subscribes", "domain.actor.a1", "domain.entity.e1"),
            ("subscribes", "domain.service.svc1", "domain.entity.e1"),
            ("realises", "solution.component.cmp1", "domain.service.svc1"),
            ("is-role", "solution.container.c1", "solution.role.r1"),
            ("is-role", "solution.component.cmp1", "solution.role.r1"),
            ("uses", "solution.person.p1", "solution.component.cmp1"),
            ("represents", "domain.actor.a1", "requirements.user.u1"),
            ("represents", "solution.person.p1", "domain.actor.a1"),
            (
                "implemented-by",
                "solution.component.cmp1",
                "apg.artifacts.write_jsonl_and_reingest",
            ),
            (
                "details",
                "implementation.note.n1",
                "apg.artifacts.write_jsonl_and_reingest",
            ),
        ];
        for &(kind, src, dst) in ok {
            assert!(
                validate_edge(kind, src, dst).is_ok(),
                "{kind} {src} -> {dst} must be accepted"
            );
        }
    }

    /// A rejected (kind, source, target) shape errors naming the kind, the
    /// source, and the target — tier skips and wrong-type shapes included.
    #[test]
    fn rejected_shapes_name_kind_source_and_target() {
        let bad: &[(&str, &str, &str)] = &[
            // calls from an Entity (not Service/Actor).
            ("calls", "domain.entity.e1", "domain.service.svc1"),
            // driven-by from a Group — the stored direction is Service → Requirement.
            ("driven-by", "domain.group.g1", "domain.service.svc1"),
            // driven-by to a Group — a Requirement is the only target.
            ("driven-by", "domain.service.svc1", "domain.group.g1"),
            // contains from a Container to a Requirement — a tier skip.
            (
                "contains",
                "solution.container.c1",
                "requirements.requirement.r1",
            ),
            // contains Group → Value — a Value is owned by an Entity.
            ("contains", "domain.group.g1", "domain.value.v1"),
            // reads to a Group (target must be an Entity).
            ("reads", "domain.service.svc1", "domain.group.g1"),
            // writes from an Actor (Actors have no direct Entity reads/writes).
            ("writes", "domain.actor.a1", "domain.entity.e1"),
            // uses from a Service (must be Person → Component).
            ("uses", "domain.service.svc1", "solution.component.cmp1"),
            // uses Person → System (target must be a Component).
            ("uses", "solution.person.p1", "solution.system.sys1"),
            // publishes from a Group (must be Service).
            ("publishes", "domain.group.g1", "domain.entity.e1"),
            // subscribes to a Group (target must be an Entity).
            ("subscribes", "domain.service.svc1", "domain.group.g1"),
            // realises from a Service (must be Component → Service).
            ("realises", "domain.service.svc1", "domain.service.svc2"),
            // is-role from a Person (must be Container/Component).
            ("is-role", "solution.person.p1", "solution.role.r1"),
            // represents Actor → Entity (must be Actor → User).
            ("represents", "domain.actor.a1", "domain.entity.e1"),
        ];
        for &(kind, src, dst) in bad {
            let msg = validate_edge(kind, src, dst).unwrap_err().to_string();
            assert!(msg.contains(kind), "must name kind: {msg}");
            assert!(msg.contains(src), "must name source: {msg}");
            assert!(msg.contains(dst), "must name target: {msg}");
        }
    }

    /// `implemented-by` accepts a code-FQN target (exempt — `validate_code_refs`
    /// owns it) and refuses any non-Component source (SPEC §4.4).
    #[test]
    fn implemented_by_accepts_code_fqn_target_and_refuses_non_component_source() {
        assert!(
            validate_edge(
                "implemented-by",
                "solution.component.checkout",
                "apg.artifacts.write_jsonl_and_reingest"
            )
            .is_ok(),
            "a Component must be a valid implemented-by source"
        );
        for src in [
            "solution.system.payments",
            "solution.container.api",
            "domain.service.checkout",
            "requirements.requirement.r1",
            "domain.entity.customer",
            "solution.person.p1",
            "solution.role.application-service",
        ] {
            let msg = validate_edge("implemented-by", src, "apg.main")
                .unwrap_err()
                .to_string();
            assert!(msg.contains("implemented-by"), "{msg}");
            assert!(msg.contains(src), "{msg}");
        }
    }

    /// `details` accepts a code-FQN target only — any authored-node target (a
    /// `note` included) is refused — and enforces that the source is a `note`
    /// (a note lives only in the implementation layer).
    #[test]
    fn details_refuses_note_target_and_enforces_note_source() {
        // A code FQN target is exempt (not parsed as an authored node) — the
        // only accepted `details` target shape.
        assert!(
            validate_edge(
                "details",
                "implementation.note.n1",
                "apg.artifacts.write_jsonl_and_reingest"
            )
            .is_ok(),
            "a code FQN details target must be accepted"
        );
        // Every authored-node target — any layer, a `note` included — is
        // refused, naming the kind, source, and target.
        for target in [
            "requirements.stakeholder.sh1",
            "requirements.user.u1",
            "requirements.requirement.r1",
            "requirements.constraint.c1",
            "requirements.note.n2",
            "domain.group.g1",
            "domain.entity.e1",
            "domain.value.v1",
            "domain.service.svc1",
            "domain.constraint.c1",
            "domain.note.n2",
            "solution.system.sys1",
            "solution.container.ct1",
            "solution.component.cp1",
            "solution.person.p1",
            "solution.constraint.c1",
            "solution.note.n2",
            "implementation.constraint.c1",
            "implementation.note.n2",
            "global.constraint.c1",
            "global.note.n2",
        ] {
            let msg = validate_edge("details", "implementation.note.n1", target)
                .unwrap_err()
                .to_string();
            assert!(msg.contains("details"), "must name kind: {msg}");
            assert!(
                msg.contains("implementation.note.n1"),
                "must name source: {msg}"
            );
            assert!(msg.contains(target), "must name target: {msg}");
        }
        // A `note` source is a valid details source (the source check is
        // type-based; `validate_node` confines a note to the implementation
        // layer).
        assert!(
            validate_edge("details", "implementation.note.n1", "apg.main").is_ok(),
            "an implementation-layer note must be a valid details source"
        );
        // A non-note source is refused, naming the kind and source.
        for src in [
            "requirements.requirement.r1",
            "domain.entity.e1",
            "solution.system.sys1",
        ] {
            let msg = validate_edge("details", src, "apg.main")
                .unwrap_err()
                .to_string();
            assert!(msg.contains("details"), "{msg}");
            assert!(msg.contains(src), "{msg}");
        }
    }

    /// A dangling authored endpoint — malformed FQN or unknown layer — is a
    /// write-time error for every matrix kind (SPEC §3.3). Code FQNs only pass
    /// through the exempt endpoints (`implemented-by`/`details` targets).
    #[test]
    fn dangling_authored_endpoint_is_a_write_time_error() {
        // Unknown layer in the source.
        let msg = validate_edge(
            "driven-by",
            "banana.type.name",
            "requirements.requirement.r1",
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("banana"), "{msg}");
        // Unknown layer in the target.
        let msg = validate_edge("driven-by", "domain.service.svc1", "banana.type.name")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("banana"), "{msg}");
        // Malformed FQN (not <layer>.<type>.<name>) on a matrix-kind endpoint.
        let msg = validate_edge(
            "contains",
            "requirements.requirement",
            "requirements.requirement.r1",
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("FQN"), "{msg}");
        // A code FQN in a non-exempt endpoint (driven-by target) is a dangling ref.
        let msg = validate_edge("driven-by", "domain.service.svc1", "apg.main")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("apg.main"), "{msg}");
    }

    /// Anything outside the §3.3 durable list — §5 plan/feedback edges
    /// (`reviews`, `gates`, task verbs) and gibberish — is refused
    /// as an unknown edge kind.
    #[test]
    fn unknown_edge_kind_is_refused() {
        for kind in [
            "reviews", "gates", "creates", "modifies", "deletes", "banana",
        ] {
            let msg = validate_edge(
                kind,
                "requirements.requirement.r1",
                "requirements.requirement.r2",
            )
            .unwrap_err()
            .to_string();
            assert!(msg.contains("unknown edge kind"), "{msg}");
            assert!(msg.contains(kind), "{msg}");
        }
    }

    /// `represents` has exactly the two matrix rows — Actor → User and Person
    /// → Actor; the old User → Entity / Entity → Person hops are refused.
    #[test]
    fn represents_both_rows_and_refuses_tier_skips() {
        assert!(validate_edge("represents", "domain.actor.a1", "requirements.user.u1").is_ok());
        assert!(validate_edge("represents", "solution.person.p1", "domain.actor.a1").is_ok());
        let msg = validate_edge("represents", "requirements.user.u1", "solution.person.p1")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("represents"), "{msg}");
        assert!(msg.contains("requirements.user.u1"), "{msg}");
        assert!(msg.contains("solution.person.p1"), "{msg}");
    }

    /// The batch entry point loops [`validate_edge`] over every edge; any bad
    /// edge in the set fails the whole batch.
    #[test]
    fn validate_edges_batch_loops_validate_edge() {
        let ok: &[(&str, &str, &str)] = &[
            (
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
            ),
            (
                "driven-by",
                "domain.service.svc1",
                "requirements.requirement.r1",
            ),
        ];
        assert!(validate_edges(ok).is_ok());
        let bad: &[(&str, &str, &str)] = &[
            (
                "contains",
                "requirements.requirement.r1",
                "requirements.requirement.r2",
            ),
            ("driven-by", "domain.group.g1", "domain.service.svc1"),
        ];
        let msg = validate_edges(bad).unwrap_err().to_string();
        assert!(msg.contains("driven-by"), "{msg}");
    }

    /// The plain-named domain types are accepted: the catalog's `group`,
    /// `entity`, `value`, `service` (SPEC §3.1 — the cryptic DDD type names
    /// collapse into these; their refusal is covered in
    /// [`type_must_exist_in_its_layer`]). A plain-named node validates
    /// end-to-end with its own type's kind/attribute rule applied.
    #[test]
    fn plain_domain_types_accepted_with_plain_names() {
        let empty = BTreeSet::new();
        // group/value/service need no properties and pass untouched.
        for (node_type, name) in [
            ("group", "order-fulfilment"),
            ("value", "money"),
            ("service", "checkout"),
        ] {
            assert!(
                validate_node(Layer::Domain, node_type, name, &BTreeMap::new(), &empty).is_ok(),
                "plain {node_type} `{name}` must be accepted"
            );
        }
        // Entity is accepted once its required kind is present.
        let props = BTreeMap::from([("kind".to_string(), "entity".to_string())]);
        assert!(validate_node(Layer::Domain, "entity", "customer", &props, &empty).is_ok());
    }

    /// A `requirement` node is the ONE requirement type at every depth (SPEC
    /// §3.1: theme/epic/story/feature are not types — everything is
    /// `requirement`); a four-level requirement tree validates acyclically,
    /// and `contains` between requirement nodes is matrix-legal at any depth.
    #[test]
    fn requirement_tree_at_all_depths_is_one_node_type() {
        let empty = BTreeSet::new();
        let props = BTreeMap::new();
        for pseudo in ["theme", "epic", "story", "feature"] {
            let err = validate_node(Layer::Requirements, pseudo, "x", &props, &empty).unwrap_err();
            assert!(
                err.to_string().contains("does not exist in layer"),
                "{pseudo}: {err}"
            );
        }
        let universe: BTreeSet<(Layer, String, String)> = ["r1", "r2", "r3", "r4"]
            .into_iter()
            .map(|n| {
                (
                    Layer::Requirements,
                    "requirement".to_string(),
                    n.to_string(),
                )
            })
            .collect();
        // Four levels of contains — still a DAG.
        let contains: &[(&str, &str)] = &[
            ("requirements.requirement.r1", "requirements.requirement.r2"),
            ("requirements.requirement.r2", "requirements.requirement.r3"),
            ("requirements.requirement.r3", "requirements.requirement.r4"),
        ];
        assert!(
            validate_trees_acyclic(contains, &universe).is_ok(),
            "a four-level requirement tree must stay acyclic"
        );
        for &(src, dst) in contains {
            assert!(
                validate_edge("contains", src, dst).is_ok(),
                "contains {src} -> {dst} must be matrix-legal"
            );
        }
    }

    /// The spine (SPEC §6) is tier-locked by the matrix: the full legal chain
    /// Stakeholder/User --requires--> Requirement <--driven-by-- Service, and
    /// Component --realises--> Service --implemented-by--> code passes
    /// hop-by-hop; a tier skip is refused.
    #[test]
    fn sequential_spine_is_tier_locked() {
        assert!(
            validate_edge(
                "requires",
                "requirements.stakeholder.owner",
                "requirements.requirement.r1"
            )
            .is_ok()
        );
        assert!(
            validate_edge(
                "driven-by",
                "domain.service.svc1",
                "requirements.requirement.r1"
            )
            .is_ok()
        );
        assert!(
            validate_edge("realises", "solution.component.cmp1", "domain.service.svc1").is_ok()
        );
        assert!(validate_edge("implemented-by", "solution.component.cmp1", "apg.main").is_ok());
        // Tier skips: a Requirement may not realise a Service, and a
        // Service may not driven-by an Entity.
        let msg = validate_edge(
            "realises",
            "requirements.requirement.r1",
            "domain.service.svc1",
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("realises"), "{msg}");
        assert!(msg.contains("requirements.requirement.r1"), "{msg}");
        assert!(msg.contains("domain.service.svc1"), "{msg}");
        let msg = validate_edge("driven-by", "domain.service.svc1", "domain.entity.e1")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("driven-by"), "{msg}");
    }

    /// The §3.3 edge-kind matrix is complete and internally consistent: its
    /// rows cover exactly the two-authored-endpoint kinds (all of
    /// [`EDGE_KINDS`] except the code-exempt `implemented-by`/`details`/
    /// `applies-to`), and every row's source/target type is a real type of its
    /// layer's catalog. `applies-to` is the language-scope kind: an
    /// implementation constraint to a scan Language identity is accepted (a
    /// structural-stream id such as `sh` included), while a non-implementation
    /// source, an authored-node target or another code FQN is refused (every
    /// target must be one of the twenty-five `LANGUAGE_ROOTS`).
    #[test]
    fn edge_kind_matrix_is_complete_and_consistent() {
        let exempt = ["implemented-by", "details", "applies-to"];
        let kinds: BTreeSet<&str> = MATRIX.iter().map(|(k, ..)| *k).collect();
        let expected: BTreeSet<&str> = EDGE_KINDS
            .iter()
            .copied()
            .filter(|k| !exempt.contains(k))
            .collect();
        assert_eq!(
            kinds, expected,
            "matrix rows must cover exactly the non-exempt edge kinds"
        );
        for &(kind, sl, sts, tl, tts) in MATRIX {
            for t in sts {
                assert!(
                    sl.node_types().contains(t),
                    "{kind}: source type `{t}` not in layer {}",
                    sl.layer_dir()
                );
            }
            for t in tts {
                assert!(
                    tl.node_types().contains(t),
                    "{kind}: target type `{t}` not in layer {}",
                    tl.layer_dir()
                );
            }
        }

        // applies-to: an implementation constraint → a scan Language identity,
        // including the structural scanner's stream ids (a `sh` Language root
        // exists in this repo's own graph).
        for lang in ["rust", "go", "ts", "md", "agent", "sh"] {
            assert!(
                validate_edge("applies-to", "implementation.constraint.law", lang).is_ok(),
                "an implementation constraint must bind language `{lang}`"
            );
        }
        // Only an implementation-layer constraint is a valid source.
        for src in [
            "requirements.constraint.law",
            "domain.constraint.law",
            "solution.constraint.law",
            "global.constraint.law",
            "solution.component.cmp1",
        ] {
            let msg = validate_edge("applies-to", src, "rust")
                .unwrap_err()
                .to_string();
            assert!(msg.contains("applies-to"), "must name kind: {msg}");
            assert!(msg.contains(src), "must name source: {msg}");
        }
        // The target must be a bare Language identity — never an authored-node
        // FQN, another code FQN, a structural-stream-rooted FQN, or an id the
        // scan vocabulary does not carry.
        for target in [
            "domain.constraint.law",
            "solution.component.cmp1",
            "apg.main",
            "rust.apg.main",
            "sh.scripts.deploy",
            "python",
        ] {
            let msg = validate_edge("applies-to", "implementation.constraint.law", target)
                .unwrap_err()
                .to_string();
            assert!(msg.contains("applies-to"), "must name kind: {msg}");
            assert!(msg.contains(target), "must name target: {msg}");
        }
    }

    /// Two services that call each other are coupled: their owning groups are
    /// one derived pair — symmetric, nothing stored (SPEC §3.1).
    #[test]
    fn mutual_calls_couple_their_groups() {
        let edges: &[(&str, &str, &str)] = &[
            ("calls", "domain.service.orders", "domain.service.billing"),
            ("calls", "domain.service.billing", "domain.service.orders"),
        ];
        let owner = BTreeMap::from([
            (
                "domain.service.orders".to_string(),
                "domain.group.sales".to_string(),
            ),
            (
                "domain.service.billing".to_string(),
                "domain.group.billing".to_string(),
            ),
        ]);
        let coupled = derive_coupling(edges, &owner);
        assert_eq!(
            coupled,
            BTreeSet::from([(
                "domain.group.billing".to_string(),
                "domain.group.sales".to_string()
            )])
        );
    }

    /// A publisher and a subscriber sharing one event are coupled through the
    /// event medium; the event itself names no coupled group.
    #[test]
    fn publish_subscribe_via_shared_event_couples() {
        let edges: &[(&str, &str, &str)] = &[
            (
                "publishes",
                "domain.service.orders",
                "domain.entity.order-placed",
            ),
            (
                "subscribes",
                "domain.service.shipping",
                "domain.entity.order-placed",
            ),
        ];
        let owner = BTreeMap::from([
            (
                "domain.service.orders".to_string(),
                "domain.group.sales".to_string(),
            ),
            (
                "domain.service.shipping".to_string(),
                "domain.group.fulfilment".to_string(),
            ),
        ]);
        let coupled = derive_coupling(edges, &owner);
        assert_eq!(
            coupled,
            BTreeSet::from([(
                "domain.group.fulfilment".to_string(),
                "domain.group.sales".to_string()
            )])
        );
    }

    /// A calls chain A→B→C couples A and C — coupling is the transitive
    /// closure, every pair in the component.
    #[test]
    fn transitive_call_chain_couples_endpoints() {
        let edges: &[(&str, &str, &str)] = &[
            (
                "calls",
                "domain.service.checkout",
                "domain.service.inventory",
            ),
            (
                "calls",
                "domain.service.inventory",
                "domain.service.payments",
            ),
        ];
        let owner = BTreeMap::from([
            (
                "domain.service.checkout".to_string(),
                "domain.group.storefront".to_string(),
            ),
            (
                "domain.service.inventory".to_string(),
                "domain.group.stock".to_string(),
            ),
            (
                "domain.service.payments".to_string(),
                "domain.group.money".to_string(),
            ),
        ]);
        let coupled = derive_coupling(edges, &owner);
        // All three groups are pairwise coupled (3 unordered pairs).
        assert_eq!(
            coupled,
            BTreeSet::from([
                (
                    "domain.group.money".to_string(),
                    "domain.group.stock".to_string()
                ),
                (
                    "domain.group.money".to_string(),
                    "domain.group.storefront".to_string()
                ),
                (
                    "domain.group.stock".to_string(),
                    "domain.group.storefront".to_string()
                ),
            ])
        );
    }

    /// Two services with no connecting edge chain are NOT coupled —
    /// disconnected components yield no cross-component pair.
    #[test]
    fn unconnected_services_are_not_coupled() {
        let edges: &[(&str, &str, &str)] = &[
            ("calls", "domain.service.orders", "domain.service.billing"),
            ("calls", "domain.service.catalog", "domain.service.search"),
        ];
        let owner = BTreeMap::from([
            (
                "domain.service.orders".to_string(),
                "domain.group.sales".to_string(),
            ),
            (
                "domain.service.billing".to_string(),
                "domain.group.billing".to_string(),
            ),
            (
                "domain.service.catalog".to_string(),
                "domain.group.catalog".to_string(),
            ),
            (
                "domain.service.search".to_string(),
                "domain.group.search".to_string(),
            ),
        ]);
        let coupled = derive_coupling(edges, &owner);
        assert_eq!(
            coupled,
            BTreeSet::from([
                (
                    "domain.group.billing".to_string(),
                    "domain.group.sales".to_string()
                ),
                (
                    "domain.group.catalog".to_string(),
                    "domain.group.search".to_string()
                ),
            ])
        );
    }

    /// Coupling is DERIVED: the result is only group-FQN pairs — no edge
    /// kinds, no flavor values, no coupling node. The context-map flavor rides
    /// on the edge (an attribute the caller keeps), never in the derived
    /// structure.
    #[test]
    fn coupling_is_derived_and_flavor_is_not_structure() {
        let edges: &[(&str, &str, &str)] = &[
            ("calls", "domain.service.orders", "domain.service.billing"),
            (
                "publishes",
                "domain.service.orders",
                "domain.entity.order-placed",
            ),
            (
                "subscribes",
                "domain.service.shipping",
                "domain.entity.order-placed",
            ),
        ];
        let owner = BTreeMap::from([
            (
                "domain.service.orders".to_string(),
                "domain.group.sales".to_string(),
            ),
            (
                "domain.service.billing".to_string(),
                "domain.group.billing".to_string(),
            ),
            (
                "domain.service.shipping".to_string(),
                "domain.group.fulfilment".to_string(),
            ),
        ]);
        let coupled = derive_coupling(edges, &owner);
        // Three groups, all pairwise coupled through the call + the shared
        // event — but as DERIVED pairs, nothing stored.
        assert_eq!(coupled.len(), 3);
        for (a, b) in &coupled {
            // Every endpoint is a group FQN.
            assert!(a.starts_with("domain.group."), "{a}");
            assert!(b.starts_with("domain.group."), "{b}");
            // No flavor (edge attribute) leaks into the derived pair.
            for flavor in ["direct", "published", "translated", "shared", "coevolving"] {
                assert!(!a.contains(flavor), "flavor {flavor} leaked into {a}");
                assert!(!b.contains(flavor), "flavor {flavor} leaked into {b}");
            }
        }
    }

    /// Coupling is derived, never stored as a Group->Group edge: the §3.3
    /// matrix has no coupling row between groups — no coupling verb is an edge
    /// kind, the coupling edges (`calls`/`publishes`/`subscribes`) touch only
    /// Service/Entity, and the one Group->Group row (`contains`) is containment
    /// (nesting), not coupling.
    #[test]
    fn coupling_is_never_a_group_to_group_edge() {
        // No coupling verb is a durable edge kind — coupling is derived, not an
        // edge kind and not a stored artifact.
        for verb in ["couples", "coupled", "coupling", "coupled-to"] {
            assert!(
                !EDGE_KINDS.contains(&verb),
                "`{verb}` must not be an edge kind — coupling is derived, never stored"
            );
        }
        for &(kind, _, sts, _, tts) in MATRIX {
            let src_is_group = sts.contains(&"group");
            let dst_is_group = tts.contains(&"group");
            // The coupling edges never touch a Group endpoint (they are
            // Service->Service / Service->Entity).
            if matches!(kind, "calls" | "publishes" | "subscribes") {
                assert!(
                    !src_is_group && !dst_is_group,
                    "coupling edge `{kind}` must have no Group endpoint"
                );
            }
            // The only Group->Group row is `contains` (nesting).
            if src_is_group && dst_is_group {
                assert_eq!(
                    kind, "contains",
                    "Group->Group must be containment, never `{kind}`"
                );
            }
        }
    }

    /// The context-map flavor (direct/published/translated/shared/coevolving)
    /// is an EDGE attribute — never a node type, never an edge kind. A type
    /// named after a flavor is refused (it is not a catalog type); a flavor
    /// used as an edge kind is refused (unknown kind); the edge verb is
    /// `publishes`, not the flavor `published`.
    #[test]
    fn flavors_are_edge_attributes_never_types_or_kinds() {
        let empty = BTreeSet::new();
        let props = BTreeMap::new();
        for flavor in ["direct", "published", "translated", "shared", "coevolving"] {
            // Not a node type — validate_node refuses a type named after a flavor.
            let err = validate_node(Layer::Domain, flavor, "x", &props, &empty).unwrap_err();
            assert!(
                err.to_string().contains("does not exist in layer"),
                "flavor `{flavor}` as a node type: {err}"
            );
            // Not an edge kind — validate_edge refuses a flavor used as a kind.
            let err = validate_edge(flavor, "domain.service.a", "domain.service.b")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("unknown edge kind"),
                "flavor `{flavor}` as an edge kind: {err}"
            );
        }
        // The edge verb is `publishes`, not the flavor `published`.
        assert!(validate_edge("publishes", "domain.service.a", "domain.entity.e").is_ok());
    }

    /// A global constraint (layer Global) is well-formed on structure alone:
    /// its layer hosts the constraint type and its name is allowlisted, so
    /// `eval_constraint` passes it. Scope is declared by the layer — a global
    /// constraint binds the whole durable spec (R2 /
    /// global.constraint.spec-constraint-scope) — and satisfaction is
    /// review-only (R14): the binary reads neither the prose body nor any
    /// metadata property.
    #[test]
    fn global_constraint_needs_no_attachment() {
        let empty = BTreeSet::new();
        assert!(eval_constraint(Layer::Global, "g1", &BTreeMap::new(), &empty).is_ok());
    }

    /// A local constraint (requirements/domain/solution) is well-formed on
    /// structure alone: its layer hosts the constraint type and its name is
    /// allowlisted. An arbitrary metadata property (such as `owner`) is
    /// IGNORED by `eval_constraint`. Scope is declared by the layer (SPEC §7.1)
    /// and satisfaction is review-only.
    #[test]
    fn local_constraint_with_metadata_is_well_formed() {
        let existing: BTreeSet<(Layer, String, String)> = BTreeSet::from([
            (
                Layer::Requirements,
                "requirement".to_string(),
                "place-order".to_string(),
            ),
            (Layer::Domain, "entity".to_string(), "customer".to_string()),
            (
                Layer::Solution,
                "system".to_string(),
                "payments".to_string(),
            ),
        ]);
        for (layer, target) in [
            (
                Layer::Requirements,
                "requirements.requirement.place-order".to_string(),
            ),
            (Layer::Domain, "domain.entity.customer".to_string()),
            (Layer::Solution, "solution.system.payments".to_string()),
        ] {
            // The metadata value is present but irrelevant: the structure
            // check passes with or without it.
            let props = BTreeMap::from([("owner".to_string(), target.clone())]);
            assert!(
                eval_constraint(layer, "law", &props, &existing).is_ok(),
                "{layer:?} as a constraint must validate on structure"
            );
        }
        // A local constraint without any metadata is equally fine.
        assert!(eval_constraint(Layer::Domain, "law", &BTreeMap::new(), &existing).is_ok());
    }

    /// A `constraint` type is refused in a layer that does not host constraints
    /// (plans); implementation hosts the attach-only pair, so it is NOT refused.
    #[test]
    fn constraint_type_refused_in_a_layer_without_constraints() {
        let empty = BTreeSet::new();
        let props = BTreeMap::new();
        let err = eval_constraint(Layer::Plans, "x", &props, &empty).unwrap_err();
        assert!(err.to_string().contains("does not exist in layer"), "{err}");
        // Implementation hosts note/constraint (attach-only) — a constraint
        // there is a real type.
        assert!(eval_constraint(Layer::Implementation, "x", &props, &empty).is_ok());
    }

    /// Satisfaction is NEVER evaluated: there is no constraint-expression
    /// language, and `eval_constraint` takes no prose input (the prose `body`
    /// is the node-file's top-level field, never read here) and ignores any
    /// metadata property. A constraint whose prose "would fail" — contradictory, or
    /// even expression-looking — still passes structure validation regardless,
    /// because satisfaction is assessed by review only (R14).
    #[test]
    fn satisfaction_is_review_only_never_evaluated() {
        let existing: BTreeSet<(Layer, String, String)> =
            BTreeSet::from([(Layer::Domain, "entity".to_string(), "customer".to_string())]);
        // Contradictory prose (stands in for the top-level `body`) — the binary
        // never reads or evaluates it, and structure validation ignores it.
        let props = BTreeMap::from([
            ("owner".to_string(), "domain.entity.customer".to_string()),
            (
                "body".to_string(),
                "every order has a customer AND every order has no customer".to_string(),
            ),
        ]);
        assert!(eval_constraint(Layer::Domain, "law", &props, &existing).is_ok());
        // A global constraint with expression-looking prose is equally
        // unevaluated.
        let props = BTreeMap::from([(
            "body".to_string(),
            "count(entities) == 0 AND count(entities) > 0".to_string(),
        )]);
        assert!(eval_constraint(Layer::Global, "law", &props, &existing).is_ok());
    }

    /// The FQN builder is the inverse of [`parse_fqn`]: `<layer>.<type>.<name>`,
    /// no project prefix.
    #[test]
    fn fqn_builder_returns_layer_type_name() {
        assert_eq!(
            fqn(Layer::Requirements, "requirement", "place-order"),
            "requirements.requirement.place-order"
        );
        assert_eq!(
            fqn(Layer::Domain, "service", "checkout"),
            "domain.service.checkout"
        );
        assert_eq!(
            fqn(Layer::Global, "constraint", "law"),
            "global.constraint.law"
        );
        // And it is the inverse of parse_fqn.
        let (layer, node_type, name) = parse_fqn("domain.entity.customer").unwrap();
        assert_eq!(fqn(layer, &node_type, &name), "domain.entity.customer");
    }

    /// A fully paired set — A's out `contains -> B` and B's in `contains <-
    /// A`, matching source/kind/target/properties — passes.
    #[test]
    fn paired_in_and_out_edges_pass() {
        let mut a = node("requirements", "requirement", "a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        let mut b = node("requirements", "requirement", "b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));
        assert!(check_edge_pairing(&[a, b]).is_ok());
    }

    /// An out edge in A without the matching in edge in B is an ERROR — the
    /// error names the node, the kind, and the missing counterpart.
    #[test]
    fn out_edge_without_matching_in_edge_errors() {
        let mut a = node("requirements", "requirement", "a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        let b = node("requirements", "requirement", "b");
        let msg = check_edge_pairing(&[a, b]).unwrap_err().to_string();
        assert!(msg.contains("requirements.requirement.a"), "{msg}");
        assert!(msg.contains("contains"), "{msg}");
        assert!(msg.contains("BOTH endpoint files"), "{msg}");
    }

    /// An in edge in B without the matching out edge in A is an ERROR — the
    /// symmetric half of the pairwise rule.
    #[test]
    fn in_edge_without_matching_out_edge_errors() {
        let a = node("requirements", "requirement", "a");
        let mut b = node("requirements", "requirement", "b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));
        let msg = check_edge_pairing(&[a, b]).unwrap_err().to_string();
        assert!(msg.contains("requirements.requirement.b"), "{msg}");
        assert!(msg.contains("contains"), "{msg}");
        assert!(msg.contains("BOTH endpoint files"), "{msg}");
    }

    /// The SAME endpoints but DIFFERENT edge properties is a mismatch — a
    /// match requires identical properties, not merely endpoint existence.
    #[test]
    fn same_endpoints_different_properties_is_a_mismatch() {
        let mut a = node("requirements", "requirement", "a");
        let mut oe = out_edge("contains", "requirements.requirement.b");
        oe.properties
            .insert("flavor".to_string(), "direct".to_string());
        a.out.push(oe);
        let mut b = node("requirements", "requirement", "b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));
        let msg = check_edge_pairing(&[a, b]).unwrap_err().to_string();
        assert!(msg.contains("contains"), "{msg}");
        assert!(msg.contains("properties"), "{msg}");
    }

    /// A fully paired two-node `contains` cycle passes [`check_edge_pairing`]
    /// (both halves present and identical) yet is refused by
    /// [`validate_trees_acyclic`] — pairing checks symmetry, acyclicity
    /// checks the assembled tree.
    #[test]
    fn fully_paired_contains_cycle_passes_pairing_but_fails_acyclicity() {
        let mut a = node("requirements", "requirement", "a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        a.in_edges
            .push(in_edge("contains", "requirements.requirement.b"));
        let mut b = node("requirements", "requirement", "b");
        b.out
            .push(out_edge("contains", "requirements.requirement.a"));
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));
        assert!(check_edge_pairing(&[a, b]).is_ok());

        let universe: BTreeSet<(Layer, String, String)> = BTreeSet::from([
            (
                Layer::Requirements,
                "requirement".to_string(),
                "a".to_string(),
            ),
            (
                Layer::Requirements,
                "requirement".to_string(),
                "b".to_string(),
            ),
        ]);
        let cycle: &[(&str, &str)] = &[
            ("requirements.requirement.a", "requirements.requirement.b"),
            ("requirements.requirement.b", "requirements.requirement.a"),
        ];
        let err = validate_trees_acyclic(cycle, &universe).unwrap_err();
        assert!(err.to_string().contains("cycle"), "{err}");
    }

    /// A dangling authored target — parses as `<layer>.<type>.<name>` but no
    /// such node file exists — is an error, not a silent skip.
    #[test]
    fn dangling_authored_target_errors() {
        let mut a = node("requirements", "requirement", "a");
        a.out
            .push(out_edge("contains", "requirements.requirement.ghost"));
        let msg = check_edge_pairing(&[a]).unwrap_err().to_string();
        assert!(msg.contains("requirements.requirement.ghost"), "{msg}");
    }

    /// A dangling authored source on an in edge is the symmetric error.
    #[test]
    fn dangling_authored_source_errors() {
        let mut b = node("requirements", "requirement", "b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.ghost"));
        let msg = check_edge_pairing(&[b]).unwrap_err().to_string();
        assert!(msg.contains("requirements.requirement.ghost"), "{msg}");
    }

    /// An `implemented-by` out edge to a code FQN (non-parsing target) is NOT
    /// flagged — code endpoints are exempt from the pairwise rule.
    #[test]
    fn implemented_by_to_code_fqn_is_not_flagged() {
        let mut sys = node("solution", "system", "payments");
        sys.out.push(out_edge("implemented-by", "apg.main"));
        assert!(check_edge_pairing(&[sys]).is_ok());
    }

    /// A `details` out edge to a code FQN is NOT flagged — the target is a
    /// code node (no file), so there is only the spec-side half.
    #[test]
    fn details_to_code_fqn_is_not_flagged() {
        let mut n = node("requirements", "note", "n1");
        n.out.push(out_edge(
            "details",
            "apg.artifacts.write_jsonl_and_reingest",
        ));
        assert!(check_edge_pairing(&[n]).is_ok());
    }

    /// A symmetric in edge whose source is a code FQN (non-parsing) is NOT
    /// flagged — the parse-based rule treats code endpoints as exempt in both
    /// directions.
    #[test]
    fn in_edge_from_code_fqn_is_not_flagged() {
        let mut sys = node("solution", "system", "payments");
        sys.in_edges.push(in_edge("implemented-by", "apg.main"));
        assert!(check_edge_pairing(&[sys]).is_ok());
    }

    /// The three-way split (SPEC §4.1): a scanned FQN is Real, a planned-only
    /// FQN is Pending, a FQN in neither universe is Drift.
    #[test]
    fn classify_code_ref_three_ways() {
        let scanned = code_universe(&["apg.layers.validate_edges", "apg.main"]);
        let planned = code_universe(&["apg.layers.ingest_tree"]);
        assert_eq!(
            classify_code_ref("apg.layers.validate_edges", &scanned, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("apg.layers.ingest_tree", &scanned, &planned),
            CodeRefStatus::Pending
        );
        assert_eq!(
            classify_code_ref("apg.layers.gone", &scanned, &planned),
            CodeRefStatus::Drift
        );
    }

    /// The scanned graph is the stronger check: a FQN in BOTH scanned and
    /// planned is Real (it has landed), not Pending.
    #[test]
    fn scanned_wins_over_planned() {
        let scanned = code_universe(&["apg.main"]);
        let planned = code_universe(&["apg.main"]);
        assert_eq!(
            classify_code_ref("apg.main", &scanned, &planned),
            CodeRefStatus::Real
        );
    }

    /// The durable spec stays language-agnostic: an authored target resolves
    /// against a rooted scanned universe (child) and an un-rooted one
    /// (parent), so neither binary depends on the other. A target that is
    /// genuinely absent stays Drift.
    #[test]
    fn code_ref_resolution_tolerates_language_root() {
        let planned: BTreeSet<String> = BTreeSet::new();

        // Bare authored targets, rooted scanned universe.
        let rooted = code_universe(&[
            "rust.apg.main",
            "go.github.com/x/y.Store",
            "java.org.pkg.A",
            "ts.apg-tsfrontend.scanner.collectFile",
            "py.pkg.sub",
            "md./abs/docs",
        ]);
        assert_eq!(
            classify_code_ref("apg.main", &rooted, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("github.com/x/y.Store", &rooted, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("org.pkg.A", &rooted, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("apg-tsfrontend.scanner.collectFile", &rooted, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("pkg.sub", &rooted, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("/abs/docs", &rooted, &planned),
            CodeRefStatus::Real
        );
        // A genuinely-absent target is still Drift.
        assert_eq!(
            classify_code_ref("apg.gone.Nope", &rooted, &planned),
            CodeRefStatus::Drift
        );
        assert!(
            validate_code_refs(&["apg.main", "github.com/x/y.Store"], &rooted, &planned).is_ok()
        );

        // Rooted authored target, un-rooted scanned universe (the parent).
        let bare = code_universe(&["apg.main"]);
        assert_eq!(
            classify_code_ref("rust.apg.main", &bare, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("apg.main", &bare, &planned),
            CodeRefStatus::Real
        );

        // `js` is a tolerated legacy vocabulary entry: the unified frontend now
        // scans every `.js` file under `ts` only (it is no longer produced by
        // `available_languages`), but a `js.`-rooted FQN from an older scan
        // must still strip/tolerate, so `LANGUAGE_ROOTS` keeps it.
        let js_rooted = code_universe(&["js.repo.calc.jsOuter"]);
        assert_eq!(
            classify_code_ref("repo.calc.jsOuter", &js_rooted, &planned),
            CodeRefStatus::Real
        );
        let js_bare = code_universe(&["repo.calc.jsOuter"]);
        assert_eq!(
            classify_code_ref("js.repo.calc.jsOuter", &js_bare, &planned),
            CodeRefStatus::Real
        );
    }

    /// The language-root tolerance admits an authored target ONLY when its
    /// rooted or unrooted identity actually exists in the scanned universe: an
    /// existing form resolves in both directions, while a nonexistent identity
    /// and a double-rooted identity (which strips only one root) stay Drift —
    /// prefix handling never manufactures an identity. A planned target stays
    /// exact-match, with no root tolerance.
    #[test]
    fn code_ref_tolerance_requires_existence() {
        let planned: BTreeSet<String> = BTreeSet::new();
        let rooted = code_universe(&["rust.apg.main"]);
        let bare = code_universe(&["apg.main"]);

        // Existing forms resolve in both directions.
        assert_eq!(
            classify_code_ref("apg.main", &rooted, &planned),
            CodeRefStatus::Real
        );
        assert_eq!(
            classify_code_ref("rust.apg.main", &bare, &planned),
            CodeRefStatus::Real
        );

        // A nonexistent identity is refused in both directions.
        assert_eq!(
            classify_code_ref("apg.gone", &rooted, &planned),
            CodeRefStatus::Drift
        );
        assert_eq!(
            classify_code_ref("rust.apg.gone", &bare, &planned),
            CodeRefStatus::Drift
        );

        // A double-rooted authored FQN strips only one root, so its unrooted
        // identity (`apg.main`) — not the scanned `rust.apg.main` — would have
        // to exist: refused.
        assert_eq!(
            classify_code_ref("rust.rust.apg.main", &rooted, &planned),
            CodeRefStatus::Drift
        );
        // A non-root prefix does not root a bare scanned identity either.
        assert_eq!(
            classify_code_ref("nope.apg.main", &bare, &planned),
            CodeRefStatus::Drift
        );

        // An unrooted FQN that itself starts with a root token + dot still
        // resolves against its `root.`-rooted scanned form.
        let go_rooted = code_universe(&["go.go.uber.org/zap.Func"]);
        assert_eq!(
            classify_code_ref("go.uber.org/zap.Func", &go_rooted, &planned),
            CodeRefStatus::Real
        );
        let agent_rooted = code_universe(&["agent.agent.reviewer"]);
        assert_eq!(
            classify_code_ref("agent.reviewer", &agent_rooted, &planned),
            CodeRefStatus::Real
        );

        // A planned target is exact-match only: rooted spelling is not tolerated.
        let planned_own = code_universe(&["apg.planned"]);
        assert_eq!(
            classify_code_ref("apg.planned", &bare, &planned_own),
            CodeRefStatus::Pending
        );
        assert_eq!(
            classify_code_ref("rust.apg.planned", &bare, &planned_own),
            CodeRefStatus::Drift
        );
    }

    /// `code_identity` strips exactly ONE leading language root — every root in
    /// `LANGUAGE_ROOTS`, a bare FQN unchanged, and only a real `<root>.`
    /// boundary (so `rusty.main` is never mangled). `LANGUAGE_ROOTS` is the
    /// complete `available_languages` vocabulary (twenty-five ids: the code/agent
    /// ids including `cobol`, `sql`, `ps`, `terraform` and `bicep`, plus the
    /// structural streams, `md` included):
    /// `agent` is a member and `agent.<file-stem>` strips to the bare stem
    /// exactly once, and a structural root strips the same way.
    #[test]
    fn code_identity_strips_one_language_root() {
        assert!(
            LANGUAGE_ROOTS.contains(&"agent")
                && LANGUAGE_ROOTS.contains(&"cobol")
                && LANGUAGE_ROOTS.contains(&"sql")
                && LANGUAGE_ROOTS.contains(&"ps")
                && LANGUAGE_ROOTS.contains(&"terraform")
                && LANGUAGE_ROOTS.contains(&"bicep")
                && LANGUAGE_ROOTS.contains(&"sh")
                && LANGUAGE_ROOTS.contains(&"misc")
                && LANGUAGE_ROOTS.contains(&"sln")
                && LANGUAGE_ROOTS.len() == 25,
            "LANGUAGE_ROOTS must carry the twenty-five available_languages ids: {LANGUAGE_ROOTS:?}"
        );
        for root in LANGUAGE_ROOTS {
            assert_eq!(
                code_identity(&format!("{root}.apg.cmd_scan")),
                "apg.cmd_scan",
                "`{root}.` must strip to the bare identity"
            );
        }
        // The agent identity is `agent.<file-stem>`: one root strip, never two.
        assert_eq!(
            code_identity("agent.go-frontend-implementer"),
            "go-frontend-implementer"
        );
        // A structural-scanner root strips exactly once, like a code root.
        assert_eq!(code_identity("sh.something"), "something");
        assert_eq!(code_identity("sh.sh.install"), "sh.install");
        // The `sln` solution root strips exactly once, like any other root.
        assert_eq!(code_identity("sln.something"), "something");
        assert_eq!(code_identity("sln.sln.x"), "sln.x");
        // The PowerShell root strips exactly once, leaving the module path.
        assert_eq!(code_identity("ps.a/b.ps1"), "a/b.ps1");
        assert_eq!(code_identity("apg.cmd_scan"), "apg.cmd_scan");
        assert_eq!(code_identity("/abs/store.go"), "/abs/store.go");
        // ONE root only, and only a real `<root>.` boundary.
        assert_eq!(code_identity("rust.rust.apg.main"), "rust.apg.main");
        assert_eq!(code_identity("rusty.main"), "rusty.main");
        assert_eq!(code_identity("rust"), "rust");
    }

    /// Pending is NOT an error — a planned-only FQN validates Ok (it realizes
    /// once the code lands), never a spec-drift bail.
    #[test]
    fn pending_code_ref_is_not_an_error() {
        let scanned = code_universe(&["apg.main"]);
        let planned = code_universe(&["apg.layers.ingest_tree"]);
        assert!(validate_code_refs(&["apg.layers.ingest_tree"], &scanned, &planned).is_ok());
    }

    /// A batch mixing Real and Pending refs validates Ok; a batch with one
    /// Drift bails naming the offending FQN.
    #[test]
    fn validate_code_refs_ok_on_real_and_pending_errors_on_drift() {
        let scanned = code_universe(&["apg.layers.validate_edges", "apg.main"]);
        let planned = code_universe(&["apg.layers.ingest_tree"]);
        // Real + Pending -> Ok.
        assert!(
            validate_code_refs(
                &["apg.layers.validate_edges", "apg.layers.ingest_tree"],
                &scanned,
                &planned
            )
            .is_ok()
        );
        // One Drift -> Err, naming the FQN.
        let err =
            validate_code_refs(&["apg.main", "apg.layers.gone"], &scanned, &planned).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("spec drift"), "{msg}");
        assert!(msg.contains("apg.layers.gone"), "{msg}");
    }

    /// Transient edges can never reach a committed durable node file: the §5
    /// plan/review/feedback kinds (`reviews`, `gates`) live
    /// ENTIRELY under `.trans` (both halves there) — [`validate_edges`]
    /// refuses them upstream of any durable write, so a durable node
    /// file whose `out` or `in` carries a transient kind is refused at
    /// validation and can never reach a committed file. The full `.trans`-side
    /// pairing (both halves in `.trans`) is the `.trans`-side job — NOT built
    /// here; this asserts only the durable-side refusal gate.
    #[test]
    fn durable_node_file_carrying_a_transient_edge_is_refused() {
        for kind in ["reviews", "gates"] {
            // A durable requirement file carrying the transient kind on an
            // out-edge — the edge is refused as an unknown durable kind.
            let mut a = node("requirements", "requirement", "a");
            a.out.push(out_edge(kind, "requirements.requirement.b"));
            let edges: Vec<(&str, &str, &str)> = a
                .out
                .iter()
                .map(|oe| {
                    (
                        oe.kind.as_str(),
                        "requirements.requirement.a",
                        oe.target.as_str(),
                    )
                })
                .collect();
            let msg = validate_edges(&edges).unwrap_err().to_string();
            assert!(msg.contains("unknown edge kind"), "{kind}: {msg}");
            assert!(msg.contains(kind), "{kind}: {msg}");

            // The same transient kind on an in-edge — equally refused.
            let mut a = node("requirements", "requirement", "a");
            a.in_edges.push(in_edge(kind, "requirements.requirement.b"));
            let edges: Vec<(&str, &str, &str)> = a
                .in_edges
                .iter()
                .map(|ie| {
                    (
                        ie.kind.as_str(),
                        ie.source.as_str(),
                        "requirements.requirement.a",
                    )
                })
                .collect();
            let msg = validate_edges(&edges).unwrap_err().to_string();
            assert!(msg.contains("unknown edge kind"), "{kind}: {msg}");
            assert!(msg.contains(kind), "{kind}: {msg}");
        }
    }

    /// [`ingest_nodes`] is the in-memory core [`ingest_tree`] delegates to:
    /// handed a `Vec<NodeFile>` directly — no disk walk — it
    /// sorts the set, runs the same validation pipeline, and emits one node
    /// record per node plus one edge record per **out**-edge (out is canonical;
    /// the paired in-edge emits nothing). A pairing-inconsistent set (an
    /// out-edge whose other half is absent) is refused, the same
    /// [`check_edge_pairing`] gate `ingest_tree` runs. The scanned/planned
    /// universes are empty and no `implemented-by` target is present, so no
    /// code-ref validation fires.
    #[test]
    fn ingest_nodes_emits_records_for_an_in_memory_node_set() {
        // A paired authored edge: `a` contains `b` (out in a's file, the
        // matching in-edge in b's).
        let mut a = node("requirements", "requirement", "a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        let mut b = node("requirements", "requirement", "b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));

        let empty = BTreeSet::new();
        let records = ingest_nodes(&[a, b], &empty, &empty).expect("a paired set ingests");

        // Two node records (sorted: a then b) + exactly one edge record, from
        // a's out-edge; b's in-edge is verified but never emitted.
        assert_eq!(
            records,
            vec![
                Record::Requirement {
                    fqn: "requirements.requirement.a".to_string(),
                    id: String::new(),
                    title: "a".to_string(),
                    body: String::new(),
                    feature: String::new(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: "requirements.requirement.a".to_string(),
                    to: "requirements.requirement.b".to_string(),
                    properties: NodeProperties::default(),
                },
                Record::Requirement {
                    fqn: "requirements.requirement.b".to_string(),
                    id: String::new(),
                    title: "b".to_string(),
                    body: String::new(),
                    feature: String::new(),
                    properties: NodeProperties::default(),
                },
            ]
        );

        // A pairing-inconsistent set — an out-edge whose matching in-edge is
        // absent from the target's file — is REFUSED, naming the missing half
        // (the same gate `ingest_tree` runs).
        let mut c = node("requirements", "requirement", "c");
        c.out
            .push(out_edge("contains", "requirements.requirement.d"));
        let d = node("requirements", "requirement", "d");
        let msg = ingest_nodes(&[c, d], &empty, &empty)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("requirements.requirement.c"), "{msg}");
        assert!(msg.contains("contains"), "{msg}");
        assert!(msg.contains("BOTH endpoint files"), "{msg}");
    }

    /// Assembled `details` and `implemented-by` code targets are not validated
    /// here: a real or planned target is admitted, and a gone one is tolerated —
    /// the claim edge record is still emitted naming the missing target, so the
    /// graph finalizer can drop it with a diagnostic.
    #[test]
    fn ingest_nodes_tolerates_a_dangling_details_and_implemented_by_target() {
        let scanned = code_universe(&["apg.layers.validate_edges"]);
        let planned = code_universe(&["apg.layers.ingest_tree"]);

        // Real `details` target + planned `implemented-by` target -> admitted.
        let mut note = node("implementation", "note", "n1");
        note.out
            .push(out_edge("details", "apg.layers.validate_edges"));
        let mut component = node("solution", "component", "checkout");
        component
            .out
            .push(out_edge("implemented-by", "apg.layers.ingest_tree"));
        assert!(ingest_nodes(&[note, component], &scanned, &planned).is_ok());

        // Gone `details` target -> tolerated; the claim edge is emitted for the
        // finalizer to drop with a diagnostic naming the missing target.
        let mut gone_details = node("implementation", "note", "n1");
        gone_details
            .out
            .push(out_edge("details", "apg.layers.ghost"));
        let records = ingest_nodes(&[gone_details], &scanned, &planned)
            .expect("a gone `details` target is tolerated");
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::Details { from, to, .. }
                    if from == "implementation.note.n1" && to == "apg.layers.ghost"
            )),
            "{records:?}"
        );

        // Gone `implemented-by` target -> tolerated; the claim edge is emitted.
        let mut gone_impl = node("solution", "component", "checkout");
        gone_impl
            .out
            .push(out_edge("implemented-by", "apg.layers.ghost"));
        let records = ingest_nodes(&[gone_impl], &scanned, &planned)
            .expect("a gone `implemented-by` target is tolerated");
        assert!(
            records.iter().any(|r| matches!(
                r,
                Record::SpecImplementedBy { from, to, .. }
                    if from == "solution.component.checkout" && to == "apg.layers.ghost"
            )),
            "{records:?}"
        );
    }

    /// The in-memory core of the demoted `ingest_tree_produces_node_and_edge_records`
    /// arm: the spine tree yields the three node records at their derived
    /// `<layer>.<type>.<name>` FQNs, the three edge records
    /// (driven-by / realises / implemented-by), and nothing from the in-edge
    /// halves (out is canonical).
    #[test]
    fn ingest_tree_produces_node_and_edge_records() {
        let scanned = code_universe(&["apg.main"]);
        let planned: BTreeSet<String> = BTreeSet::new();
        let records = ingest_nodes(&ingest_spine_tree(), &scanned, &planned).unwrap();

        let has_node = |fqn: &str| {
            records.iter().any(|r| match r {
                Record::Requirement { fqn: f, .. }
                | Record::Service { fqn: f, .. }
                | Record::Component { fqn: f, .. } => f == fqn,
                _ => false,
            })
        };
        assert!(has_node("requirements.requirement.place-order"));
        assert!(has_node("domain.service.checkout"));
        assert!(has_node("solution.component.payments"));
        // Exactly three node records.
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(
                    r,
                    Record::Requirement { .. } | Record::Service { .. } | Record::Component { .. }
                ))
                .count(),
            3
        );
        // The spine edges, out-side only.
        assert!(records.iter().any(|r| matches!(
            r,
            Record::DrivenBy { from, to, .. }
                if from == "domain.service.checkout"
                    && to == "requirements.requirement.place-order"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::Realises { from, to, .. }
                if from == "solution.component.payments" && to == "domain.service.checkout"
        )));
        assert!(records.iter().any(|r| matches!(
            r,
            Record::SpecImplementedBy { from, to, .. }
                if from == "solution.component.payments" && to == "apg.main"
        )));
        // The in-edge halves are never emitted (out is canonical).
        assert!(!records.iter().any(|r| matches!(
            r,
            Record::Realises { from, .. } if from == "domain.service.checkout"
        )));
    }

    /// The in-memory core of the demoted `ingest_tree_pairing_mismatch_errors`
    /// arm: an out-edge in one file without the matching in-edge in the
    /// target's file is an ERROR at ingestion.
    #[test]
    fn ingest_tree_pairing_mismatch_errors() {
        let mut nodes = ingest_spine_tree();
        // Drop the service's in-edge half: the component's `realises` out-edge
        // now dangles.
        nodes[1].in_edges.clear();
        let scanned = code_universe(&["apg.main"]);
        let planned: BTreeSet<String> = BTreeSet::new();
        let err = ingest_nodes(&nodes, &scanned, &planned)
            .unwrap_err()
            .to_string();
        assert!(err.contains("BOTH endpoint files"), "{err}");
    }

    /// The in-memory core of the demoted
    /// `ingest_tree_tolerates_gone_code_ref_and_planned_ingests` arm: a code
    /// target gone from the scanned graph (and not a planned node) is
    /// tolerated at ingestion — the claim edge record is still emitted naming
    /// the missing target, so the graph finalizer drops it with a diagnostic;
    /// a planned-only FQN ingests fine too.
    #[test]
    fn ingest_tree_tolerates_gone_code_ref_and_planned_ingests() {
        let nodes = ingest_spine_tree();
        // `apg.main` is neither scanned nor planned → tolerated; the claim
        // edge is emitted for the finalizer to drop with a diagnostic.
        let scanned = code_universe(&["apg.other"]);
        let planned: BTreeSet<String> = BTreeSet::new();
        let records =
            ingest_nodes(&nodes, &scanned, &planned).expect("a gone code ref is tolerated");
        assert!(records.iter().any(|r| matches!(
            r,
            Record::SpecImplementedBy { from, to, .. }
                if from == "solution.component.payments" && to == "apg.main"
        )));
        // `apg.main` planned (not scanned) → pending, ingests Ok.
        let planned = code_universe(&["apg.main"]);
        let records = ingest_nodes(&nodes, &scanned, &planned).unwrap();
        assert!(records.iter().any(|r| matches!(
            r,
            Record::SpecImplementedBy { from, to, .. }
                if from == "solution.component.payments" && to == "apg.main"
        )));
    }

    /// The in-memory core of the demoted `ingest_tree_refuses_contains_cycles`
    /// arm: SPEC §3.3 "contains trees acyclic" — pairing alone would pass
    /// (both halves of every edge are present), but the acyclicity rule stops
    /// the cycle at ingestion.
    #[test]
    fn ingest_tree_refuses_contains_cycles() {
        let kind = "contains";
        let a_fqn = "requirements.requirement.a";
        let b_fqn = "requirements.requirement.b";
        let mut a = node("requirements", "requirement", "a");
        a.out.push(out_edge(kind, b_fqn));
        a.in_edges.push(in_edge(kind, b_fqn));
        let mut b = node("requirements", "requirement", "b");
        b.out.push(out_edge(kind, a_fqn));
        b.in_edges.push(in_edge(kind, a_fqn));

        let empty: BTreeSet<String> = BTreeSet::new();
        let err = ingest_nodes(&[a, b], &empty, &empty)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cycle"), "{kind}: {err}");
    }

    /// The in-memory core of the demoted
    /// `ingest_tree_requires_publishes_subscribes_targets_to_be_events` arm:
    /// SPEC §3.3 — a `publishes`/`subscribes` target must be an `Entity` with
    /// `kind: event`; a plain entity (or a target whose file lacks the
    /// property) is refused and the event-targeted edge ingests.
    #[test]
    fn ingest_tree_requires_publishes_subscribes_targets_to_be_events() {
        let empty: BTreeSet<String> = BTreeSet::new();
        for kind in ["publishes", "subscribes"] {
            // Entity (kind: event) → ingests.
            let mut svc = node("domain", "service", "checkout");
            svc.out.push(out_edge(kind, "domain.entity.order-placed"));
            let mut event = node("domain", "entity", "order-placed");
            event
                .properties
                .insert(PROP_KIND.to_string(), "event".to_string());
            event
                .in_edges
                .push(in_edge(kind, "domain.service.checkout"));
            assert!(
                ingest_nodes(&[svc, event], &empty, &empty).is_ok(),
                "{kind} -> Entity(kind:event) must ingest"
            );

            // A plain Entity (kind: entity) → refused.
            let mut svc = node("domain", "service", "checkout");
            svc.out.push(out_edge(kind, "domain.entity.orders"));
            let mut plain = node("domain", "entity", "orders");
            plain
                .properties
                .insert(PROP_KIND.to_string(), "entity".to_string());
            plain
                .in_edges
                .push(in_edge(kind, "domain.service.checkout"));
            let err = ingest_nodes(&[svc, plain], &empty, &empty)
                .unwrap_err()
                .to_string();
            assert!(err.contains(kind), "{kind}: {err}");
            assert!(err.contains("event"), "{kind}: {err}");
        }
    }

    /// [`records_for_nodes`] is the **partial-delta record seam**: handed a
    /// `NodeFile` subset whose authored edge counterpart is
    /// deliberately ABSENT (the exact shape [`check_edge_pairing`] rejects), it
    /// performs **no** full-set validation — it succeeds and emits the node
    /// record followed by exactly one record per out-edge (out is canonical).
    /// The validating full path ([`ingest_nodes`]) run on the SAME partial set
    /// still refuses it, pinning the difference between the validating full
    /// path and the non-validating partial seam. The scanned/planned universes
    /// are empty and no `implemented-by` target is present, so no code-ref
    /// validation fires.
    #[test]
    fn records_for_nodes_emits_a_partial_delta_without_full_set_validation() {
        // Node `a` carries two out-edges to `b` and `c`, both deliberately
        // absent from the supplied set (a complete set's `b`/`c` files would
        // carry the matching in-edge). `check_edge_pairing` rejects exactly
        // this shape.
        let mut a = node("requirements", "requirement", "a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        a.out
            .push(out_edge("contains", "requirements.requirement.c"));
        let nodes = vec![a];

        // The partial builder succeeds: node `a`'s record, then exactly one
        // edge record per out-edge, with the right from/to/kind.
        let records =
            records_for_nodes(&nodes).expect("a partial set needs no full-set validation");
        assert_eq!(
            records,
            vec![
                Record::Requirement {
                    fqn: "requirements.requirement.a".to_string(),
                    id: String::new(),
                    title: "a".to_string(),
                    body: String::new(),
                    feature: String::new(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: "requirements.requirement.a".to_string(),
                    to: "requirements.requirement.b".to_string(),
                    properties: NodeProperties::default(),
                },
                Record::Contains {
                    from: "requirements.requirement.a".to_string(),
                    to: "requirements.requirement.c".to_string(),
                    properties: NodeProperties::default(),
                },
            ]
        );

        // The SAME partial set is REFUSED by the validating full path: the
        // full ingest still runs `check_edge_pairing`, so an out-edge whose
        // authored target file is absent is an error there (the dangling
        // authored reference), unlike the non-validating partial seam above.
        let empty = BTreeSet::new();
        let msg = ingest_nodes(&nodes, &empty, &empty)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("requirements.requirement.a"), "{msg}");
        assert!(msg.contains("contains"), "{msg}");
        assert!(msg.contains("no node file supplies it"), "{msg}");
    }

    /// [`records_for_nodes`] carries the authored node's full `properties` map
    /// into the emitted `Record` unchanged: a known key, an
    /// arbitrary key, and an empty-valued key all survive the partial builder
    /// verbatim.
    #[test]
    fn records_for_nodes_round_trips_authored_properties() {
        let mut entity = node("domain", "entity", "order");
        // A known key, an arbitrary key, and an empty-valued key.
        entity
            .properties
            .insert("kind".to_string(), "event".to_string());
        entity
            .properties
            .insert("arbitrary".to_string(), "kept".to_string());
        entity.properties.insert("empty".to_string(), String::new());

        let records =
            records_for_nodes(std::slice::from_ref(&entity)).expect("an in-memory node emits");
        assert_eq!(records.len(), 1);

        // The emitted variant carries the SAME full properties map — no key
        // dropped, no empty value coerced away.
        match &records[0] {
            Record::Entity {
                fqn,
                name,
                body,
                properties,
            } => {
                assert_eq!(fqn.as_str(), "domain.entity.order");
                assert_eq!(name.as_str(), "order");
                assert!(body.is_empty());
                assert_eq!(properties, &entity.properties);
            }
            other => panic!("expected an Entity record, got {other:?}"),
        }
    }

    /// [`properties_json`] / [`properties_from_json`] are exact inverses over
    /// the full properties map: unknown keys and keys carrying an **empty
    /// value** survive the round-trip verbatim, and the canonical encoding is
    /// the sorted-key JSON object.
    #[test]
    fn properties_json_round_trips_unknown_and_empty_valued_keys() {
        let mut properties = NodeProperties::new();
        // A known typed key, an unknown metadata key, and an empty-valued key.
        properties.insert("kind".to_string(), "event".to_string());
        properties.insert("unknown-key".to_string(), "kept".to_string());
        properties.insert("empty".to_string(), String::new());

        let encoded = properties_json(&properties);
        // Canonical: sorted keys, every key emitted (including the empty one).
        assert_eq!(
            encoded,
            r#"{"empty":"","kind":"event","unknown-key":"kept"}"#
        );
        assert_eq!(
            properties_from_json(&encoded).expect("canonical JSON decodes"),
            properties
        );
    }

    /// Equal maps encode to byte-identical canonical strings regardless of
    /// insertion order — [`NodeProperties`] is a [`BTreeMap`], whose iteration
    /// order is sorted, so the encoding is deterministic.
    #[test]
    fn properties_json_is_deterministic_for_equal_maps() {
        let mut a = NodeProperties::new();
        a.insert("z".to_string(), "1".to_string());
        a.insert("a".to_string(), "2".to_string());
        a.insert("m".to_string(), String::new());

        // The same map built in a different insertion order.
        let mut b = NodeProperties::new();
        b.insert("m".to_string(), String::new());
        b.insert("a".to_string(), "2".to_string());
        b.insert("z".to_string(), "1".to_string());

        assert_eq!(a, b);
        assert_eq!(properties_json(&a), properties_json(&b));
        assert_eq!(properties_json(&a), r#"{"a":"2","m":"","z":"1"}"#);
    }

    /// The empty map encodes as the canonical `"{}"`, and both `"{}"` and the
    /// empty (or whitespace-only) column value decode back to the empty map —
    /// the projection's representation of an absent/unset property set.
    #[test]
    fn properties_json_and_from_json_agree_on_the_empty_map() {
        assert_eq!(properties_json(&NodeProperties::new()), "{}");
        assert_eq!(
            properties_from_json("{}").expect("empty object decodes"),
            NodeProperties::new()
        );
        assert_eq!(
            properties_from_json("").expect("empty column decodes to empty"),
            NodeProperties::new()
        );
        assert_eq!(
            properties_from_json("   ").expect("blank column decodes to empty"),
            NodeProperties::new()
        );
    }

    /// [`properties_from_json`] refuses malformed input rather than silently
    /// dropping keys: invalid JSON and valid JSON that is **not** a
    /// `string -> string` object (array, number, `null`, string, non-string
    /// value) are each an `Err`.
    #[test]
    fn properties_from_json_rejects_malformed_and_non_string_maps() {
        for raw in [
            "not json",
            "{",
            "[1,2]",
            "null",
            "42",
            r#""a string""#,
            r#"{"a":1}"#,
            r#"{"a":null}"#,
            r#"{"a":{"b":"c"}}"#,
        ] {
            assert!(
                properties_from_json(raw).is_err(),
                "`{raw}` must be refused"
            );
        }
    }

    /// A complete model passes every whole-model cardinality (SPEC §4/§8.1).
    #[test]
    fn valid_model_satisfies_every_cardinality() {
        let nodes = valid_model();
        let errors = validate_cardinalities(&assembled_of(&nodes), None, Context::Lint);
        assert!(errors.is_empty(), "a complete model must pass: {errors:?}");
    }

    /// A Service has exactly one `contains` owner (SPEC §4.2).
    #[test]
    fn service_must_have_exactly_one_group_owner() {
        let mut multiple = valid_model();
        multiple.push(node("domain", "group", "other"));
        add_out(
            &mut multiple,
            "domain",
            "group",
            "other",
            "contains",
            "domain.service.place-order",
        );
        assert_error(&multiple, "must be contained by exactly one Group");

        let mut unowned = valid_model();
        remove_out(
            &mut unowned,
            "domain",
            "group",
            "ordering",
            "contains",
            "domain.service.place-order",
        );
        assert_error(&unowned, "found 0 `contains` owners");
    }

    /// A Value is owned by exactly one Entity, never by a Group (SPEC §4.2).
    #[test]
    fn value_must_be_owned_by_an_entity_not_a_group() {
        let mut nodes = valid_model();
        remove_out(
            &mut nodes,
            "domain",
            "entity",
            "order",
            "contains",
            "domain.value.order-number",
        );
        add_out(
            &mut nodes,
            "domain",
            "group",
            "ordering",
            "contains",
            "domain.value.order-number",
        );
        assert_error(&nodes, "a Value is owned only by an Entity, never a Group");
    }

    /// A leaf Group contains at least one Service; a Group with subgroups
    /// contains no direct Service/Entity (SPEC §4.2).
    #[test]
    fn group_modes_are_exclusive_and_a_leaf_needs_a_service() {
        let mut empty_leaf = valid_model();
        empty_leaf.push(node("domain", "group", "empty"));
        assert_error(
            &empty_leaf,
            "leaf Group `domain.group.empty` contains no Service",
        );

        let mut mixed = valid_model();
        mixed.push(node("domain", "group", "parent"));
        add_out(
            &mut mixed,
            "domain",
            "group",
            "ordering",
            "contains",
            "domain.group.parent",
        );
        assert_error(
            &mixed,
            "mixes subgroups with direct Service/Entity contents",
        );
    }

    /// Every Entity owns at least one Value (SPEC §4.2).
    #[test]
    fn entity_must_own_a_value() {
        let mut nodes = valid_model();
        remove_out(
            &mut nodes,
            "domain",
            "entity",
            "order",
            "contains",
            "domain.value.order-number",
        );
        assert_error(&nodes, "Entity `domain.entity.order` contains no Value");
    }

    /// Every Service is `driven-by` at least one Requirement (SPEC §3.4).
    #[test]
    fn service_must_be_driven_by_a_requirement() {
        let mut nodes = valid_model();
        for target in [
            "requirements.requirement.place-order",
            "requirements.requirement.refund",
        ] {
            remove_out(
                &mut nodes,
                "domain",
                "service",
                "place-order",
                "driven-by",
                target,
            );
        }
        assert_error(
            &nodes,
            "Service `domain.service.place-order` is `driven-by` no Requirement",
        );
    }

    /// Every Component realises at least one Service (SPEC §4.4).
    #[test]
    fn component_must_realise_a_service() {
        let mut nodes = valid_model();
        remove_out(
            &mut nodes,
            "solution",
            "component",
            "order-handler",
            "realises",
            "domain.service.place-order",
        );
        assert_error(
            &nodes,
            "Component `solution.component.order-handler` realises no Service",
        );
    }

    /// Every Container and Component has exactly one Role (SPEC §4.4).
    #[test]
    fn container_and_component_have_exactly_one_role() {
        let mut container_without = valid_model();
        remove_out(
            &mut container_without,
            "solution",
            "container",
            "order-api",
            "is-role",
            "solution.role.application-service",
        );
        assert_error(
            &container_without,
            "`solution.container.order-api` `is-role` 0 Role(s)",
        );

        let mut component_with_two = valid_model();
        component_with_two.push(node("solution", "role", "other-role"));
        add_out(
            &mut component_with_two,
            "solution",
            "component",
            "order-handler",
            "is-role",
            "solution.role.other-role",
        );
        assert_error(
            &component_with_two,
            "`solution.component.order-handler` `is-role` 2 Role(s)",
        );
    }

    /// A Service may read only Entities in its own leaf Group (SPEC §5).
    #[test]
    fn cross_group_read_is_refused() {
        let mut nodes = valid_model();
        nodes.push(node("domain", "group", "audit"));
        nodes.push(node("domain", "entity", "audit-entry"));
        add_out(
            &mut nodes,
            "domain",
            "group",
            "audit",
            "contains",
            "domain.entity.audit-entry",
        );
        add_out(
            &mut nodes,
            "domain",
            "service",
            "place-order",
            "reads",
            "domain.entity.audit-entry",
        );
        assert_error(
            &nodes,
            "Service `domain.service.place-order` reads Entity `domain.entity.audit-entry` across Group boundaries",
        );
    }

    /// A Service may write only Entities in its own leaf Group (SPEC §5).
    #[test]
    fn cross_group_write_is_refused() {
        let mut nodes = valid_model();
        nodes.push(node("domain", "group", "audit"));
        nodes.push(node("domain", "entity", "audit-entry"));
        add_out(
            &mut nodes,
            "domain",
            "group",
            "audit",
            "contains",
            "domain.entity.audit-entry",
        );
        add_out(
            &mut nodes,
            "domain",
            "service",
            "place-order",
            "writes",
            "domain.entity.audit-entry",
        );
        assert_error(
            &nodes,
            "Service `domain.service.place-order` writes Entity `domain.entity.audit-entry` across Group boundaries",
        );
    }

    /// Containment is acyclic (SPEC §4.2/§4.4).
    #[test]
    fn containments_must_be_acyclic() {
        let mut nodes = valid_model();
        add_out(
            &mut nodes,
            "requirements",
            "requirement",
            "refund",
            "contains",
            "requirements.requirement.place-order",
        );
        assert_error(&nodes, "cycle");
    }

    /// Stakeholder and User each require at least one Requirement, and every
    /// Requirement is rooted directly or through decomposition (SPEC §4.1).
    #[test]
    fn requirements_are_rooted_in_an_upstream_identity() {
        let mut stakeholder_without = valid_model();
        remove_out(
            &mut stakeholder_without,
            "requirements",
            "stakeholder",
            "owner",
            "requires",
            "requirements.requirement.place-order",
        );
        assert_error(
            &stakeholder_without,
            "`requirements.stakeholder.owner` requires no Requirement",
        );

        let mut user_without = valid_model();
        remove_out(
            &mut user_without,
            "requirements",
            "user",
            "customer",
            "requires",
            "requirements.requirement.place-order",
        );
        assert_error(
            &user_without,
            "`requirements.user.customer` requires no Requirement",
        );

        let mut orphan = valid_model();
        orphan.push(node("requirements", "requirement", "orphan"));
        assert_error(
            &orphan,
            "Requirement `requirements.requirement.orphan` is not rooted",
        );
    }

    /// Every Actor represents a User and calls a Service (SPEC §4.1/§4.3).
    #[test]
    fn actor_must_represent_a_user_and_call_a_service() {
        let mut no_user = valid_model();
        remove_out(
            &mut no_user,
            "domain",
            "actor",
            "buyer",
            "represents",
            "requirements.user.customer",
        );
        assert_error(&no_user, "Actor `domain.actor.buyer` represents no User");

        let mut no_service = valid_model();
        remove_out(
            &mut no_service,
            "domain",
            "actor",
            "buyer",
            "calls",
            "domain.service.place-order",
        );
        assert_error(&no_service, "Actor `domain.actor.buyer` calls no Service");
    }

    /// Every Person represents an Actor and uses a Component (SPEC §4.1/§4.4).
    #[test]
    fn person_must_represent_an_actor_and_use_a_component() {
        let mut no_actor = valid_model();
        remove_out(
            &mut no_actor,
            "solution",
            "person",
            "web-customer",
            "represents",
            "domain.actor.buyer",
        );
        assert_error(
            &no_actor,
            "Person `solution.person.web-customer` represents no Actor",
        );

        let mut no_component = valid_model();
        remove_out(
            &mut no_component,
            "solution",
            "person",
            "web-customer",
            "uses",
            "solution.component.order-handler",
        );
        assert_error(
            &no_component,
            "Person `solution.person.web-customer` uses no Component",
        );
    }

    /// A System contains at least one Container, and a Container contains at
    /// least one Component (SPEC §4.4).
    #[test]
    fn solution_containment_minimums_hold() {
        let mut system_without = valid_model();
        remove_out(
            &mut system_without,
            "solution",
            "system",
            "commerce",
            "contains",
            "solution.container.order-api",
        );
        assert_error(
            &system_without,
            "System `solution.system.commerce` contains no Container",
        );

        let mut container_without = valid_model();
        remove_out(
            &mut container_without,
            "solution",
            "container",
            "order-api",
            "contains",
            "solution.component.order-handler",
        );
        assert_error(
            &container_without,
            "Container `solution.container.order-api` contains no Component",
        );
    }

    /// A Component has at most one `implemented-by` claim (SPEC §4.4/§8.2).
    #[test]
    fn component_has_at_most_one_implementation_claim() {
        let mut nodes = valid_model();
        add_out(
            &mut nodes,
            "solution",
            "component",
            "order-handler",
            "implemented-by",
            "apg.main",
        );
        add_out(
            &mut nodes,
            "solution",
            "component",
            "order-handler",
            "implemented-by",
            "apg.layers.validate_edges",
        );
        // A component claims MANY code nodes (SPEC §5.2) — no at-most-one
        // restriction.
        assert!(
            validate_cardinalities(&assembled_of(&nodes), None, Context::Lint).is_empty(),
            "a component may claim many code nodes"
        );
    }

    /// The sole deferred obligation (SPEC §8.2): the same validator permits a
    /// missing Component `implemented-by` claim under `Lint` and refuses
    /// it under `MergeStrength`; one present claim satisfies merge strength.
    #[test]
    fn component_implementation_presence_is_context_dependent() {
        let mut nodes = valid_model();
        let errors = validate_cardinalities(&assembled_of(&nodes), None, Context::Lint);
        assert!(
            errors.is_empty(),
            "a missing claim is deferred under lint: {errors:?}"
        );
        let errors = validate_cardinalities(&assembled_of(&nodes), None, Context::MergeStrength);
        assert!(
            errors
                .iter()
                .any(|e| e.contains("has no `implemented-by` claim")),
            "merge strength must refuse a missing claim: {errors:?}"
        );

        add_out(
            &mut nodes,
            "solution",
            "component",
            "order-handler",
            "implemented-by",
            "apg.main",
        );
        assert!(
            validate_cardinalities(&assembled_of(&nodes), None, Context::MergeStrength).is_empty(),
            "one present claim satisfies merge strength"
        );
    }

    /// Cardinality scope (SPEC §9.2): a scope is cumulative — the selected
    /// tier plus every tier above it in the catalog ladder — so the tiers above
    /// a scope stay fully checked while a tier below it is never judged. The
    /// two tier-crossing coverage rules are supplied by their more concrete
    /// downstream tier and run only when that supplier is in scope:
    /// requirement coverage needs Domain, service realisation needs Solution.
    /// A missing `contains` edge leaving a leaf Group with no Service is a
    /// Domain error reported under Domain, Solution and the all-tier run and
    /// invisible to Requirements; a Requirement with no `driven-by` Service is
    /// reported under Domain, Solution and all-tier and not under Requirements;
    /// a Service realised by no Component is reported under Solution and
    /// all-tier and never under Domain or Requirements.
    #[test]
    fn cardinality_scope_limits_reported_tiers() {
        // Domain-supplied leaf-Group coverage: the tier above the domain scope
        // still checks it, while the requirements scope is below its subject.
        let mut nodes = valid_model();
        remove_out(
            &mut nodes,
            "domain",
            "group",
            "ordering",
            "contains",
            "domain.service.place-order",
        );
        let rule = "leaf Group `domain.group.ordering` contains no Service";
        let all = validate_cardinalities(&assembled_of(&nodes), None, Context::Lint);
        assert!(all.iter().any(|e| e.contains(rule)), "{all:?}");
        let domain =
            validate_cardinalities(&assembled_of(&nodes), Some(Layer::Domain), Context::Lint);
        assert!(domain.iter().any(|e| e.contains(rule)), "{domain:?}");
        let solution =
            validate_cardinalities(&assembled_of(&nodes), Some(Layer::Solution), Context::Lint);
        assert!(
            solution.iter().any(|e| e.contains(rule)),
            "the tiers above a scope stay fully checked: {solution:?}"
        );
        let requirements = validate_cardinalities(
            &assembled_of(&nodes),
            Some(Layer::Requirements),
            Context::Lint,
        );
        assert!(
            requirements.is_empty(),
            "the requirements scope must not report a domain violation: {requirements:?}"
        );

        // Domain-supplied requirement coverage: a Requirement with no
        // `driven-by` Service runs once Domain is in scope, so Requirements
        // alone never reports it.
        let mut nodes = valid_model();
        remove_out(
            &mut nodes,
            "domain",
            "service",
            "place-order",
            "driven-by",
            "requirements.requirement.place-order",
        );
        let rule = "Requirement `requirements.requirement.place-order` is `driven-by` no Service";
        let all = validate_cardinalities(&assembled_of(&nodes), None, Context::Lint);
        assert!(all.iter().any(|e| e.contains(rule)), "{all:?}");
        let domain =
            validate_cardinalities(&assembled_of(&nodes), Some(Layer::Domain), Context::Lint);
        assert!(
            domain.iter().any(|e| e.contains(rule)),
            "the domain scope supplies requirement coverage: {domain:?}"
        );
        let solution =
            validate_cardinalities(&assembled_of(&nodes), Some(Layer::Solution), Context::Lint);
        assert!(
            solution.iter().any(|e| e.contains(rule)),
            "the solution scope still checks the tiers above it: {solution:?}"
        );
        let requirements = validate_cardinalities(
            &assembled_of(&nodes),
            Some(Layer::Requirements),
            Context::Lint,
        );
        assert!(
            !requirements.iter().any(|e| e.contains(rule)),
            "the requirements scope does not supply requirement coverage: {requirements:?}"
        );

        // Solution-supplied service realisation: a Service realised by no
        // Component runs once Solution is in scope, so Domain and Requirements
        // alone never report it.
        let mut nodes = valid_model();
        remove_out(
            &mut nodes,
            "solution",
            "component",
            "order-handler",
            "realises",
            "domain.service.place-order",
        );
        let rule = "Service `domain.service.place-order` is realised by no Component";
        let all = validate_cardinalities(&assembled_of(&nodes), None, Context::Lint);
        assert!(all.iter().any(|e| e.contains(rule)), "{all:?}");
        let solution =
            validate_cardinalities(&assembled_of(&nodes), Some(Layer::Solution), Context::Lint);
        assert!(
            solution.iter().any(|e| e.contains(rule)),
            "the solution scope supplies service realisation: {solution:?}"
        );
        let domain =
            validate_cardinalities(&assembled_of(&nodes), Some(Layer::Domain), Context::Lint);
        assert!(
            !domain.iter().any(|e| e.contains(rule)),
            "the domain scope does not supply service realisation: {domain:?}"
        );
        let requirements = validate_cardinalities(
            &assembled_of(&nodes),
            Some(Layer::Requirements),
            Context::Lint,
        );
        assert!(
            !requirements.iter().any(|e| e.contains(rule)),
            "the requirements scope does not supply service realisation: {requirements:?}"
        );
    }

    // -----------------------------------------------------------------------
    // The three-way node-file merge (`layers::merge`) — pure structural union
    // -----------------------------------------------------------------------

    /// Disjoint changes from both sides are unioned: a body only one side
    /// touched, a property only one side added, and an edge each side added on
    /// its own all survive.
    #[test]
    fn disjoint_changes_from_both_sides_are_unioned() {
        let mut base = node("solution", "component", "order-handler");
        base.properties
            .insert("kind".to_string(), "app".to_string());
        base.out.push(out_edge("realises", "domain.service.base"));
        base.in_edges.push(in_edge("is-role", "solution.role.base"));

        let mut ours = base.clone();
        ours.body = "the ours prose".to_string();
        ours.properties.insert("ours".to_string(), "1".to_string());
        ours.out.push(out_edge("realises", "domain.service.ours"));

        let mut theirs = base.clone();
        theirs
            .properties
            .insert("theirs".to_string(), "2".to_string());
        theirs
            .out
            .push(out_edge("realises", "domain.service.theirs"));
        theirs
            .in_edges
            .push(in_edge("is-role", "solution.role.theirs"));

        let MergeOutcome::Merged(merged) = merge(&base, &ours, &theirs) else {
            panic!("disjoint changes must merge");
        };

        assert_eq!(merged.body, "the ours prose");
        assert_eq!(
            merged.properties,
            BTreeMap::from([
                ("kind".to_string(), "app".to_string()),
                ("ours".to_string(), "1".to_string()),
                ("theirs".to_string(), "2".to_string()),
            ])
        );
        assert_eq!(
            merged.out,
            vec![
                out_edge("realises", "domain.service.base"),
                out_edge("realises", "domain.service.ours"),
                out_edge("realises", "domain.service.theirs"),
            ]
        );
        assert_eq!(
            merged.in_edges,
            vec![
                in_edge("is-role", "solution.role.base"),
                in_edge("is-role", "solution.role.theirs"),
            ]
        );
        assert_eq!(merged.layer, "solution");
        assert_eq!(merged.node_type, "component");
        assert_eq!(merged.name, "order-handler");
    }

    /// A field changed on one side only takes that side, from either
    /// direction, and a field both sides changed identically keeps the common
    /// value.
    #[test]
    fn a_one_sided_change_wins_and_identical_changes_agree() {
        let base = node("requirements", "requirement", "place-order");
        let mut ours = base.clone();
        ours.body = "changed prose".to_string();

        let MergeOutcome::Merged(merged) = merge(&base, &ours, &base) else {
            panic!("a one-sided body change must merge");
        };
        assert_eq!(merged.body, "changed prose");

        let MergeOutcome::Merged(merged) = merge(&base, &base, &ours) else {
            panic!("a one-sided body change must merge from either side");
        };
        assert_eq!(merged.body, "changed prose");

        let MergeOutcome::Merged(merged) = merge(&base, &ours, &ours) else {
            panic!("identical body changes must agree");
        };
        assert_eq!(merged.body, "changed prose");
    }

    /// A body changed on both sides to different values is reported, never
    /// chosen.
    #[test]
    fn a_same_field_body_conflict_is_reported_not_chosen() {
        let base = node("requirements", "requirement", "place-order");
        let mut ours = base.clone();
        ours.body = "left".to_string();
        let mut theirs = base.clone();
        theirs.body = "right".to_string();

        assert_eq!(
            merge(&base, &ours, &theirs),
            MergeOutcome::Conflict(vec!["body".to_string()])
        );
    }

    /// A property key changed on both sides to different values is reported by
    /// key, never chosen; an identical change agrees and a one-sided addition
    /// wins.
    #[test]
    fn a_same_key_property_conflict_is_reported_not_chosen() {
        let mut base = node("domain", "entity", "order");
        base.properties
            .insert("kind".to_string(), "entity".to_string());
        let mut ours = base.clone();
        ours.properties
            .insert("kind".to_string(), "event".to_string());
        ours.properties.insert("ours".to_string(), "1".to_string());
        let mut theirs = base.clone();
        theirs
            .properties
            .insert("kind".to_string(), "event".to_string());

        let MergeOutcome::Merged(merged) = merge(&base, &ours, &theirs) else {
            panic!("an identical property change must agree");
        };
        assert_eq!(merged.properties["kind"], "event");
        assert_eq!(merged.properties["ours"], "1");

        theirs
            .properties
            .insert("kind".to_string(), "value".to_string());
        assert_eq!(
            merge(&base, &ours, &theirs),
            MergeOutcome::Conflict(vec!["properties.kind".to_string()])
        );
    }

    /// The identity (`layer`/`type`/`name`) must agree across all three sides;
    /// a renamed or retyped side is a conflict.
    #[test]
    fn identity_disagreement_is_a_conflict() {
        let base = node("solution", "component", "order-handler");

        let mut renamed = base.clone();
        renamed.name = "renamed".to_string();
        assert_eq!(
            merge(&base, &base, &renamed),
            MergeOutcome::Conflict(vec!["name".to_string()])
        );

        let mut retyped = base.clone();
        retyped.node_type = "container".to_string();
        assert_eq!(
            merge(&base, &base, &retyped),
            MergeOutcome::Conflict(vec!["type".to_string()])
        );
    }

    /// Edges are keyed by `(kind, endpoint)`: the same kind with distinct
    /// endpoints and the same endpoint with distinct kinds are separate edges
    /// that all survive, while the same key on both sides unites into one.
    #[test]
    fn edges_are_keyed_by_kind_and_endpoint_and_unite() {
        let base = node("solution", "container", "api-container");

        let mut ours = base.clone();
        ours.out.push(out_edge("calls", "domain.service.a"));
        ours.out.push(out_edge("uses", "domain.service.a"));

        let mut theirs = base.clone();
        theirs.out.push(out_edge("calls", "domain.service.b"));
        theirs.out.push(out_edge("calls", "domain.service.a"));

        let MergeOutcome::Merged(merged) = merge(&base, &ours, &theirs) else {
            panic!("distinct edge keys must unite");
        };
        assert_eq!(
            merged.out,
            vec![
                out_edge("calls", "domain.service.a"),
                out_edge("calls", "domain.service.b"),
                out_edge("uses", "domain.service.a"),
            ]
        );
    }

    /// Two different property sets on the same edge key are a conflict, and the
    /// field label names the edge by kind and endpoint (out and in alike).
    #[test]
    fn an_edge_property_conflict_names_the_edge_by_kind_and_endpoint() {
        let base = node("solution", "container", "api-container");

        let mut ours = base.clone();
        let mut left = out_edge("calls", "domain.service.a");
        left.properties
            .insert("flavor".to_string(), "left".to_string());
        ours.out.push(left);
        let mut theirs = base.clone();
        let mut right = out_edge("calls", "domain.service.a");
        right
            .properties
            .insert("flavor".to_string(), "right".to_string());
        theirs.out.push(right);

        assert_eq!(
            merge(&base, &ours, &theirs),
            MergeOutcome::Conflict(vec!["out.calls->domain.service.a".to_string()])
        );

        let mut ours_in = base.clone();
        let mut left = in_edge("is-role", "solution.role.ops");
        left.properties
            .insert("flavor".to_string(), "left".to_string());
        ours_in.in_edges.push(left);
        let mut theirs_in = base.clone();
        let mut right = in_edge("is-role", "solution.role.ops");
        right
            .properties
            .insert("flavor".to_string(), "right".to_string());
        theirs_in.in_edges.push(right);

        assert_eq!(
            merge(&base, &ours_in, &theirs_in),
            MergeOutcome::Conflict(vec!["in.is-role<-solution.role.ops".to_string()])
        );
    }

    /// The merged node is canonical: the same three-way change supplied in a
    /// different input order serializes byte-identically, edges in
    /// `(kind, endpoint)` order and properties in key order.
    #[test]
    fn the_merged_node_is_canonical() {
        let mut base = node("solution", "component", "order-handler");
        base.out.push(out_edge("realises", "domain.service.b"));
        base.out.push(out_edge("calls", "domain.service.a"));
        base.properties.insert("z".to_string(), "last".to_string());
        base.properties.insert("a".to_string(), "first".to_string());

        let mut ours = base.clone();
        ours.out.push(out_edge("uses", "domain.entity.order"));
        ours.properties
            .insert("m".to_string(), "middle".to_string());

        // The same fixture with every backing order reversed/rebuilt.
        let mut scrambled_base = base.clone();
        scrambled_base.out.reverse();
        scrambled_base.properties = BTreeMap::from([
            ("a".to_string(), "first".to_string()),
            ("z".to_string(), "last".to_string()),
        ]);
        let mut scrambled_ours = ours.clone();
        scrambled_ours.out.reverse();

        let MergeOutcome::Merged(merged) = merge(&base, &ours, &base) else {
            panic!("canonical fixture must merge");
        };
        let MergeOutcome::Merged(scrambled) =
            merge(&scrambled_base, &scrambled_ours, &scrambled_base)
        else {
            panic!("scrambled canonical fixture must merge");
        };
        assert_eq!(merged, scrambled);
        assert_eq!(
            serde_json::to_string(&merged).expect("a node file always serializes"),
            serde_json::to_string(&scrambled).expect("a node file always serializes")
        );

        assert_eq!(
            merged.out,
            vec![
                out_edge("calls", "domain.service.a"),
                out_edge("realises", "domain.service.b"),
                out_edge("uses", "domain.entity.order"),
            ]
        );
        assert_eq!(
            merged.properties.keys().collect::<Vec<_>>(),
            vec!["a", "m", "z"]
        );
    }

    /// A one-sided edge add wins from either side, an identical add from both
    /// sides yields one copy, and an edge removed by one side (or both) is gone.
    #[test]
    fn one_sided_edge_adds_and_removes_are_taken_from_either_side() {
        let base = node("solution", "component", "order-handler");

        let mut added = base.clone();
        added.out.push(out_edge("realises", "domain.service.ours"));
        added
            .in_edges
            .push(in_edge("is-role", "solution.role.ours"));

        for (label, outcome) in [
            ("ours", merge(&base, &added, &base)),
            ("theirs", merge(&base, &base, &added)),
        ] {
            let MergeOutcome::Merged(merged) = outcome else {
                panic!("a one-sided edge add ({label}) must merge");
            };
            assert_eq!(
                merged.out,
                vec![out_edge("realises", "domain.service.ours")]
            );
            assert_eq!(
                merged.in_edges,
                vec![in_edge("is-role", "solution.role.ours")]
            );
        }

        let MergeOutcome::Merged(merged) = merge(&base, &added, &added) else {
            panic!("identical edge adds must agree");
        };
        assert_eq!(
            merged.out,
            vec![out_edge("realises", "domain.service.ours")]
        );
        assert_eq!(
            merged.in_edges,
            vec![in_edge("is-role", "solution.role.ours")]
        );

        let mut with_edges = base.clone();
        with_edges
            .out
            .push(out_edge("realises", "domain.service.base"));
        with_edges.out.push(out_edge("uses", "domain.entity.order"));
        with_edges
            .in_edges
            .push(in_edge("is-role", "solution.role.base"));

        let mut removed = with_edges.clone();
        removed.out.retain(|e| e.target != "domain.service.base");
        removed
            .in_edges
            .retain(|e| e.source != "solution.role.base");

        for (label, outcome) in [
            ("ours", merge(&with_edges, &removed, &with_edges)),
            ("theirs", merge(&with_edges, &with_edges, &removed)),
        ] {
            let MergeOutcome::Merged(merged) = outcome else {
                panic!("a one-sided edge removal ({label}) must merge");
            };
            assert_eq!(merged.out, vec![out_edge("uses", "domain.entity.order")]);
            assert!(merged.in_edges.is_empty());
        }

        let MergeOutcome::Merged(merged) = merge(&with_edges, &removed, &removed) else {
            panic!("identical edge removals must agree");
        };
        assert_eq!(merged.out, vec![out_edge("uses", "domain.entity.order")]);
        assert!(merged.in_edges.is_empty());
    }

    /// Removing an edge on one side while the other side changes its properties
    /// is a conflict named by the edge's kind and endpoint, out and in alike.
    #[test]
    fn removal_against_a_property_change_conflicts_naming_the_edge() {
        let base = node("solution", "container", "api-container");

        let make_out = |flavor: Option<&str>| {
            let mut edge = out_edge("calls", "domain.service.a");
            if let Some(flavor) = flavor {
                edge.properties
                    .insert("flavor".to_string(), flavor.to_string());
            }
            edge
        };
        let make_in = |flavor: Option<&str>| {
            let mut edge = in_edge("is-role", "solution.role.ops");
            if let Some(flavor) = flavor {
                edge.properties
                    .insert("flavor".to_string(), flavor.to_string());
            }
            edge
        };

        let mut base_out = base.clone();
        base_out.out.push(make_out(Some("base")));
        let mut changed_out = base.clone();
        changed_out.out.push(make_out(Some("changed")));
        for (label, outcome) in [
            ("ours removes", merge(&base_out, &base, &changed_out)),
            ("theirs removes", merge(&base_out, &changed_out, &base)),
        ] {
            assert_eq!(
                outcome,
                MergeOutcome::Conflict(vec!["out.calls->domain.service.a".to_string()]),
                "{label}"
            );
        }

        let mut base_in = base.clone();
        base_in.in_edges.push(make_in(Some("base")));
        let mut changed_in = base.clone();
        changed_in.in_edges.push(make_in(Some("changed")));
        for (label, outcome) in [
            ("ours removes", merge(&base_in, &base, &changed_in)),
            ("theirs removes", merge(&base_in, &changed_in, &base)),
        ] {
            assert_eq!(
                outcome,
                MergeOutcome::Conflict(vec!["in.is-role<-solution.role.ops".to_string()]),
                "{label}"
            );
        }
    }

    /// The add/add merge over an empty same-identity base unions the disjoint
    /// fields each side added and reports a shared key added differently as a
    /// conflict rather than choosing one side.
    #[test]
    fn an_empty_base_add_add_merge_unions_disjoint_fields_and_conflicts_on_a_shared_key() {
        let base = node("domain", "service", "place-order");
        assert!(base.body.is_empty());
        assert!(base.properties.is_empty());
        assert!(base.out.is_empty());
        assert!(base.in_edges.is_empty());

        let mut ours = base.clone();
        ours.body = "the ours prose".to_string();
        ours.properties.insert("ours".to_string(), "1".to_string());
        ours.out
            .push(out_edge("driven-by", "requirements.requirement.ours"));

        let mut theirs = base.clone();
        theirs
            .properties
            .insert("theirs".to_string(), "2".to_string());
        theirs
            .out
            .push(out_edge("driven-by", "requirements.requirement.theirs"));

        let MergeOutcome::Merged(merged) = merge(&base, &ours, &theirs) else {
            panic!("disjoint add/add fields must merge over an empty base");
        };
        assert_eq!(merged.body, "the ours prose");
        assert_eq!(
            merged.properties,
            BTreeMap::from([
                ("ours".to_string(), "1".to_string()),
                ("theirs".to_string(), "2".to_string()),
            ])
        );
        assert_eq!(
            merged.out,
            vec![
                out_edge("driven-by", "requirements.requirement.ours"),
                out_edge("driven-by", "requirements.requirement.theirs"),
            ]
        );
        assert_eq!(merged.layer, "domain");
        assert_eq!(merged.node_type, "service");
        assert_eq!(merged.name, "place-order");

        // Both sides adding the identical body text agrees.
        let mut same_body = theirs.clone();
        same_body.body = "the ours prose".to_string();
        let MergeOutcome::Merged(merged) = merge(&base, &ours, &same_body) else {
            panic!("an identical body add over an empty base must agree");
        };
        assert_eq!(merged.body, "the ours prose");

        // Both sides adding the same property key differently conflicts.
        let mut clash = theirs.clone();
        clash.properties.insert("ours".to_string(), "9".to_string());
        assert_eq!(
            merge(&base, &ours, &clash),
            MergeOutcome::Conflict(vec!["properties.ours".to_string()])
        );

        // Both sides adding different body text over the empty base conflicts.
        let mut prose = theirs.clone();
        prose.body = "the theirs prose".to_string();
        assert_eq!(
            merge(&base, &ours, &prose),
            MergeOutcome::Conflict(vec!["body".to_string()])
        );
    }

    /// [`write_node`]'s pre-I/O refusal decision table: the layer lookup over
    /// [`Layer::ALL`] refuses an unknown layer, and the storage policy refuses
    /// the transient plans layer — both before the name allowlist and before
    /// any filesystem write.
    #[test]
    fn write_node_refusal_table_unknown_layer_and_plans_transience() {
        let apg_root = std::path::Path::new("/apg-unit-root-must-never-be-written");
        for (layer, name, expected) in [
            ("bogus", "valid-name", "unknown layer `bogus`"),
            (
                "plans",
                "valid-name",
                "layer `plans` is transient (apg/.trans/plans/) — not a durable node-file layer",
            ),
            // Both refusals precede the name allowlist check.
            ("plans", "Not_A_Name", "layer `plans` is transient"),
            ("bogus", "Not_A_Name", "unknown layer `bogus`"),
        ] {
            let node = node(layer, "requirement", name);
            let err = write_node(apg_root, &node)
                .expect_err("a refusal row must not write a file")
                .to_string();
            assert!(
                err.contains(expected),
                "layer={layer} name={name}: expected `{expected}`, got `{err}`"
            );
        }
    }

    /// [`render_node`] → serde parse is a full node-file round-trip:
    /// layer/type/name/body/properties/out/in all survive, with metadata
    /// properties stored verbatim as non-identity in the same row.
    #[test]
    fn render_node_round_trips_the_whole_node_file() {
        let mut full = node("domain", "entity", "order");
        full.body = "the order entity".to_string();
        // A known key, an unknown metadata key and an empty-valued key.
        full.properties
            .insert("kind".to_string(), "event".to_string());
        full.properties
            .insert("short-id".to_string(), "42".to_string());
        full.properties.insert("empty".to_string(), String::new());
        full.out.push(out_edge(
            "driven-by",
            "requirements.requirement.place-order",
        ));
        full.in_edges
            .push(in_edge("reads", "domain.service.checkout"));

        for node in [full, node("global", "constraint", "law")] {
            let rendered = render_node(&node).expect("a node file renders");
            let parsed: serde_json::Value =
                serde_json::from_str(&rendered).expect("rendered node is JSON");
            let object = parsed.as_object().expect("a node file is a JSON object");
            assert!(object.contains_key("type"), "wire key `type`: {rendered}");
            assert!(object.contains_key("in"), "wire key `in`: {rendered}");
            let round_tripped: NodeFile =
                serde_json::from_str(&rendered).expect("rendered node parses back");
            assert_eq!(round_tripped, node);
        }
    }
}

/// A pure in-memory projection double for the `layers` int rows: the two
/// relational views the DB merge produces — node rows keyed `(label, fqn)`
/// (kept as a Vec so a duplicate row is observable) and edge rows keyed
/// `(table, from, to)` (a set). Applying a delta is the DB merge's two steps:
/// DETACH-delete every named FQN (its node row and every incident edge), then
/// MERGE each node/edge record of the delta (a node MERGE replaces its row, so
/// the row list shows no duplicate). No database, filesystem or git I/O.
#[derive(Clone, Default)]
struct MemProjection {
    node_rows: Vec<(String, String)>,
    edge_rows: BTreeSet<(String, String, String)>,
}

impl MemProjection {
    fn new() -> Self {
        Self::default()
    }

    fn apply(&mut self, delete_fqns: &BTreeSet<String>, records: &[Record]) {
        self.node_rows.retain(|(_, f)| !delete_fqns.contains(f));
        self.edge_rows
            .retain(|(_, from, to)| !delete_fqns.contains(from) && !delete_fqns.contains(to));
        for record in records {
            if let Some((label, fqn)) = crate::artifacts::node_label_fqn(record) {
                self.node_rows.retain(|(l, f)| !(l == label && f == fqn));
                self.node_rows.push((label.to_string(), fqn.to_string()));
            }
            if let Some((table, from, to, _)) = crate::artifacts::edge_merge(record) {
                self.edge_rows
                    .insert((table.to_string(), from.to_string(), to.to_string()));
            }
        }
    }

    fn has_node(&self, label: &str, fqn: &str) -> bool {
        self.node_rows.iter().any(|(l, f)| l == label && f == fqn)
    }

    fn has_edge(&self, table: &str, from: &str, to: &str) -> bool {
        self.edge_rows
            .contains(&(table.to_string(), from.to_string(), to.to_string()))
    }
}

/// The apply closure a `write_project_with_sink` row drives: validate the
/// change over the sink's node base against the caller-supplied code universes,
/// apply the projection delta (the changed FQNs deleted, then the durable
/// records plus any transient records re-merged) to the in-memory projection
/// double, and hand the durable step the writes (no deletes).
fn apply_write_delta(
    root: &std::path::Path,
    route: &dyn WriteSink,
    writes: &[NodeFile],
    scanned: &BTreeSet<String>,
    planned: &BTreeSet<String>,
    transient: &[Record],
    projection: &std::rc::Rc<std::cell::RefCell<MemProjection>>,
) -> anyhow::Result<crate::session::durable::PendingWrite> {
    let base = route.read_existing_nodes(root)?;
    validate_change_over(root, &base, writes, &[], scanned, planned)?;
    let mut records = records_for_nodes(writes)?;
    records.extend(transient.iter().cloned());
    let delete_fqns: BTreeSet<String> = writes
        .iter()
        .map(|n| fqn(layer_of(&n.layer), &n.node_type, &n.name))
        .collect();
    let projection = projection.clone();
    route.apply_projection(&delete_fqns, &records, &|fqns, recs| {
        projection.borrow_mut().apply(fqns, recs);
        Ok(())
    })?;
    Ok(crate::session::durable::PendingWrite {
        apg_root: root.to_path_buf(),
        writes: writes.to_vec(),
        deletes: Vec::new(),
    })
}

/// A pure stand-in for the session's `query_rows` seam, answering
/// [`crate::artifacts::probe::seed_authored_identity_with`]'s authored-digest reads
/// from the in-memory projection: the `Feedback` node-table rows and the
/// `Feedback -[:Reviews]-> Struct` pair come from the projected rows (with the
/// Feedback record's fields), every other table/pair answers empty. No
/// database, filesystem, git or process I/O.
fn projected_authored_rows<'a>(
    projection: &'a MemProjection,
    records: &'a [Record],
) -> impl Fn(&str) -> anyhow::Result<crate::session::server::QueryRows> + 'a {
    move |cypher| {
        // The alias list the digest asks for (`... AS c0, ...` / `... AS
        // from_fqn, ... AS to_fqn`), so the fake rows carry the names it reads.
        let aliases: Vec<String> = cypher
            .split(" AS ")
            .skip(1)
            .filter_map(|part| part.split([',', ' ']).next().map(str::to_string))
            .collect();
        if cypher.starts_with("MATCH (n:Feedback) RETURN ") {
            let rows: Vec<serde_json::Map<String, serde_json::Value>> = projection
                .node_rows
                .iter()
                .filter(|(label, _)| label == "Feedback")
                .filter_map(|(_, fqn)| {
                    let Record::Feedback {
                        body,
                        status,
                        disposition,
                        ..
                    } = records
                        .iter()
                        .find(|r| matches!(r, Record::Feedback { fqn: f, .. } if f == fqn))?
                    else {
                        return None;
                    };
                    let mut row = serde_json::Map::new();
                    for (alias, value) in aliases.iter().zip([
                        fqn.as_str(),
                        body.as_str(),
                        status.as_str(),
                        disposition.as_str(),
                    ]) {
                        row.insert(alias.clone(), serde_json::Value::String(value.to_string()));
                    }
                    Some(row)
                })
                .collect();
            return Ok((aliases, rows));
        }
        if cypher.starts_with("MATCH (a:Feedback)-[:Reviews]->(b:Struct) ") {
            let rows: Vec<serde_json::Map<String, serde_json::Value>> = projection
                .edge_rows
                .iter()
                .filter(|(table, from, to)| {
                    table == "Reviews"
                        && projection.has_node("Feedback", from)
                        && projection.has_node("Struct", to)
                })
                .map(|(_, from, to)| {
                    let mut row = serde_json::Map::new();
                    for (alias, value) in aliases.iter().zip([from.as_str(), to.as_str()]) {
                        row.insert(alias.clone(), serde_json::Value::String(value.to_string()));
                    }
                    row
                })
                .collect();
            return Ok((aliases, rows));
        }
        Ok((Vec::new(), Vec::new()))
    }
}

mod int {
    use super::*;
    use crate::session::durable::PendingWrite;

    /// The write funnel itself — not only [`check_edge_pairing`] in isolation —
    /// refuses an assembled post-mutation set whose authored `calls` out half
    /// names a target no node file supplies. A `contains` target would be caught
    /// earlier by the acyclicity rule, so the reproducer is a `calls` pair; the
    /// refusal must be the pairing one, before anything is written and
    /// committed.
    #[test]
    fn validate_change_over_refuses_a_dangling_authored_calls_pair() {
        let base = vec![node("domain", "actor", "clerk")];
        // The same actor, now calling a service no node file supplies.
        let mut dangling = node("domain", "actor", "clerk");
        dangling.out.push(out_edge("calls", "domain.service.ghost"));
        let none = BTreeSet::new();

        let msg = validate_change_over(
            std::path::Path::new(""),
            &base,
            &[dangling],
            &[],
            &none,
            &none,
        )
        .unwrap_err()
        .to_string();

        assert!(
            msg.contains(
                "the target is an authored node but no node file supplies it (dangling authored reference)"
            ),
            "{msg}"
        );
        assert!(msg.contains("domain.service.ghost"), "{msg}");
        assert!(msg.contains("calls"), "{msg}");
    }

    /// The same funnel admits the paired counterpart: the actor's `calls` out
    /// half beside the service's matching in half — so the refusal above is the
    /// dangling target, not the funnel refusing every `calls` change.
    #[test]
    fn validate_change_over_admits_a_fully_paired_calls_change() {
        let mut actor = node("domain", "actor", "clerk");
        actor.out.push(out_edge("calls", "domain.service.checkout"));
        let mut service = node("domain", "service", "checkout");
        service
            .in_edges
            .push(in_edge("calls", "domain.actor.clerk"));
        let none = BTreeSet::new();

        assert!(
            validate_change_over(
                std::path::Path::new(""),
                &[],
                &[actor, service],
                &[],
                &none,
                &none
            )
            .is_ok()
        );
    }

    /// Every assembled `details` and `implemented-by` code target is
    /// classified against the scanned and planned code universes: a real or
    /// planned identity is admitted, while a gone one is refused before
    /// anything is written, naming the FQN.
    #[test]
    fn validate_change_over_classifies_details_and_implemented_by_code_targets() {
        let scanned = code_universe(&["apg.layers.validate_edges"]);
        let planned = code_universe(&["apg.layers.ingest_tree"]);

        let mut note = node("implementation", "note", "n1");
        note.out
            .push(out_edge("details", "apg.layers.validate_edges"));
        let mut component = node("solution", "component", "checkout");
        component
            .out
            .push(out_edge("implemented-by", "apg.layers.ingest_tree"));

        // Real `details` target + planned `implemented-by` target -> admitted.
        assert!(
            validate_change_over(
                std::path::Path::new(""),
                &[],
                &[note, component],
                &[],
                &scanned,
                &planned,
            )
            .is_ok()
        );

        // The symmetric split: planned `details` + real `implemented-by` ->
        // admitted.
        let mut pending_details = node("implementation", "note", "n2");
        pending_details
            .out
            .push(out_edge("details", "apg.layers.ingest_tree"));
        let mut real_impl = node("solution", "component", "checkout");
        real_impl
            .out
            .push(out_edge("implemented-by", "apg.layers.validate_edges"));
        assert!(
            validate_change_over(
                std::path::Path::new(""),
                &[],
                &[pending_details, real_impl],
                &[],
                &scanned,
                &planned,
            )
            .is_ok()
        );

        // A language-rooted scanned universe still classifies the bare
        // authored target Real.
        let rooted = code_universe(&["rust.apg.layers.validate_edges"]);
        let mut rooted_note = node("implementation", "note", "n1");
        rooted_note
            .out
            .push(out_edge("details", "apg.layers.validate_edges"));
        assert!(
            validate_change_over(
                std::path::Path::new(""),
                &[],
                &[rooted_note],
                &[],
                &rooted,
                &BTreeSet::new(),
            )
            .is_ok()
        );

        // Gone `details` target -> refused, naming the FQN.
        let mut gone_details = node("implementation", "note", "n1");
        gone_details
            .out
            .push(out_edge("details", "apg.layers.ghost"));
        let msg = validate_change_over(
            std::path::Path::new(""),
            &[],
            &[gone_details],
            &[],
            &scanned,
            &planned,
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("apg.layers.ghost"), "{msg}");

        // Gone `implemented-by` target -> refused, naming the FQN.
        let mut gone_impl = node("solution", "component", "checkout");
        gone_impl
            .out
            .push(out_edge("implemented-by", "apg.layers.ghost"));
        let msg = validate_change_over(
            std::path::Path::new(""),
            &[],
            &[gone_impl],
            &[],
            &scanned,
            &planned,
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("apg.layers.ghost"), "{msg}");
    }

    /// A change that drops a gone `details` or `implemented-by` claim is
    /// admitted even while an untouched dangling claim remains in the base:
    /// only the written nodes' code targets are checked, so reconciling one
    /// claim is not blocked by another claim the change leaves alone. A
    /// change that still writes a gone FQN is refused, naming it.
    #[test]
    fn validate_change_over_admits_dropping_a_gone_code_claim() {
        let scanned = code_universe(&["apg.layers.validate_edges"]);
        let planned = BTreeSet::new();

        // An untouched gone claim stays in the base throughout.
        let mut stale = node("implementation", "note", "stale");
        stale.out.push(out_edge("details", "apg.layers.still-gone"));
        // Two more claims name gone code; the change overwrites each node
        // without its claim.
        let mut stale_details = node("implementation", "note", "n1");
        stale_details
            .out
            .push(out_edge("details", "apg.layers.gone-details"));
        let mut stale_impl = node("solution", "component", "checkout");
        stale_impl
            .out
            .push(out_edge("implemented-by", "apg.layers.gone-impl"));
        let base = vec![stale, stale_details, stale_impl];

        // Dropping the gone `details` claim is admitted.
        assert!(
            validate_change_over(
                std::path::Path::new(""),
                &base,
                &[node("implementation", "note", "n1")],
                &[],
                &scanned,
                &planned,
            )
            .is_ok()
        );

        // Dropping the gone `implemented-by` claim is admitted.
        assert!(
            validate_change_over(
                std::path::Path::new(""),
                &base,
                &[node("solution", "component", "checkout")],
                &[],
                &scanned,
                &planned,
            )
            .is_ok()
        );

        // A written gone FQN is still refused, naming it.
        let mut written_gone = node("implementation", "note", "n1");
        written_gone
            .out
            .push(out_edge("details", "apg.layers.gone-details"));
        let msg = validate_change_over(
            std::path::Path::new(""),
            &base,
            &[written_gone],
            &[],
            &scanned,
            &planned,
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("apg.layers.gone-details"), "{msg}");
    }

    /// Per-node validation through the funnel: an overwrite of a base node is
    /// excluded from its own uniqueness universe (so re-writing the same FQN
    /// is admitted), a fresh add beside the base is admitted, a duplicate
    /// identity inside the written set is refused naming it, and an invalid
    /// name is refused by the allowlist (never sanitized).
    #[test]
    fn validate_change_over_per_node_uniqueness_table() {
        let none = BTreeSet::new();
        let root = std::path::Path::new("");
        let base = vec![node("requirements", "requirement", "a")];

        assert!(
            validate_change_over(
                root,
                &base,
                &[node("requirements", "requirement", "b")],
                &[],
                &none,
                &none,
            )
            .is_ok()
        );

        // Overwrite of a base node: the written FQN is excluded from its own
        // universe, so it does not trip uniqueness.
        assert!(
            validate_change_over(
                root,
                &base,
                &[node("requirements", "requirement", "a")],
                &[],
                &none,
                &none,
            )
            .is_ok()
        );

        // Two writes of one identity: the second collides with the first.
        let msg = validate_change_over(
            root,
            &[],
            &[
                node("requirements", "requirement", "b"),
                node("requirements", "requirement", "b"),
            ],
            &[],
            &none,
            &none,
        )
        .unwrap_err()
        .to_string();
        assert!(
            msg.contains("duplicate node `requirements.requirement.b`"),
            "{msg}"
        );

        let msg = validate_change_over(
            root,
            &base,
            &[node("requirements", "requirement", "Bad Name")],
            &[],
            &none,
            &none,
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("name allowlist"), "{msg}");
    }

    /// Out-edge kind-matrix refusals through the funnel: each written node's
    /// out-edge batch is validated against the SPEC §4 matrix, plus the
    /// code-endpoint target rules (`details`, `applies-to`) and the
    /// `implemented-by` source rule.
    #[test]
    fn validate_change_over_out_edge_matrix_refusals_table() {
        let none = BTreeSet::new();
        let root = std::path::Path::new("");

        let mut entity = node("domain", "entity", "order");
        entity
            .properties
            .insert(PROP_KIND.to_string(), "entity".to_string());
        entity
            .out
            .push(out_edge("calls", "domain.service.checkout"));

        let mut container = node("solution", "container", "order-api");
        container
            .out
            .push(out_edge("contains", "requirements.requirement.place-order"));

        let mut group = node("domain", "group", "ordering");
        group
            .out
            .push(out_edge("publishes", "domain.entity.order-placed"));

        let mut note = node("implementation", "note", "n1");
        note.out.push(out_edge("details", "domain.entity.order"));

        let mut constraint = node("implementation", "constraint", "bound");
        constraint
            .out
            .push(out_edge("applies-to", "domain.entity.order"));

        let mut system = node("solution", "system", "commerce");
        system.out.push(out_edge("implemented-by", "apg.main"));

        let cases: Vec<(NodeFile, &str)> = vec![
            (entity, "invalid `calls` edge"),
            (container, "invalid `contains` edge"),
            (group, "invalid `publishes` edge"),
            (note, "must be a code identity"),
            (constraint, "must be a bare scan Language identity"),
            (system, "must be a Solution Component"),
        ];
        for (write, fragment) in cases {
            let err = validate_change_over(root, &[], &[write], &[], &none, &none)
                .unwrap_err()
                .to_string();
            assert!(err.contains(fragment), "expected `{fragment}`, got {err}");
        }
    }

    /// Assembled `contains` acyclicity: a cycle formed by a proposed change
    /// over the caller-supplied base is refused (pairing passes first — both
    /// halves of every edge are present), while an acyclic extension over the
    /// same base is admitted.
    #[test]
    fn validate_change_over_assembled_contains_acyclicity_table() {
        let none = BTreeSet::new();
        let root = std::path::Path::new("");
        let mut a = node("requirements", "requirement", "a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        let mut b = node("requirements", "requirement", "b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));
        let base = vec![a.clone(), b.clone()];

        // Closing the cycle: A contains B (base) + B contains A (written).
        let mut a2 = a.clone();
        a2.in_edges
            .push(in_edge("contains", "requirements.requirement.b"));
        let mut b2 = b.clone();
        b2.out
            .push(out_edge("contains", "requirements.requirement.a"));
        let err = validate_change_over(root, &base, &[a2, b2], &[], &none, &none)
            .unwrap_err()
            .to_string();
        assert!(err.contains("contains cycle"), "{err}");

        // Extending the chain A contains B contains C: acyclic, admitted.
        let mut b3 = b.clone();
        b3.out
            .push(out_edge("contains", "requirements.requirement.c"));
        let mut c = node("requirements", "requirement", "c");
        c.in_edges
            .push(in_edge("contains", "requirements.requirement.b"));
        assert!(validate_change_over(root, &base, &[b3, c], &[], &none, &none).is_ok());
    }

    /// `publishes`/`subscribes` assembled-target rule: the edge matrix is
    /// type-only, so the funnel resolves the target node's `kind` — an
    /// Entity(kind:event) target is admitted and a plain Entity is refused,
    /// for both kinds, with both halves paired.
    #[test]
    fn validate_change_over_publishes_subscribes_event_target_table() {
        let none = BTreeSet::new();
        let root = std::path::Path::new("");
        for kind in ["publishes", "subscribes"] {
            let mut service = node("domain", "service", "checkout");
            service
                .out
                .push(out_edge(kind, "domain.entity.order-placed"));
            let mut event = node("domain", "entity", "order-placed");
            event
                .properties
                .insert(PROP_KIND.to_string(), "event".to_string());
            event
                .in_edges
                .push(in_edge(kind, "domain.service.checkout"));
            assert!(
                validate_change_over(root, &[], &[service, event], &[], &none, &none).is_ok(),
                "{kind} -> Entity(kind:event) must be admitted"
            );

            let mut service = node("domain", "service", "checkout");
            service.out.push(out_edge(kind, "domain.entity.orders"));
            let mut plain = node("domain", "entity", "orders");
            plain
                .properties
                .insert(PROP_KIND.to_string(), "entity".to_string());
            plain
                .in_edges
                .push(in_edge(kind, "domain.service.checkout"));
            let err = validate_change_over(root, &[], &[service, plain], &[], &none, &none)
                .unwrap_err()
                .to_string();
            assert!(err.contains(kind), "{err}");
            assert!(err.contains("event"), "{err}");
        }
    }

    /// Constraint structure rules through the funnel: a constraint is
    /// well-formed in every layer that hosts the type (global/tier-local with
    /// no attachment, implementation narrowed by an `applies-to` Language
    /// identity), while a plans-layer constraint is refused as a type the
    /// layer does not host and an implementation constraint's `applies-to`
    /// must name a bare scan Language identity.
    #[test]
    fn validate_change_over_constraint_structure_table() {
        let none = BTreeSet::new();
        let root = std::path::Path::new("");

        let mut bounded = node("implementation", "constraint", "bound");
        bounded.out.push(out_edge("applies-to", "rust"));
        assert!(
            validate_change_over(
                root,
                &[],
                &[
                    node("global", "constraint", "law"),
                    node("domain", "constraint", "local"),
                    bounded,
                ],
                &[],
                &none,
                &none,
            )
            .is_ok()
        );

        let err = validate_change_over(
            root,
            &[],
            &[node("plans", "constraint", "x")],
            &[],
            &none,
            &none,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not exist in layer `plans`"), "{err}");

        let mut bad_target = node("implementation", "constraint", "bound");
        bad_target
            .out
            .push(out_edge("applies-to", "domain.entity.order"));
        let err = validate_change_over(root, &[], &[bad_target], &[], &none, &none)
            .unwrap_err()
            .to_string();
        assert!(err.contains("bare scan Language identity"), "{err}");
    }

    /// Pairing rows over the assembled set: an in-half whose source supplies
    /// no matching out-half is refused, a delete path resolves by pure lexical
    /// identity so deleting both halves removes the edge cleanly, and deleting
    /// only one half leaves the survivor's half dangling and refused.
    #[test]
    fn validate_change_over_pairing_table_over_deletes_and_in_halves() {
        let none = BTreeSet::new();
        let root = std::path::Path::new("");
        let mut actor = node("domain", "actor", "clerk");
        actor.out.push(out_edge("calls", "domain.service.checkout"));
        let mut service = node("domain", "service", "checkout");
        service
            .in_edges
            .push(in_edge("calls", "domain.actor.clerk"));

        let err = validate_change_over(
            root,
            &[],
            &[node("domain", "actor", "clerk"), service.clone()],
            &[],
            &none,
            &none,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("has no matching out edge"), "{err}");

        let base = vec![actor, service];
        let actor_path = std::path::PathBuf::from("layers/domain/actor/clerk.json");
        let service_path = std::path::PathBuf::from("layers/domain/service/checkout.json");

        assert!(
            validate_change_over(
                root,
                &base,
                &[],
                &[actor_path.clone(), service_path],
                &none,
                &none,
            )
            .is_ok()
        );

        let err = validate_change_over(root, &base, &[], &[actor_path], &none, &none)
            .unwrap_err()
            .to_string();
        assert!(err.contains("dangling authored reference"), "{err}");
    }

    /// Predecessor-gate decision table over the write path's pure map
    /// `required_predecessors`: the required stamp names derive from the
    /// authored layer set and `global_touched` alone. An edge-cleanup rewrite
    /// of a later-tier file (a retirement that only strips incident edge halves
    /// from a referencing file) contributes no authored layer, so a
    /// requirements-only retirement demands neither the later tier's
    /// `review:requirements`/`review:domain` nor its own — only `review:global`
    /// when the delta touches the global layer. Names are deduplicated in
    /// catalog order.
    #[test]
    fn required_predecessors_table_authored_layers_alone_drive_the_gate() {
        const ALL: [Layer; 6] = Layer::ALL;

        type Case = (&'static str, &'static [Layer], bool, &'static [StampName]);
        let cases: Vec<Case> = vec![
            ("no authored layer demands nothing", &[], false, &[]),
            (
                "no authored layer demands nothing when global is touched",
                &[],
                true,
                &[],
            ),
            (
                "requirements alone is exempt while global is untouched",
                &[Layer::Requirements],
                false,
                &[],
            ),
            (
                "requirements alone demands review:global when the delta touches it",
                &[Layer::Requirements],
                true,
                &[StampName::Global],
            ),
            (
                "domain alone demands review:requirements whatever the global flag",
                &[Layer::Domain],
                false,
                &[StampName::Requirements],
            ),
            (
                "domain alone demands review:requirements when global is touched",
                &[Layer::Domain],
                true,
                &[StampName::Requirements],
            ),
            (
                "solution alone demands review:domain",
                &[Layer::Solution],
                false,
                &[StampName::Domain],
            ),
            (
                "solution alone demands review:domain when global is touched",
                &[Layer::Solution],
                true,
                &[StampName::Domain],
            ),
            (
                "plans alone demands review:solution",
                &[Layer::Plans],
                false,
                &[StampName::Solution],
            ),
            (
                "plans alone adds review:global when the delta touches it",
                &[Layer::Plans],
                true,
                &[StampName::Global, StampName::Solution],
            ),
            (
                "implementation alone demands nothing",
                &[Layer::Implementation],
                false,
                &[],
            ),
            (
                "implementation alone demands nothing when global is touched",
                &[Layer::Implementation],
                true,
                &[],
            ),
            ("global alone demands nothing", &[Layer::Global], false, &[]),
            (
                "global alone demands nothing when global is touched",
                &[Layer::Global],
                true,
                &[],
            ),
            (
                "a two-endpoint edge write unions both endpoint layers in catalog order",
                &[Layer::Domain, Layer::Solution],
                false,
                &[StampName::Requirements, StampName::Domain],
            ),
            (
                "a two-endpoint edge write ignores the global flag",
                &[Layer::Domain, Layer::Solution],
                true,
                &[StampName::Requirements, StampName::Domain],
            ),
            (
                "requirements beside solution demands review:domain when global is untouched",
                &[Layer::Requirements, Layer::Solution],
                false,
                &[StampName::Domain],
            ),
            (
                "requirements beside solution adds review:global when the delta touches it",
                &[Layer::Requirements, Layer::Solution],
                true,
                &[StampName::Global, StampName::Domain],
            ),
            (
                "exempt layers beside solution add nothing",
                &[Layer::Global, Layer::Implementation, Layer::Solution],
                true,
                &[StampName::Domain],
            ),
            (
                "all six layers deduplicate shared names in catalog order",
                &ALL,
                false,
                &[
                    StampName::Requirements,
                    StampName::Domain,
                    StampName::Solution,
                ],
            ),
            (
                "all six layers deduplicate review:global once when global is touched",
                &ALL,
                true,
                &[
                    StampName::Global,
                    StampName::Requirements,
                    StampName::Domain,
                    StampName::Solution,
                ],
            ),
        ];
        for (case, layers, global_touched, expected) in cases {
            let authored: BTreeSet<Layer> = layers.iter().copied().collect();
            let names = super::write::required_predecessors(&authored, global_touched);
            assert_eq!(names, expected, "{case} (global_touched={global_touched})");
            let mut deduped = names.clone();
            deduped.dedup();
            assert_eq!(deduped, names, "{case}: names must be deduplicated");
        }

        // The edge-cleanup later-tier rewrite adds no requirement: the
        // requirements-only retirement's authored set maps to no later-tier
        // stamp name at all.
        for global_touched in [false, true] {
            let names = super::write::required_predecessors(
                &BTreeSet::from([Layer::Requirements]),
                global_touched,
            );
            assert!(
                !names
                    .iter()
                    .any(|n| matches!(n, StampName::Requirements | StampName::Domain)),
                "a requirements-only retirement whose cleanup rewrites a later-tier file \
                 must add no later-tier requirement (global_touched={global_touched}): {names:?}"
            );
        }
    }

    /// The write-set ordering decision table over [`MemWriteSink`]:
    /// [`write_set_with`](super::write::write_set_with) stages each write at
    /// its derived path in order, then runs the deletes, then makes exactly
    /// one commit carrying both path lists; an already-absent delete is
    /// idempotent success; [`write_through_with`] is the write-only primitive
    /// (no deletes) that re-anchors `scan_meta` once, and a failed re-anchor
    /// degrades to a warning without failing the write.
    #[test]
    fn write_set_with_ordering_table_stages_writes_then_deletes_and_commits_once() {
        let root = std::path::Path::new("/mem/ordering");
        let path = |name: &str| node_file_path(root, Layer::Requirements, "requirement", name);
        let req = |name: &str| node("requirements", "requirement", name);

        let sink = MemWriteSink::new();
        let a = req("a");
        let b = req("b");
        let gone = path("gone");
        sink.seed_file(&gone, b"OLD".to_vec());
        let committed = super::write::write_set_with(
            &sink,
            root,
            &[a.clone(), b.clone()],
            std::slice::from_ref(&gone),
        )
        .unwrap();
        assert!(committed);
        assert_eq!(
            sink.writes(),
            vec![
                (path("a"), render_node(&a).unwrap().into_bytes()),
                (path("b"), render_node(&b).unwrap().into_bytes()),
            ]
        );
        assert_eq!(sink.deletes(), vec![gone.clone()]);
        assert_eq!(
            sink.commits(),
            vec![(vec![path("a"), path("b")], vec![gone.clone()])]
        );
        assert_eq!(
            sink.files().keys().cloned().collect::<Vec<_>>(),
            vec![path("a"), path("b")]
        );
        assert!(sink.restores().is_empty());

        // write_through_with: write-only, one commit, re-anchor once.
        let sink = MemWriteSink::new();
        write_through_with(&sink, root, std::slice::from_ref(&a)).unwrap();
        assert!(sink.deletes().is_empty());
        assert_eq!(sink.commits(), vec![(vec![path("a")], Vec::new())]);
        assert_eq!(sink.reanchor_count(), 1);

        // A failed re-anchor degrades to a warning — the write still succeeds.
        let sink = MemWriteSink::new();
        sink.set_reanchor_failure(Some("reanchor boom"));
        write_through_with(&sink, root, std::slice::from_ref(&a)).unwrap();
        assert_eq!(sink.reanchor_count(), 1);

        // An already-absent delete is success, not failure: idempotent
        // removal, still exactly one commit.
        let sink = MemWriteSink::new();
        let absent = path("never-there");
        assert!(
            super::write::write_set_with(&sink, root, &[], std::slice::from_ref(&absent)).unwrap()
        );
        assert_eq!(sink.deletes(), vec![absent.clone()]);
        assert!(sink.files().is_empty());
        assert_eq!(sink.commits(), vec![(Vec::new(), vec![absent])]);
        assert!(sink.restores().is_empty());
    }

    /// The pre-check refusal table over [`MemWriteSink`]: a plans-layer node,
    /// an allowlist-violating name, a duplicate derived path, an unknown
    /// layer, and a write-vs-delete path overlap are each refused before any
    /// sink write, delete, commit or restore — the sink stays untouched, and
    /// `write_through_with` never re-anchors.
    #[test]
    fn write_set_with_precheck_refusals_write_nothing() {
        let root = std::path::Path::new("/mem/precheck");
        let x_path = node_file_path(root, Layer::Requirements, "requirement", "x");
        let cases: Vec<(&str, Vec<NodeFile>, Vec<std::path::PathBuf>, &str)> = vec![
            (
                "plans layer",
                vec![node("plans", "task", "t1")],
                Vec::new(),
                "plans",
            ),
            (
                "allowlist-violating name",
                vec![node("requirements", "requirement", "Bad Name")],
                Vec::new(),
                "allowlist",
            ),
            (
                "duplicate write path",
                vec![
                    node("requirements", "requirement", "dup"),
                    node("requirements", "requirement", "dup"),
                ],
                Vec::new(),
                "duplicate",
            ),
            (
                "unknown layer",
                vec![node("bogus", "thing", "x")],
                Vec::new(),
                "unknown layer",
            ),
            (
                "write-vs-delete overlap",
                vec![node("requirements", "requirement", "x")],
                vec![x_path.clone()],
                "both written and deleted",
            ),
        ];
        for (case, writes, deletes, fragment) in cases {
            let sink = MemWriteSink::new();
            let err = super::write::write_set_with(&sink, root, &writes, &deletes)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(fragment),
                "{case}: expected `{fragment}` in `{err}`"
            );
            assert!(sink.writes().is_empty(), "{case}: no staged write");
            assert!(sink.deletes().is_empty(), "{case}: no delete");
            assert!(sink.commits().is_empty(), "{case}: no commit");
            assert!(sink.restores().is_empty(), "{case}: no rollback restore");
            assert!(sink.files().is_empty(), "{case}: sink untouched");
        }

        let sink = MemWriteSink::new();
        assert!(write_through_with(&sink, root, &[node("plans", "task", "t1")]).is_err());
        assert_eq!(sink.reanchor_count(), 0);
        assert!(sink.writes().is_empty());
        assert!(sink.commits().is_empty());
    }

    /// The rollback decision table over [`MemWriteSink`]: a mid-write failure,
    /// a delete failure and a commit failure each restore every affected
    /// path — prior bytes written back, fresh paths removed, deleted files
    /// rolled back to their prior bytes — best-effort across the whole
    /// affected path list, with no commit on the write/delete failures and no
    /// `scan_meta` re-anchor after a commit failure.
    #[test]
    fn write_set_with_failure_rollback_table_restores_prior_bytes_and_removes_fresh_paths() {
        let root = std::path::Path::new("/mem/rollback");
        let path = |name: &str| node_file_path(root, Layer::Requirements, "requirement", name);
        let req = |name: &str, body: &str| {
            let mut n = node("requirements", "requirement", name);
            n.body = body.to_string();
            n
        };
        let prior = b"OLD CONTENT".to_vec();

        // Mid-write failure: pre-existing bytes restored, fresh path removed,
        // the failing path never lands, no delete, no commit.
        let sink = MemWriteSink::new();
        let existing = path("existing");
        sink.seed_file(&existing, prior.clone());
        let fresh = path("fresh");
        let blocked = path("blocked");
        sink.set_write_failure(Some(blocked.as_path()));
        let err = super::write::write_set_with(
            &sink,
            root,
            &[
                req("existing", "new"),
                req("fresh", "new"),
                req("blocked", "new"),
            ],
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("blocked.json"), "{err}");
        assert_eq!(sink.file(&existing), Some(prior.clone()));
        assert_eq!(sink.file(&fresh), None);
        assert_eq!(sink.file(&blocked), None);
        assert_eq!(
            sink.restores(),
            vec![existing.clone(), fresh.clone(), blocked.clone()]
        );
        assert_eq!(sink.writes().len(), 2);
        assert!(sink.deletes().is_empty());
        assert!(sink.commits().is_empty());

        // Delete failure: the written file is rolled back to its prior bytes
        // and the delete target is restored to its prior bytes.
        let sink = MemWriteSink::new();
        let written = path("written");
        sink.seed_file(&written, prior.clone());
        let doomed = path("doomed");
        sink.seed_file(&doomed, prior.clone());
        sink.set_delete_failure(Some(doomed.as_path()));
        let err = super::write::write_set_with(
            &sink,
            root,
            &[req("written", "new")],
            std::slice::from_ref(&doomed),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("doomed.json"), "{err}");
        assert_eq!(sink.file(&written), Some(prior.clone()));
        assert_eq!(sink.file(&doomed), Some(prior.clone()));
        assert_eq!(sink.restores(), vec![written.clone(), doomed.clone()]);
        assert!(sink.commits().is_empty());

        // Delete failure with a fresh write and absent delete target: the
        // fresh path is removed and the absent delete stays absent.
        let sink = MemWriteSink::new();
        let fresh2 = path("fresh2");
        sink.set_delete_failure(Some(doomed.as_path()));
        assert!(
            super::write::write_set_with(
                &sink,
                root,
                &[req("fresh2", "new")],
                std::slice::from_ref(&doomed)
            )
            .is_err()
        );
        assert_eq!(sink.file(&fresh2), None);
        assert_eq!(sink.file(&doomed), None);
        assert_eq!(sink.restores(), vec![fresh2.clone(), doomed.clone()]);
        assert!(sink.commits().is_empty());

        // Commit failure: the single commit was attempted, then every affected
        // path is rolled back — updated file to prior bytes, fresh file
        // removed, deleted file restored.
        let sink = MemWriteSink::new();
        let updated = path("updated");
        sink.seed_file(&updated, prior.clone());
        let fresh3 = path("fresh3");
        let deleted = path("deleted");
        sink.seed_file(&deleted, prior.clone());
        sink.set_commit_failure(Some("commit boom"));
        let err = super::write::write_set_with(
            &sink,
            root,
            &[req("updated", "new"), req("fresh3", "new")],
            std::slice::from_ref(&deleted),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("commit boom"), "{err}");
        assert_eq!(sink.file(&updated), Some(prior.clone()));
        assert_eq!(sink.file(&fresh3), None);
        assert_eq!(sink.file(&deleted), Some(prior.clone()));
        assert_eq!(
            sink.restores(),
            vec![updated.clone(), fresh3.clone(), deleted.clone()]
        );
        assert_eq!(sink.commits().len(), 1);
        assert_eq!(sink.writes().len(), 2);
        assert_eq!(sink.deletes(), vec![deleted.clone()]);

        // write_through_with never re-anchors after a commit failure.
        let sink = MemWriteSink::new();
        sink.set_commit_failure(Some("commit boom"));
        assert!(write_through_with(&sink, root, &[req("a", "new")]).is_err());
        assert_eq!(sink.reanchor_count(), 0);
        assert_eq!(sink.file(&path("a")), None);
    }

    /// The write-gate decision table over [`MemWriteSink`]:
    /// [`require_write_gates_with`] checks the predecessor review stamps
    /// first — the required names derived from the authored layers and the
    /// sink's injected global-delta answer — then, when a `db.lbug` is
    /// present, consults the stale-graph refusal. The gate makes no session
    /// request and probes stage, project and commit nothing.
    #[test]
    fn require_write_gates_with_predecessor_then_stale_table() {
        let root = std::path::Path::new("/mem/gates");

        // (case, authored layers, global_touched, predecessor failure,
        //  db_present, refusal_message) -> expected error fragment, or None.
        type Case = (
            &'static str,
            &'static [Layer],
            bool,
            Option<&'static str>,
            bool,
            Option<&'static str>,
            Option<&'static str>,
        );
        let cases: Vec<Case> = vec![
            (
                "the predecessor gate refuses before the stale gate is consulted",
                &[Layer::Domain],
                false,
                Some("predecessor review is not current"),
                true,
                Some("graph is stale — run 'apg scan'"),
                Some("predecessor review is not current"),
            ),
            (
                "a stale graph refuses once the predecessor gate passes",
                &[Layer::Domain],
                false,
                None,
                true,
                Some("graph is stale — run 'apg scan'"),
                Some("graph is stale — run 'apg scan'"),
            ),
            (
                "the stale gate is inert when no db.lbug exists",
                &[Layer::Domain],
                false,
                None,
                false,
                Some("graph is stale"),
                None,
            ),
            (
                "a fresh graph passes when db.lbug exists",
                &[Layer::Domain],
                false,
                None,
                true,
                None,
                None,
            ),
            (
                "a requirements-only write passes with no stamp and no db",
                &[Layer::Requirements],
                false,
                None,
                false,
                None,
                None,
            ),
        ];
        for (case, layers, global_touched, pred_fail, db_present, refusal, expected) in cases {
            let sink = MemWriteSink::new();
            sink.set_global_delta_touched(global_touched);
            sink.set_predecessor_failure(pred_fail);
            sink.set_db_present(db_present);
            sink.set_refusal_message(refusal);
            let spy = SeamSpy::new(&sink);
            let authored: BTreeSet<Layer> = layers.iter().copied().collect();
            let outcome = require_write_gates_with(&spy, root, &authored);
            match expected {
                Some(fragment) => {
                    let msg = outcome.unwrap_err().to_string();
                    assert!(
                        msg.contains(fragment),
                        "{case}: expected `{fragment}` in `{msg}`"
                    );
                }
                None => outcome.unwrap_or_else(|e| panic!("{case}: {e}")),
            }
            // The predecessor check is always the first gate, with the names
            // derived from the authored layers plus the injected global answer.
            assert_eq!(
                sink.predecessor_checks(),
                vec![super::write::required_predecessors(
                    &authored,
                    global_touched
                )],
                "{case}: predecessor gate order"
            );
            assert!(
                sink.requests().is_empty(),
                "{case}: the gate makes no session request"
            );
            let stale_probes = spy
                .calls()
                .into_iter()
                .filter(|call| *call == "refusal_message")
                .count();
            assert_eq!(
                stale_probes,
                usize::from(db_present && pred_fail.is_none()),
                "{case}: the stale probe is consulted only when a db exists after the predecessor gate"
            );
            assert!(
                sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty(),
                "{case}: gates stage nothing"
            );
            assert!(
                sink.projection_calls().is_empty(),
                "{case}: gates project nothing"
            );
        }

        // The sink-recorded required names follow the injected global-delta
        // answer for a requirements-only write (exempt unless global touched).
        let sink = MemWriteSink::new();
        sink.set_global_delta_touched(true);
        require_write_gates_with(&sink, root, &BTreeSet::from([Layer::Requirements])).unwrap();
        assert_eq!(sink.predecessor_checks(), vec![vec![StampName::Global]]);
        let sink = MemWriteSink::new();
        require_write_gates_with(&sink, root, &BTreeSet::from([Layer::Domain])).unwrap();
        assert_eq!(
            sink.predecessor_checks(),
            vec![vec![StampName::Requirements]]
        );
    }

    /// The session-routed write surface's guard-and-gate decision table over
    /// [`MemWriteSink`]: [`write_project_authored_with`] runs the project
    /// context membership guard, then the write gates (which make no session
    /// request), and only then sends the one non-durable session `write`
    /// request carrying the writes and deletes. A guard, predecessor or
    /// stale-graph refusal returns before any session request and stages
    /// nothing; a session error response refuses with its message.
    #[test]
    fn write_project_authored_with_guard_then_gates_before_any_session_request() {
        let root = std::path::Path::new("/mem/authored");
        let write = node("requirements", "requirement", "a");
        let deletes = vec![node_file_path(
            root,
            Layer::Requirements,
            "requirement",
            "gone",
        )];
        let authored = BTreeSet::from([Layer::Requirements]);

        // (case, arm, expected error fragment, predecessor checks recorded)
        type Arm = (&'static str, fn(&MemWriteSink), &'static str, usize);
        let arms: Vec<Arm> = vec![
            (
                "project-context membership guard refuses before the gates",
                |sink| {
                    sink.set_project_context_failure(Some(
                        "mutation refused — not a project worktree",
                    ))
                },
                "mutation refused — not a project worktree",
                0,
            ),
            (
                "predecessor-stamp gate refuses before any session request",
                |sink| sink.set_predecessor_failure(Some("predecessor review is not current")),
                "predecessor review is not current",
                1,
            ),
            (
                "stale-graph gate refuses before the session write request",
                |sink| {
                    sink.set_db_present(true);
                    sink.set_refusal_message(Some("graph is stale — run 'apg scan'"));
                },
                "graph is stale — run 'apg scan'",
                1,
            ),
        ];
        for (case, arm, fragment, predecessors) in arms {
            let sink = MemWriteSink::new();
            arm(&sink);
            let msg = write_project_authored_with(
                &sink,
                root,
                std::slice::from_ref(&write),
                &deletes,
                &authored,
            )
            .unwrap_err()
            .to_string();
            assert!(
                msg.contains(fragment),
                "{case}: expected `{fragment}` in `{msg}`"
            );
            assert_eq!(
                sink.predecessor_checks().len(),
                predecessors,
                "{case}: guard → gate order"
            );
            assert!(
                sink.requests().is_empty(),
                "{case}: refusal precedes the session request — the gate makes none"
            );
            assert!(
                sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty(),
                "{case}: nothing staged"
            );
            assert!(
                sink.projection_calls().is_empty(),
                "{case}: nothing projected"
            );
        }

        // With a db present and a fresh graph the gate makes no session request:
        // the non-durable write is the only request.
        let sink = MemWriteSink::new();
        sink.set_db_present(true);
        write_project_authored_with(
            &sink,
            root,
            std::slice::from_ref(&write),
            &deletes,
            &authored,
        )
        .unwrap();
        let requests = sink.requests();
        assert_eq!(requests.len(), 1, "the gate sends no session request");
        assert_eq!(requests[0].operation, "write");
        assert!(!requests[0].durable);

        // Admission: one non-durable `write` session request carrying the
        // writes and deletes; the session-routed path stages nothing locally.
        let sink = MemWriteSink::new();
        write_project_authored_with(
            &sink,
            root,
            std::slice::from_ref(&write),
            &deletes,
            &authored,
        )
        .unwrap();
        let requests = sink.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].operation, "write");
        assert!(!requests[0].durable);
        assert_eq!(
            requests[0].args["writes"],
            serde_json::to_value(std::slice::from_ref(&write)).unwrap()
        );
        assert_eq!(
            requests[0].args["deletes"],
            serde_json::to_value(&deletes).unwrap()
        );
        assert_eq!(
            sink.predecessor_checks(),
            vec![Vec::<StampName>::new()],
            "a requirements-only write requires no predecessor stamp"
        );
        assert!(sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty());

        // A session error response refuses with its message.
        let sink = MemWriteSink::new();
        sink.set_request_responses(vec![crate::session::protocol::Response {
            status: "error".to_string(),
            result: None,
            error: Some("session write refused".to_string()),
            rows: Vec::new(),
            columns: Vec::new(),
        }]);
        let msg = write_project_authored_with(
            &sink,
            root,
            std::slice::from_ref(&write),
            &deletes,
            &authored,
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("session write refused"), "{msg}");
    }

    /// The in-process sink write path's gate-precondition table over
    /// [`MemWriteSink`] and [`SeamSpy`]: [`write_project_with_sink`] runs the
    /// membership guard, then `require_write_gates_with` (predecessor stamps,
    /// then the stale-graph refusal), and any refusal returns before the sink
    /// is read, staged, projected or committed — before either mutation hook
    /// fires and before the injected apply closure runs. The gate makes no
    /// session request; the spy call sequence pins the guard → gate-probe
    /// ordering.
    #[test]
    fn write_project_with_sink_gate_refusals_precede_any_sink_read_stage_or_commit() {
        let root = std::path::Path::new("/mem/preconditions");
        let authored = BTreeSet::from([Layer::Requirements]);

        // (case, arm, expected error fragment, expected spy calls)
        type Case = (
            &'static str,
            fn(&MemWriteSink),
            &'static str,
            &'static [&'static str],
        );
        let cases: Vec<Case> = vec![
            (
                "project-context membership guard refuses first",
                |sink| {
                    sink.set_project_context_failure(Some(
                        "mutation refused — not a project worktree",
                    ))
                },
                "mutation refused — not a project worktree",
                &["require_project_context"],
            ),
            (
                "predecessor-stamp gate refuses before any stale probe",
                |sink| sink.set_predecessor_failure(Some("predecessor review is not current")),
                "predecessor review is not current",
                &[
                    "require_project_context",
                    "global_delta_touched",
                    "require_predecessor",
                ],
            ),
            (
                "stale-graph gate refuses after the predecessor gate",
                |sink| {
                    sink.set_db_present(true);
                    sink.set_refusal_message(Some("graph is stale — run 'apg scan'"));
                },
                "graph is stale — run 'apg scan'",
                &[
                    "require_project_context",
                    "global_delta_touched",
                    "require_predecessor",
                    "db_present",
                    "refusal_message",
                ],
            ),
        ];
        for (case, arm, fragment, expected_calls) in cases {
            let sink = MemWriteSink::new();
            arm(&sink);
            let hook_ran = std::rc::Rc::new(std::cell::Cell::new(false));
            let hook_ran_for_hook = hook_ran.clone();
            sink.install_mutation_hook(
                MutationBoundary::BeforeProject,
                Box::new(move || {
                    hook_ran_for_hook.set(true);
                    Ok(())
                }),
            );
            let spy = SeamSpy::new(&sink);
            let applied = std::rc::Rc::new(std::cell::Cell::new(false));
            let applied_for_apply = applied.clone();
            let err = write_project_with_sink(&spy, root, &authored, move |_sink| {
                applied_for_apply.set(true);
                anyhow::bail!("apply must not run after a gate refusal")
            })
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(fragment),
                "{case}: expected `{fragment}` in `{err}`"
            );
            assert_eq!(
                spy.calls(),
                expected_calls,
                "{case}: guard then gate-probe order, no read/stage/commit"
            );
            assert!(
                sink.requests().is_empty(),
                "{case}: the gate makes no session request"
            );
            assert!(!applied.get(), "{case}: injected apply never runs");
            assert!(!hook_ran.get(), "{case}: mutation hook never fires");
            assert!(
                sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty(),
                "{case}: nothing staged or committed"
            );
            assert!(sink.projection_calls().is_empty(), "{case}: no projection");
            assert!(sink.files().is_empty(), "{case}: durable store untouched");
        }
    }

    /// The tier-arm matrix over the [`MemWriteSink`]/gate seam (the retired e2e
    /// arm's decisions, pure in memory): a requirements write demands the
    /// global review while the delta is global-touched, a domain write a
    /// current `review:requirements`, and a solution write a current
    /// `review:domain`. Each arm's authored layer reaches
    /// `require_predecessor` with exactly its names, and the missing-stamp
    /// refusal returns before the sink is read, staged or committed — no node
    /// file lands, no projection runs, the mutation hook never fires and the
    /// injected apply closure never runs.
    #[test]
    fn layer_write_precondition_refuses_each_tier_arm_without_touching_the_worktree() {
        let root = std::path::Path::new("/mem/precondition-arms");

        struct Arm {
            arm: &'static str,
            layer: Layer,
            global_touched: bool,
            write: NodeFile,
            required: StampName,
            missing: &'static str,
        }
        let arms = vec![
            Arm {
                arm: "requirements",
                layer: Layer::Requirements,
                global_touched: true,
                write: node("requirements", "requirement", "gated-req"),
                required: StampName::Global,
                missing: "missing: review:global",
            },
            Arm {
                arm: "domain",
                layer: Layer::Domain,
                global_touched: false,
                write: node("domain", "service", "gated-svc"),
                required: StampName::Requirements,
                missing: "missing: review:requirements",
            },
            Arm {
                arm: "solution",
                layer: Layer::Solution,
                global_touched: false,
                write: node("solution", "component", "gated-comp"),
                required: StampName::Domain,
                missing: "missing: review:domain",
            },
        ];
        for arm in arms {
            let sink = MemWriteSink::new();
            sink.set_global_delta_touched(arm.global_touched);
            let message = format!(
                "refused: the predecessor stamp evidence is incomplete — {} — issue each predecessor with `apg plan stamp <project> <name>` (a stale stamp must be re-issued)",
                arm.missing
            );
            sink.set_predecessor_failure(Some(message.as_str()));
            let hook_ran = std::rc::Rc::new(std::cell::Cell::new(false));
            let hook_ran_for_hook = hook_ran.clone();
            sink.install_mutation_hook(
                MutationBoundary::BeforeProject,
                Box::new(move || {
                    hook_ran_for_hook.set(true);
                    Ok(())
                }),
            );
            let spy = SeamSpy::new(&sink);
            let applied = std::rc::Rc::new(std::cell::Cell::new(false));
            let applied_for_apply = applied.clone();
            let authored = BTreeSet::from([arm.layer]);
            let err = write_project_with_sink(&spy, root, &authored, move |_sink| {
                applied_for_apply.set(true);
                anyhow::bail!("apply must not run after a gate refusal")
            })
            .unwrap_err()
            .to_string();
            let case = arm.arm;
            assert!(
                err.contains("the predecessor stamp evidence is incomplete"),
                "{case}: the refusal must be the predecessor gate: {err}"
            );
            assert!(
                err.contains("`apg plan stamp <project> <name>`"),
                "{case}: the refusal must offer the stamp fix: {err}"
            );
            assert!(
                err.contains(arm.missing),
                "{case}: expected `{}` in `{err}`",
                arm.missing
            );
            assert_eq!(
                sink.predecessor_checks(),
                vec![vec![arm.required]],
                "{case}: the authored layer reaches the gate as its predecessor name"
            );
            assert_eq!(
                spy.calls(),
                vec![
                    "require_project_context",
                    "global_delta_touched",
                    "require_predecessor",
                ],
                "{case}: guard then gate, no read/stage/commit"
            );
            let path = node_file_path(root, arm.layer, &arm.write.node_type, &arm.write.name);
            assert_eq!(
                sink.file(&path),
                None,
                "{case}: a refused write must not land its node file"
            );
            assert!(
                sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty(),
                "{case}: nothing staged or committed"
            );
            assert!(sink.projection_calls().is_empty(), "{case}: no projection");
            assert!(sink.files().is_empty(), "{case}: durable store untouched");
            assert!(
                sink.requests().is_empty(),
                "{case}: no session request reaches the session"
            );
            assert!(!applied.get(), "{case}: injected apply never runs");
            assert!(!hook_ran.get(), "{case}: mutation hook never fires");
        }
    }

    /// [`project_only`] is the projection-only seam: the exact delete FQN set
    /// — the changed (written) FQNs plus the removed (deleted) FQNs — and the
    /// caller's records reach the injected projection closure exactly once,
    /// unchanged, with no node-file write and no commit.
    #[test]
    fn project_only_applies_the_exact_delete_set_and_records_once() {
        let changed = "requirements.requirement.changed";
        let removed = "requirements.requirement.removed";
        let delete_fqns: BTreeSet<String> =
            [changed, removed].iter().map(|s| s.to_string()).collect();
        let records = vec![Record::Requirement {
            fqn: changed.to_string(),
            id: String::new(),
            title: "changed".to_string(),
            body: String::new(),
            feature: String::new(),
            properties: NodeProperties::default(),
        }];
        let calls = std::cell::RefCell::new(Vec::new());
        project_only(&delete_fqns, &records, &|fqns, recs| {
            calls.borrow_mut().push((fqns.clone(), recs.to_vec()));
            Ok(())
        })
        .unwrap();
        let calls = calls.into_inner();
        assert_eq!(calls.len(), 1, "projection closure applied exactly once");
        assert_eq!(calls[0].0, delete_fqns);
        assert_eq!(calls[0].1, records);

        // A projection failure propagates and the closure still ran once.
        let calls = std::cell::RefCell::new(0usize);
        let err = project_only(&delete_fqns, &records, &|_, _| {
            *calls.borrow_mut() += 1;
            anyhow::bail!("projection boom")
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("projection boom"), "{err}");
        assert_eq!(calls.into_inner(), 1);
    }

    /// The seam-level hook-window decision table over [`MemWriteSink`] and
    /// [`SeamSpy`]: [`write_project_with_sink`] runs membership guard → write
    /// gates → `BeforeProject` → the injected apply (its projection routed
    /// through `sink.apply_projection` with the exact delete set: changed ∪
    /// removed FQNs, closure applied once) → `BeforeCommit` → the durable
    /// `write_set_with` commit. A `BeforeProject` failure leaves neither the
    /// durable store nor the projection and makes no commit; a `BeforeCommit`
    /// failure leaves the projection applied once, the durable store prior and
    /// no commit; a clean run lands both, with the durable store reproducing
    /// the committed state (and the prior state after either crash boundary).
    /// The arm-specific outcomes of the demoted e2e arm
    /// `commit_then_project_orders_durable_write_before_projection` are
    /// asserted on a [`MemProjection`] double seeded at the durable prior
    /// state: `BeforeProject` failure leaves the projection prior (no added
    /// row, prior rows intact), `BeforeCommit` failure leaves it applied
    /// (changed/added rows in, removed row DETACH-deleted) with the durable
    /// store prior, and the clean run lands both.
    #[test]
    fn write_project_with_sink_hook_window_table() {
        let root = std::path::Path::new("/mem/hooks");
        let path = |name: &str| node_file_path(root, Layer::Requirements, "requirement", name);
        let req = |name: &str, body: &str| {
            let mut n = node("requirements", "requirement", name);
            n.body = body.to_string();
            n
        };
        let authored = BTreeSet::from([Layer::Requirements]);

        let writes = vec![req("changed", "new"), req("added", "new")];
        let deletes = vec![path("removed")];
        let records = records_for_nodes(&writes).unwrap();
        // The exact delta the apply step projects: every changed (written) FQN
        // plus every removed (deleted) FQN.
        let delete_fqns: BTreeSet<String> = [
            fqn(Layer::Requirements, "requirement", "changed"),
            fqn(Layer::Requirements, "requirement", "added"),
            fqn(Layer::Requirements, "requirement", "removed"),
        ]
        .into_iter()
        .collect();

        type Events = std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>;
        type Projection = std::rc::Rc<std::cell::RefCell<MemProjection>>;
        let make_apply = |events: Events, projection: Projection| {
            let delete_fqns = delete_fqns.clone();
            let records = records.clone();
            let writes = writes.clone();
            let deletes = deletes.clone();
            move |sink: &dyn WriteSink| -> anyhow::Result<PendingWrite> {
                events.borrow_mut().push("apply");
                let project_events = events.clone();
                let project_projection = projection.clone();
                sink.apply_projection(&delete_fqns, &records, &|fqns, recs| {
                    assert_eq!(
                        fqns, &delete_fqns,
                        "projection delete set is changed ∪ removed FQNs"
                    );
                    assert_eq!(
                        recs,
                        records.as_slice(),
                        "projection records pass through verbatim"
                    );
                    project_projection.borrow_mut().apply(fqns, recs);
                    project_events.borrow_mut().push("project");
                    Ok(())
                })?;
                Ok(PendingWrite {
                    apg_root: root.to_path_buf(),
                    writes,
                    deletes,
                })
            }
        };
        // The in-memory projection double, seeded at the durable prior state
        // (the changed and removed requirements at their old rows).
        let seed_projection = || {
            let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
            let prior = records_for_nodes(&[req("changed", "old"), req("removed", "old")]).unwrap();
            projection.borrow_mut().apply(&BTreeSet::new(), &prior);
            projection
        };

        // BeforeProject failure: neither durable store nor projection, no commit.
        let sink = MemWriteSink::new();
        sink.seed_node(root, &req("changed", "old")).unwrap();
        sink.seed_node(root, &req("removed", "old")).unwrap();
        let prior_files = sink.files();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let projection = seed_projection();
        let hook_events = events.clone();
        sink.install_mutation_hook(
            MutationBoundary::BeforeProject,
            Box::new(move || {
                hook_events.borrow_mut().push("before-project");
                anyhow::bail!("before-project boom")
            }),
        );
        let err = write_project_with_sink(
            &sink,
            root,
            &authored,
            make_apply(events.clone(), projection.clone()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("before-project boom"), "{err}");
        assert_eq!(*events.borrow(), vec!["before-project"]);
        assert!(
            sink.projection_calls().is_empty(),
            "BeforeProject failure projects nothing"
        );
        assert!(
            !projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "added")
            ) && projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "changed")
            ) && projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "removed")
            ),
            "BeforeProject failure leaves the projection prior: no added row, prior rows intact"
        );
        assert!(sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty());
        assert_eq!(sink.files(), prior_files, "durable store stays prior");
        assert_eq!(
            sink.read_existing_nodes(root).unwrap(),
            vec![req("changed", "old"), req("removed", "old")],
            "next rebuild reproduces the prior state"
        );

        // BeforeCommit failure: projection applied, durable store prior, no commit.
        let sink = MemWriteSink::new();
        sink.seed_node(root, &req("changed", "old")).unwrap();
        sink.seed_node(root, &req("removed", "old")).unwrap();
        let prior_files = sink.files();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let projection = seed_projection();
        let hook_events = events.clone();
        sink.install_mutation_hook(
            MutationBoundary::BeforeCommit,
            Box::new(move || {
                hook_events.borrow_mut().push("before-commit");
                anyhow::bail!("before-commit boom")
            }),
        );
        let err = write_project_with_sink(
            &sink,
            root,
            &authored,
            make_apply(events.clone(), projection.clone()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("before-commit boom"), "{err}");
        assert_eq!(*events.borrow(), vec!["apply", "project", "before-commit"]);
        assert_eq!(
            sink.projection_calls(),
            vec![(delete_fqns.clone(), records.clone())],
            "projection applied once with the exact delete set"
        );
        assert!(
            projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "changed")
            ) && projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "added")
            ) && !projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "removed")
            ),
            "BeforeCommit failure leaves the projection applied: changed/added rows in, removed row DETACH-deleted"
        );
        assert!(sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty());
        assert_eq!(sink.files(), prior_files, "durable store stays prior");
        assert_eq!(
            sink.read_existing_nodes(root).unwrap(),
            vec![req("changed", "old"), req("removed", "old")],
            "next rebuild reproduces the prior state"
        );

        // Clean run: the whole seam sequence lands the projection once and the
        // durable commit once, and the durable store reproduces the committed
        // state.
        let sink = MemWriteSink::new();
        sink.seed_node(root, &req("changed", "old")).unwrap();
        sink.seed_node(root, &req("removed", "old")).unwrap();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let projection = seed_projection();
        let hook_events = events.clone();
        sink.install_mutation_hook(
            MutationBoundary::BeforeCommit,
            Box::new(move || {
                hook_events.borrow_mut().push("before-commit");
                Ok(())
            }),
        );
        let spy = SeamSpy::new(&sink);
        write_project_with_sink(
            &spy,
            root,
            &authored,
            make_apply(events.clone(), projection.clone()),
        )
        .unwrap();
        assert_eq!(*events.borrow(), vec!["apply", "project", "before-commit"]);
        assert_eq!(
            spy.calls(),
            vec![
                "require_project_context",
                "global_delta_touched",
                "require_predecessor",
                "db_present",
                "fire_mutation_hook",
                "apply_projection",
                "fire_mutation_hook",
                "read_prior",
                "read_prior",
                "read_prior",
                "write_file",
                "write_file",
                "delete_file",
                "commit",
            ],
            "seam sequence: guard → gates → BeforeProject → projection apply → \
             BeforeCommit → durable commit"
        );
        assert_eq!(
            sink.projection_calls(),
            vec![(delete_fqns, records)],
            "projection applied once with the changed ∪ removed delete set"
        );
        assert_eq!(
            sink.commits(),
            vec![(vec![path("changed"), path("added")], vec![path("removed")],)]
        );
        assert_eq!(sink.file(&path("removed")), None);
        assert_eq!(
            sink.read_existing_nodes(root).unwrap(),
            vec![req("added", "new"), req("changed", "new")],
            "the durable store reproduces the committed state"
        );
        assert!(
            projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "changed")
            ) && projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "added")
            ) && !projection.borrow().has_node(
                "Requirement",
                &fqn(Layer::Requirements, "requirement", "removed")
            ),
            "the clean run lands the projection applied with the durable commit"
        );
    }

    /// The durable-write contract over [`MemWriteSink`] and an injected
    /// projection double: [`write_project_with_sink`] returns only after its
    /// durable step has landed — the changed node files serialised at their
    /// derived paths under `apg/layers/**`, the removed path deleted, and
    /// exactly one commit made carrying both path lists — while the
    /// pre-durable window (inside the injected apply, after its projection is
    /// applied) still shows the node files at their prior bytes with no staged
    /// write and no commit. With a db present the write gate makes no session
    /// request (the stale-graph refusal is consulted on the content key): the
    /// spy sequence is guard → gates (`db_present` → `refusal_message`) → hooks
    /// → projection → durable step, with zero session requests.
    #[test]
    fn write_project_with_sink_returns_after_the_durable_step_lands() {
        let root = std::path::Path::new("/mem/durable-write");
        let path = |name: &str| node_file_path(root, Layer::Requirements, "requirement", name);
        let req = |name: &str, body: &str| {
            let mut n = node("requirements", "requirement", name);
            n.body = body.to_string();
            n
        };
        let authored = BTreeSet::from([Layer::Requirements]);

        let changed = req("changed", "new");
        let added = req("added", "new");
        let writes = vec![changed.clone(), added.clone()];
        let deletes = vec![path("removed")];
        let records = records_for_nodes(&writes).unwrap();
        let delete_fqns: BTreeSet<String> = [
            fqn(Layer::Requirements, "requirement", "changed"),
            fqn(Layer::Requirements, "requirement", "added"),
            fqn(Layer::Requirements, "requirement", "removed"),
        ]
        .into_iter()
        .collect();

        let sink = MemWriteSink::new();
        sink.set_db_present(true);
        sink.seed_node(root, &req("changed", "old")).unwrap();
        sink.seed_node(root, &req("removed", "old")).unwrap();
        let prior_changed = sink.file(&path("changed"));
        let prior_removed = sink.file(&path("removed"));

        let window = std::rc::Rc::new(std::cell::RefCell::new(Vec::<&'static str>::new()));
        let window_for_apply = window.clone();
        let delete_fqns_for_apply = delete_fqns.clone();
        let records_for_apply = records.clone();
        let writes_for_apply = writes.clone();
        let deletes_for_apply = deletes.clone();
        let sink_for_apply = &sink;
        let spy = SeamSpy::new(&sink);
        write_project_with_sink(&spy, root, &authored, move |route: &dyn WriteSink| {
            window_for_apply.borrow_mut().push("apply");
            assert_eq!(
                sink_for_apply.file(&node_file_path(
                    root,
                    Layer::Requirements,
                    "requirement",
                    "changed"
                )),
                prior_changed,
                "pre-durable window: the changed node file is still at its prior bytes"
            );
            assert_eq!(
                sink_for_apply.file(&node_file_path(
                    root,
                    Layer::Requirements,
                    "requirement",
                    "removed"
                )),
                prior_removed,
                "pre-durable window: the removed node file is still present"
            );
            assert!(
                sink_for_apply.writes().is_empty() && sink_for_apply.deletes().is_empty(),
                "pre-durable window: nothing staged yet"
            );
            assert!(
                sink_for_apply.commits().is_empty(),
                "pre-durable window: no commit yet"
            );
            let project_window = window_for_apply.clone();
            route
                .apply_projection(&delete_fqns_for_apply, &records_for_apply, &|fqns, recs| {
                    assert_eq!(
                        fqns, &delete_fqns_for_apply,
                        "projection delete set is changed ∪ removed FQNs"
                    );
                    assert_eq!(
                        recs,
                        records_for_apply.as_slice(),
                        "projection records pass through verbatim"
                    );
                    project_window.borrow_mut().push("project");
                    Ok(())
                })
                .unwrap();
            Ok(crate::session::durable::PendingWrite {
                apg_root: root.to_path_buf(),
                writes: writes_for_apply,
                deletes: deletes_for_apply,
            })
        })
        .unwrap();

        assert_eq!(
            *window.borrow(),
            vec!["apply", "project"],
            "the pre-durable window is the apply then its projection, before the durable step"
        );

        // The durable step landed before the call returned: both changed node
        // files serialised at their derived paths under apg/layers/**, the
        // removed file deleted, and exactly one commit carrying both lists.
        assert!(
            path("changed")
                .to_string_lossy()
                .ends_with("layers/requirements/requirement/changed.json"),
            "the changed node file path is under apg/layers/**"
        );
        let rendered_changed = render_node(&changed).unwrap().into_bytes();
        let rendered_added = render_node(&added).unwrap().into_bytes();
        assert_eq!(
            sink.writes(),
            vec![
                (path("changed"), rendered_changed.clone()),
                (path("added"), rendered_added.clone()),
            ],
            "the changed node files are serialised at their derived paths"
        );
        assert_eq!(sink.deletes(), vec![path("removed")]);
        assert_eq!(
            sink.commits(),
            vec![(vec![path("changed"), path("added")], vec![path("removed")])],
            "exactly one commit carries the writes and deletes"
        );
        assert_eq!(
            sink.file(&path("changed")),
            Some(rendered_changed),
            "the changed node file holds the serialised committed bytes"
        );
        assert_eq!(
            sink.file(&path("added")),
            Some(rendered_added),
            "the added node file holds the serialised committed bytes"
        );
        assert_eq!(
            sink.file(&path("removed")),
            None,
            "the removed node file is gone"
        );
        assert!(sink.restores().is_empty(), "no rollback on the clean run");
        assert_eq!(
            sink.projection_calls(),
            vec![(delete_fqns, records)],
            "projection applied once with the changed ∪ removed delete set"
        );

        // The write gate makes no session request: a db present consults the
        // stale-graph refusal on the content key and the durable step stages
        // node files directly.
        assert!(
            sink.requests().is_empty(),
            "the write gate makes zero session requests: {:?}",
            sink.requests()
        );
        assert_eq!(
            spy.calls(),
            vec![
                "require_project_context",
                "global_delta_touched",
                "require_predecessor",
                "db_present",
                "refusal_message",
                "fire_mutation_hook",
                "apply_projection",
                "fire_mutation_hook",
                "read_prior",
                "read_prior",
                "read_prior",
                "write_file",
                "write_file",
                "delete_file",
                "commit",
            ],
            "guard → gates (db_present → refusal_message) → hooks → projection → durable step"
        );
    }

    /// The no-drain write-gate contract at the WriteSink/gate seam with the
    /// injected gate double: the gate decides staleness on the content key
    /// alone, with no session request. A write following a non-durable write
    /// is accepted — the preceding write's own pending durable step reads
    /// fresh on the content key, the gate never consults it and no request
    /// drains it (the spy still models it via `set_pending_durable`) — while a
    /// real external edit (`set_external_edit`) still reads stale. With no db
    /// the gate consults the stale probe neither; no case sends a request.
    #[test]
    fn write_following_a_non_durable_write_is_accepted_while_an_external_edit_reads_stale() {
        let root = std::path::Path::new("/mem/non-stale");
        let write = node("requirements", "requirement", "a");
        let authored = BTreeSet::from([Layer::Requirements]);
        const STALE: &str = "graph is stale — run 'apg scan'";

        // (case, db_present, pending durable step, external edit,
        //  expected gate outcome)
        type Case = (&'static str, bool, bool, bool, Option<&'static str>);
        let cases: Vec<Case> = vec![
            (
                "no db: the stale probe is never consulted",
                false,
                true,
                true,
                None,
            ),
            (
                "a preceding non-durable write's pending durable step reads fresh: accepted",
                true,
                true,
                false,
                None,
            ),
            (
                "a real external edit reads stale",
                true,
                false,
                true,
                Some(STALE),
            ),
            (
                "the pending durable step is ignored but the external edit still reads stale",
                true,
                true,
                true,
                Some(STALE),
            ),
            ("a fresh graph is accepted", true, false, false, None),
        ];
        for (case, db_present, pending, external, expected) in cases {
            let sink = MemWriteSink::new();
            sink.set_db_present(db_present);
            let spy = SeamSpy::new(&sink);
            spy.set_pending_durable(pending);
            spy.set_external_edit(external);
            let outcome = require_write_gates_with(&spy, root, &authored);
            match expected {
                Some(fragment) => {
                    let msg = outcome.unwrap_err().to_string();
                    assert!(
                        msg.contains(fragment),
                        "{case}: expected `{fragment}` in `{msg}`"
                    );
                }
                None => outcome.unwrap_or_else(|e| panic!("{case}: {e}")),
            }
            let calls = spy.calls();
            assert_eq!(
                calls.iter().filter(|c| **c == "refusal_message").count(),
                usize::from(db_present),
                "{case}: the stale probe is consulted only when a db exists"
            );
            assert!(
                sink.requests().is_empty(),
                "{case}: the gate sends no session request"
            );
            assert!(
                sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty(),
                "{case}: the gates stage and commit nothing"
            );
            assert!(
                sink.projection_calls().is_empty(),
                "{case}: the gates project nothing"
            );
        }

        // A write following a non-durable write is accepted on the content key
        // with no gate session request: the only request is the one non-durable
        // write (no durable query request drains the pending durable step).
        let sink = MemWriteSink::new();
        sink.set_db_present(true);
        let spy = SeamSpy::new(&sink);
        spy.set_pending_durable(true);
        write_project_authored_with(&spy, root, std::slice::from_ref(&write), &[], &authored)
            .unwrap();
        let calls = spy.calls();
        assert_eq!(
            calls.last().copied(),
            Some("request"),
            "the non-durable write request is the last seam call: {calls:?}"
        );
        let requests = sink.requests();
        let last = requests
            .last()
            .expect("the non-durable write request is sent");
        assert_eq!(
            last.operation, "write",
            "the last request is the non-durable write"
        );
        assert!(!last.durable, "the write request is non-durable");
        assert_eq!(
            requests.len(),
            1,
            "only the one non-durable write request is sent, with no gate durable query: {requests:?}"
        );
        assert!(
            sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty(),
            "the session-routed write path stages nothing locally"
        );

        // A real external edit still reads stale with no gate session request:
        // the refusal is the last seam call and no request is sent.
        let sink = MemWriteSink::new();
        sink.set_db_present(true);
        let spy = SeamSpy::new(&sink);
        spy.set_external_edit(true);
        let msg =
            write_project_authored_with(&spy, root, std::slice::from_ref(&write), &[], &authored)
                .unwrap_err()
                .to_string();
        assert!(msg.contains(STALE), "{msg}");
        let calls = spy.calls();
        assert_eq!(
            calls.last().copied(),
            Some("refusal_message"),
            "the external edit refuses before any write request: {calls:?}"
        );
        let requests = sink.requests();
        assert!(
            requests.is_empty(),
            "the gate sends no session request: {requests:?}"
        );
    }

    /// The incident-edge rewrite decision table over [`MemWriteSink`]: a node
    /// rewrite (rename or delete) rewrites both halves of the incident edge
    /// together — the source's out half and the target's in half — and leaves
    /// no dangling pairing. [`write_through_with`] is the atomic rewrite, the
    /// set variant its delete-carrying form (one commit per rewrite), and
    /// [`check_edge_pairing`] over the node set the sink replays proves the
    /// rewrite dropped no edge on one side.
    #[test]
    fn incident_edges_survive_node_rewrites_rename_and_delete() {
        let req = |name: &str| node("requirements", "requirement", name);
        let mut a = req("a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        let mut b = req("b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));

        // --- RENAME: author A --contains--> B, then rewrite B -> C. ---
        let root = std::path::Path::new("/mem/incident-rename");
        let path = |name: &str| node_file_path(root, Layer::Requirements, "requirement", name);
        let sink = MemWriteSink::new();
        write_through_with(&sink, root, &[a.clone(), b.clone()]).unwrap();
        assert!(check_edge_pairing(&sink.read_existing_nodes(root).unwrap()).is_ok());

        // The rewrite: B's file is gone, C carries the FQN plus the incoming
        // edge, and A's out-edge target is re-pointed to C.
        let mut a_renamed = req("a");
        a_renamed
            .out
            .push(out_edge("contains", "requirements.requirement.c"));
        let mut c = req("c");
        c.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));
        super::write::write_set_with(
            &sink,
            root,
            &[a_renamed.clone(), c.clone()],
            std::slice::from_ref(&path("b")),
        )
        .unwrap();

        assert_eq!(sink.file(&path("b")), None, "the renamed-away file is gone");
        let nodes = sink.read_existing_nodes(root).unwrap();
        assert_eq!(nodes, vec![a_renamed.clone(), c.clone()]);
        assert!(
            check_edge_pairing(&nodes).is_ok(),
            "a rename must leave no dangling pairing"
        );
        assert_eq!(
            sink.commits().last(),
            Some(&(vec![path("a"), path("c")], vec![path("b")])),
            "the rename lands its rewrite and deletion in one commit"
        );
        assert!(sink.restores().is_empty());

        // --- DELETE: author A --contains--> B, then delete B. ---
        let root = std::path::Path::new("/mem/incident-delete");
        let path = |name: &str| node_file_path(root, Layer::Requirements, "requirement", name);
        let sink = MemWriteSink::new();
        write_through_with(&sink, root, &[a.clone(), b.clone()]).unwrap();
        assert!(check_edge_pairing(&sink.read_existing_nodes(root).unwrap()).is_ok());

        // The rewrite: A's out-edge to B is removed and B's file is gone.
        let a_deleted = req("a");
        super::write::write_set_with(
            &sink,
            root,
            std::slice::from_ref(&a_deleted),
            std::slice::from_ref(&path("b")),
        )
        .unwrap();

        assert_eq!(sink.file(&path("b")), None, "the deleted node file is gone");
        let nodes = sink.read_existing_nodes(root).unwrap();
        assert_eq!(
            nodes,
            vec![a_deleted],
            "the referencing file drops the incident edge"
        );
        assert!(
            check_edge_pairing(&nodes).is_ok(),
            "a delete must leave no dangling pairing"
        );
        assert!(sink.restores().is_empty());
    }

    /// The strict add/update decision table over [`MemWriteSink`]: the
    /// `refuse_if_present` gate refuses a present identity (naming update/rm)
    /// and passes an absent one; `apg node update`'s pure builder over the
    /// sink's node set (the production builder + write sequence at the seam) is
    /// edge-preserving — merging body/properties (set + explicit unset) while
    /// keeping the immutable identity and the exact out/in edge content — and
    /// refuses an absent node. Each accepted update lands at its derived path
    /// in one commit.
    #[test]
    fn update_node_file_preserves_edges_and_merges_body_and_properties() {
        let root = std::path::Path::new("/mem/node-update");
        let path = |name: &str| node_file_path(root, Layer::Requirements, "requirement", name);
        let mut a = node("requirements", "requirement", "a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        a.properties.insert("a".to_string(), "0".to_string());
        a.properties.insert("b".to_string(), "2".to_string());
        let mut b = node("requirements", "requirement", "b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));
        let sink = MemWriteSink::new();
        write_through_with(&sink, root, &[a.clone(), b.clone()]).unwrap();

        // refuse_if_present: a present FQN is refused, naming update/rm.
        let err = refuse_if_present(
            sink.file(&path("a")).is_some(),
            &fqn(Layer::Requirements, "requirement", "a"),
            "apg node update",
            "apg node rm",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("already exists"), "{err}");
        assert!(err.contains("apg node update"), "{err}");
        assert!(err.contains("apg node rm"), "{err}");
        // An absent FQN passes the same gate.
        assert!(
            refuse_if_present(
                sink.file(&path("ghost")).is_some(),
                "requirements.requirement.ghost",
                "apg node update",
                "apg node rm",
            )
            .is_ok()
        );

        // `apg node update` over the sink's node set: body set, properties
        // MERGE ({a:0,b:2} -> --property a=1 -> {a:1,b:2}), the immutable
        // identity kept, and the exact out/in edge content untouched.
        let base = sink.read_existing_nodes(root).unwrap();
        let change = crate::node_cmd::build_change_over(
            &base,
            &[],
            root,
            "node",
            &[
                "update".to_string(),
                "requirements".to_string(),
                "requirement".to_string(),
                "a".to_string(),
                "--body".to_string(),
                "new body".to_string(),
                "--property".to_string(),
                "a=1".to_string(),
            ],
        )
        .unwrap();
        let updated = change.writes[0].clone();
        super::write::write_set_with(&sink, root, &change.writes, &change.deletes).unwrap();
        assert_eq!(updated.body, "new body");
        assert_eq!(
            updated.properties,
            BTreeMap::from([
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "2".to_string()),
            ]),
            "omitting --unset-property must never drop a key"
        );
        assert_eq!(updated.layer, "requirements");
        assert_eq!(updated.node_type, "requirement");
        assert_eq!(updated.name, "a");
        assert_eq!(updated.out, a.out, "out-edges must be preserved");
        assert_eq!(updated.in_edges, a.in_edges, "in-edges must be preserved");
        assert_eq!(
            sink.read_existing_nodes(root).unwrap()[0],
            updated,
            "the merged node lands at its derived path"
        );

        // A second update reads the just-written state back through the sink:
        // `--unset-property b` removes exactly the named key and an omitted
        // `--body` is preserved.
        let base = sink.read_existing_nodes(root).unwrap();
        let change = crate::node_cmd::build_change_over(
            &base,
            &[],
            root,
            "node",
            &[
                "update".to_string(),
                "requirements".to_string(),
                "requirement".to_string(),
                "a".to_string(),
                "--unset-property".to_string(),
                "b".to_string(),
            ],
        )
        .unwrap();
        let updated = change.writes[0].clone();
        super::write::write_set_with(&sink, root, &change.writes, &change.deletes).unwrap();
        assert_eq!(
            updated.properties,
            BTreeMap::from([("a".to_string(), "1".to_string())]),
            "an explicit unset removes exactly the named key"
        );
        assert_eq!(updated.body, "new body", "omitted --body is preserved");
        assert_eq!(
            sink.commits().len(),
            3,
            "initial write plus one commit per update"
        );
        assert!(sink.restores().is_empty());

        // An absent node is refused before any update is computed.
        let base = sink.read_existing_nodes(root).unwrap();
        let err = crate::node_cmd::build_change_over(
            &base,
            &[],
            root,
            "node",
            &[
                "update".to_string(),
                "requirements".to_string(),
                "requirement".to_string(),
                "ghost".to_string(),
            ],
        )
        .err()
        .expect("an update of an absent node must be refused")
        .to_string();
        assert!(err.contains("does not exist"), "{err}");
    }

    /// The delete-set decision table over [`MemWriteSink`]: a delete path
    /// paired with the referencing neighbour's rewrite lands as one commit —
    /// the neighbour's out half dropped and the deleted file gone, pairing
    /// clean — and a delete path that is ALREADY ABSENT is success, not a
    /// rollback: the removal is idempotent and the neighbour in the same set
    /// is still rewritten and committed, with no restore.
    #[test]
    fn tolerant_delete_rewrites_referencing_out_halves_and_commits_once() {
        let req = |name: &str| node("requirements", "requirement", name);
        let mut a = req("a");
        a.out
            .push(out_edge("contains", "requirements.requirement.b"));
        let mut b = req("b");
        b.in_edges
            .push(in_edge("contains", "requirements.requirement.a"));

        // --- Present delete: A --contains--> B committed, then B's file is
        // removed and A's referencing out half is stripped in one mutation. ---
        let root = std::path::Path::new("/mem/tolerant-delete");
        let path = |name: &str| node_file_path(root, Layer::Requirements, "requirement", name);
        let sink = MemWriteSink::new();
        write_through_with(&sink, root, &[a.clone(), b.clone()]).unwrap();
        assert!(check_edge_pairing(&sink.read_existing_nodes(root).unwrap()).is_ok());

        let a2 = req("a");
        super::write::write_set_with(
            &sink,
            root,
            std::slice::from_ref(&a2),
            std::slice::from_ref(&path("b")),
        )
        .unwrap();
        assert_eq!(
            sink.file(&path("b")),
            None,
            "the deleted node file must be gone"
        );
        let nodes = sink.read_existing_nodes(root).unwrap();
        assert_eq!(
            nodes,
            vec![a2.clone()],
            "the referencing file drops the incident edge"
        );
        assert!(check_edge_pairing(&nodes).is_ok());
        assert_eq!(
            sink.commits().last(),
            Some(&(vec![path("a")], vec![path("b")])),
            "the delete and its rewrite land as one commit"
        );
        assert!(sink.restores().is_empty());

        // --- Tolerant delete: the delete path is ALREADY ABSENT (an earlier
        // partial write removed it) while the neighbour still carries the
        // dangling out half. The set that deletes the absent path and rewrites
        // the neighbour succeeds — no NotFound, no rollback — and lands the
        // rewrite plus the recorded deletion in one commit. ---
        let root2 = std::path::Path::new("/mem/tolerant-delete-absent");
        let path2 = |name: &str| node_file_path(root2, Layer::Requirements, "requirement", name);
        let mut c = req("c");
        c.out
            .push(out_edge("contains", "requirements.requirement.d"));
        let sink = MemWriteSink::new();
        // D's file has already been removed: seed the neighbour alone.
        sink.seed_node(root2, &c).unwrap();

        let c2 = req("c");
        super::write::write_set_with(
            &sink,
            root2,
            std::slice::from_ref(&c2),
            std::slice::from_ref(&path2("d")),
        )
        .expect("an already-absent delete path is success, never a rollback");

        assert_eq!(
            sink.file(&path2("d")),
            None,
            "the already-absent path stays absent — no rollback restores it"
        );
        let nodes = sink.read_existing_nodes(root2).unwrap();
        assert_eq!(
            nodes,
            vec![c2.clone()],
            "the neighbour in the same set must still be rewritten"
        );
        assert!(check_edge_pairing(&nodes).is_ok());
        assert_eq!(
            sink.commits(),
            vec![(vec![path2("c")], vec![path2("d")])],
            "the tolerant delete is exactly one commit carrying the rewrite and the recorded deletion"
        );
        assert!(
            sink.restores().is_empty(),
            "no rollback on a tolerant delete"
        );
    }

    /// An implementation constraint's `applies-to` Language scope lands at the
    /// write seam: an `applies-to` edge naming a `LANGUAGE_ROOTS` id the
    /// scanned/planned universes never produced (`rust` on a Go-only checkout)
    /// is admitted by the funnel, lands in the durable node file (rendered
    /// bytes, one commit) and its projection delta carries the `AppliesTo` edge
    /// with its properties intact. A target that is not a Language identity (an
    /// authored node FQN or another code FQN) is refused naming the kind and the
    /// target, before anything is written, projected or committed.
    #[test]
    fn applies_to_scope_lands_in_projection_and_export_and_refuses_non_language() {
        const LAW: &str = "implementation.constraint.language-scope";
        let root = std::path::Path::new("/mem/applies-to");
        let law_path = node_file_path(root, Layer::Implementation, "constraint", "language-scope");
        let none = BTreeSet::new();

        // A non-Language target is refused at the same funnel: neither an
        // authored node FQN nor another code FQN is a Language identity, and a
        // refused write lands no node file, commit or projection.
        for (n, target) in ["solution.component.payments", "fixture.mod.Store"]
            .into_iter()
            .enumerate()
        {
            let name = format!("wrong-scope-{n}");
            let mut bad = node("implementation", "constraint", &name);
            bad.out.push(out_edge("applies-to", target));
            let sink = MemWriteSink::new();
            let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
            let (p, w) = (projection.clone(), vec![bad]);
            let msg = write_project_with_sink(
                &sink,
                root,
                &BTreeSet::from([Layer::Implementation]),
                move |route| {
                    apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &[], &p)
                },
            )
            .unwrap_err()
            .to_string();
            assert!(
                msg.contains("applies-to"),
                "the refusal must name the kind: {msg}"
            );
            assert!(
                msg.contains(target),
                "the refusal must name the refused target: {msg}"
            );
            assert!(
                sink.files().is_empty()
                    && sink.writes().is_empty()
                    && sink.deletes().is_empty()
                    && sink.commits().is_empty()
                    && sink.projection_calls().is_empty(),
                "a refused applies-to write must not land a file, commit or projection"
            );
        }

        // A tier-4 constraint narrowing its scope to `rust` — a Language
        // identity neither universe carries (the Go-only checkout never scanned
        // it) and no node file pairs.
        let mut props = NodeProperties::new();
        props.insert("reason".to_string(), "tier-4".to_string());
        let mut law = node("implementation", "constraint", "language-scope");
        law.body = "Tier-4 code obeys this rule.".to_string();
        let mut applies = out_edge("applies-to", "rust");
        applies.properties = props.clone();
        law.out.push(applies);
        assert!(
            validate_change_over(root, &[], std::slice::from_ref(&law), &[], &none, &none).is_ok(),
            "an applies-to Language identity needs no scanned/planned code universe"
        );

        let sink = MemWriteSink::new();
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let (p, w) = (projection.clone(), vec![law.clone()]);
        write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Implementation]),
            move |route| {
                apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &[], &p)
            },
        )
        .unwrap();

        // The durable export: the node file bytes under apg/layers/** carry the
        // body and the applies-to edge with its properties, in one commit.
        let written = sink
            .file(&law_path)
            .expect("the applies-to constraint must land its node file");
        assert_eq!(
            written,
            render_node(&law).unwrap().into_bytes(),
            "the exported node file is the rendered applies-to constraint"
        );
        let back: NodeFile = serde_json::from_slice(&written).unwrap();
        assert_eq!(back.body, "Tier-4 code obeys this rule.");
        let edge = back
            .out
            .iter()
            .find(|oe| oe.kind == "applies-to")
            .expect("the applies-to edge must be written");
        assert_eq!(edge.target, "rust");
        assert_eq!(
            edge.properties.get("reason").map(String::as_str),
            Some("tier-4")
        );
        assert_eq!(sink.commits().len(), 1, "one durable mutation commits once");

        // The projection delta carries the AppliesTo edge (properties intact)
        // and the Constraint node row.
        let calls = sink.projection_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].0,
            BTreeSet::from([fqn(Layer::Implementation, "constraint", "language-scope")])
        );
        assert_eq!(
            calls[0].1.iter().find_map(|r| match r {
                Record::AppliesTo {
                    from,
                    to,
                    properties,
                } if from == LAW && to == "rust" => {
                    Some(properties.clone())
                }
                _ => None,
            }),
            Some(props),
            "the projection delta carries the AppliesTo edge with its properties"
        );
        let projection = projection.borrow();
        assert!(projection.has_node("Constraint", LAW));
        assert!(projection.has_edge("AppliesTo", LAW, "rust"));
    }

    /// The write path is decoupled from the database: its code-ref admission
    /// runs over the caller-supplied `scanned`/`planned` universes (never a db
    /// handle), so an `implemented-by` target absent from both is refused as
    /// `spec drift` naming the FQN before anything is staged, projected or
    /// committed; a planned FQN (the Pending universe) is accepted and recorded
    /// durably (one node file, one commit); and a scanned FQN is accepted with
    /// its projection delta (the Component row + its SpecImplementedBy edge)
    /// applied write-through. The db-absent refusal naming `db.lbug` and the
    /// scan-first remedy is the `code_universes` database probe, not this write
    /// path.
    #[test]
    fn write_project_decoupled_from_db_records_an_unscanned_code_ref_unvalidated() {
        let root = std::path::Path::new("/mem/decoupled");
        let scanned = code_universe(&["go.fixture.mod.Store"]);
        let planned = code_universe(&["fixture.mod.Widget"]);
        let component = |name: &str, target: &str| {
            let mut c = node("solution", "component", name);
            c.out.push(out_edge("implemented-by", target));
            c
        };

        // (a) A target in neither universe is drift: refused naming the FQN
        // before any stage, projection or commit.
        let sink = MemWriteSink::new();
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let (p, w, sc, pl) = (
            projection.clone(),
            vec![component("drift-sys", "fixture.mod.Gone")],
            scanned.clone(),
            planned.clone(),
        );
        let msg = write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Solution]),
            move |route| apply_write_delta(root, route, &w, &sc, &pl, &[], &p),
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("spec drift"), "expected drift refusal: {msg}");
        assert!(msg.contains("fixture.mod.Gone"), "{msg}");
        assert!(
            sink.files().is_empty()
                && sink.writes().is_empty()
                && sink.deletes().is_empty()
                && sink.commits().is_empty()
                && sink.projection_calls().is_empty(),
            "a refused drift write lands nothing"
        );

        // (b) A planned FQN is Pending, not drift: accepted and recorded
        // durably (one node file carrying the claim, one commit, projected).
        let sink = MemWriteSink::new();
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let (p, w, sc, pl) = (
            projection.clone(),
            vec![component("pending-sys", "fixture.mod.Widget")],
            scanned.clone(),
            planned.clone(),
        );
        write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Solution]),
            move |route| apply_write_delta(root, route, &w, &sc, &pl, &[], &p),
        )
        .unwrap();
        let pending_path = node_file_path(root, Layer::Solution, "component", "pending-sys");
        let back: NodeFile = serde_json::from_slice(
            &sink
                .file(&pending_path)
                .expect("the pending code ref must be recorded durably"),
        )
        .unwrap();
        assert!(
            back.out
                .iter()
                .any(|oe| oe.kind == "implemented-by" && oe.target == "fixture.mod.Widget"),
            "the pending code ref must be recorded durably"
        );
        assert_eq!(sink.commits().len(), 1);
        assert!(
            projection
                .borrow()
                .has_node("Component", "solution.component.pending-sys")
        );
        assert!(projection.borrow().has_edge(
            "SpecImplementedBy",
            "solution.component.pending-sys",
            "fixture.mod.Widget"
        ));

        // (c) A scanned FQN is Real: accepted with its projection delta applied.
        let sink = MemWriteSink::new();
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let (p, w, sc, pl) = (
            projection.clone(),
            vec![component("known-sys", "go.fixture.mod.Store")],
            scanned.clone(),
            planned.clone(),
        );
        write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Solution]),
            move |route| apply_write_delta(root, route, &w, &sc, &pl, &[], &p),
        )
        .unwrap();
        let projection = projection.borrow();
        assert!(
            projection.has_node("Component", "solution.component.known-sys"),
            "the projection delta must be applied write-through"
        );
        assert!(projection.has_edge(
            "SpecImplementedBy",
            "solution.component.known-sys",
            "go.fixture.mod.Store"
        ));
    }

    /// A durable node mutation must not drop a pre-existing transient
    /// `Feedback -[:Reviews]-> <node>` pairing: the projection apply
    /// DETACH-deletes every changed FQN, so the transient records must be
    /// re-merged in the same apply. Over the in-memory projection double and
    /// [`MemWriteSink`]: a durable-only delta drops the Reviews edge (the
    /// fix-reviews-edge bug), while the same durable mutation with the transient
    /// records appended to the projection apply (the `apply_write` projection
    /// assembly) leaves the Feedback node and its Reviews pairing intact in the
    /// projection and the updated node file in the durable store.
    #[test]
    fn durable_mutation_preserves_transient_review_pairing() {
        let root = std::path::Path::new("/mem/review-pairing");
        let req_fqn = "requirements.requirement.timer";
        let feedback_fqn = "foo/feedback-1";
        let transient = vec![
            Record::Feedback {
                fqn: feedback_fqn.to_string(),
                body: "review".to_string(),
                status: "open".to_string(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: feedback_fqn.to_string(),
                to: req_fqn.to_string(),
            },
        ];

        let mut timer = node("requirements", "requirement", "timer");
        timer.body = "prior".to_string();
        let sink = MemWriteSink::new();
        sink.seed_node(root, &timer).unwrap();

        // Prior state: the durable node + the transient review pair projected.
        let seeded = || {
            let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
            let base = records_for_nodes(std::slice::from_ref(&timer)).unwrap();
            projection.borrow_mut().apply(&BTreeSet::new(), &base);
            projection.borrow_mut().apply(&BTreeSet::new(), &transient);
            assert!(projection.borrow().has_node("Feedback", feedback_fqn));
            assert!(
                projection
                    .borrow()
                    .has_edge("Reviews", feedback_fqn, req_fqn)
            );
            projection
        };
        let _prior = seeded();

        // Without the transient re-merge, a DETACH of the changed FQN takes the
        // incident Reviews edge with it.
        let mut updated = timer.clone();
        updated.body = "revised".to_string();
        let writes = vec![updated];
        let delete_fqns = BTreeSet::from([req_fqn.to_string()]);
        let dropped = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let base = records_for_nodes(std::slice::from_ref(&timer)).unwrap();
        dropped.borrow_mut().apply(&BTreeSet::new(), &base);
        dropped.borrow_mut().apply(&BTreeSet::new(), &transient);
        dropped
            .borrow_mut()
            .apply(&delete_fqns, &records_for_nodes(&writes).unwrap());
        assert!(
            dropped.borrow().has_node("Feedback", feedback_fqn),
            "the Feedback node is not a changed FQN, so it survives"
        );
        assert!(
            !dropped.borrow().has_edge("Reviews", feedback_fqn, req_fqn),
            "a changed-FQN DETACH drops the incident transient Reviews edge unless the transient records are re-merged"
        );

        // With the transient records re-merged in the same projection apply,
        // the pairing survives the durable mutation (one node file, one commit).
        let projection = seeded();
        let (p, w, tr) = (projection.clone(), writes.clone(), transient.clone());
        write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Requirements]),
            move |route| {
                apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &tr, &p)
            },
        )
        .unwrap();
        let projection = projection.borrow();
        assert!(
            projection.has_node("Feedback", feedback_fqn),
            "the transient Feedback node must survive the durable mutation"
        );
        assert!(
            projection.has_edge("Reviews", feedback_fqn, req_fqn),
            "the transient Reviews pairing must survive the durable mutation"
        );
        let req_path = node_file_path(root, Layer::Requirements, "requirement", "timer");
        let back: NodeFile = serde_json::from_slice(&sink.file(&req_path).unwrap()).unwrap();
        assert_eq!(
            back.body, "revised",
            "the durable node file carries the update"
        );
        assert_eq!(sink.commits().len(), 1, "one durable mutation commits once");
    }

    /// Projection equals sources as a two-way equality over NODES AND EDGES,
    /// pure in memory: the durable node files (ingested through `ingest_nodes`)
    /// plus the transient plan/feedback records project, through the
    /// projection-only seam, into the exact `(label, fqn)` node set and
    /// `(table, from, to)` edge set the source records describe — no duplicate
    /// node row, and neither direction has residue. Covers the authored edge
    /// kinds the fixture carries (Contains/Requires/DrivenBy/Realises/
    /// SpecImplementedBy/Uses/Represents/IsRole/Reads/Writes/Calls/Details)
    /// plus the transient Gates/Reviews, with the code-target edges kept by the
    /// `from ∈ metadata FQNs` scope.
    #[test]
    fn projection_equals_sources_two_way_nodes_and_edges() {
        let store = "go.fixture.mod.Store";
        let scanned = code_universe(&[store]);

        // Durable sources: the valid model plus a note whose `details` edge
        // targets scanned code (a code endpoint has no node file) and the
        // component's `implemented-by` claim.
        let mut nodes = valid_model();
        add_out(
            &mut nodes,
            "solution",
            "component",
            "order-handler",
            "implemented-by",
            store,
        );
        let mut notes = node("implementation", "note", "notes");
        notes.out.push(out_edge("details", store));
        nodes.push(notes);
        let mut source_records = ingest_nodes(&nodes, &scanned, &BTreeSet::new()).unwrap();

        // Transient sources (in memory): two plan phases + Gates, a feedback
        // mirror's Feedback + Reviews pair.
        source_records.extend([
            Record::PlanPhase {
                fqn: "foo/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::PlanPhase {
                fqn: "foo/plan.phase-02".into(),
                number: 2,
                title: "P2".into(),
                deliverable: "D".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Gates {
                from: "foo/plan.phase-02".into(),
                to: "foo/plan.phase-01".into(),
            },
            Record::Feedback {
                fqn: "foo/feedback-1".into(),
                body: "review".into(),
                status: "open".into(),
                disposition: String::new(),
            },
            Record::Reviews {
                from: "foo/feedback-1".into(),
                to: "requirements.requirement.place-order".into(),
            },
        ]);

        let expected_nodes: BTreeSet<(String, String)> = source_records
            .iter()
            .filter_map(crate::artifacts::node_label_fqn)
            .map(|(l, f)| (l.to_string(), f.to_string()))
            .collect();
        let metadata_fqns: BTreeSet<&str> =
            expected_nodes.iter().map(|(_, f)| f.as_str()).collect();
        let expected_edges: BTreeSet<(String, String, String)> = source_records
            .iter()
            .filter_map(crate::artifacts::edge_merge)
            .filter(|(_, from, _, _)| metadata_fqns.contains(from))
            .map(|(t, f, to, _)| (t.to_string(), f.to_string(), to.to_string()))
            .collect();

        // Project the whole source set into an empty in-memory projection
        // through the projection-only seam: one apply, no node-file write and no
        // commit.
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let p = projection.clone();
        project_only(&BTreeSet::new(), &source_records, &|fqns, recs| {
            p.borrow_mut().apply(fqns, recs);
            Ok(())
        })
        .unwrap();
        let projection = projection.borrow();
        let node_rows = projection.node_rows.clone();
        let db_nodes: BTreeSet<(String, String)> = node_rows.iter().cloned().collect();
        assert_eq!(
            node_rows.len(),
            db_nodes.len(),
            "no duplicate node row per (label, fqn): {node_rows:?}"
        );
        let db_edges: BTreeSet<(String, String, String)> = projection
            .edge_rows
            .iter()
            .filter(|(_, from, _)| metadata_fqns.contains(from.as_str()))
            .cloned()
            .collect();
        assert_eq!(
            db_nodes, expected_nodes,
            "nodes: projection − sources and sources − projection must both be empty"
        );
        assert_eq!(
            db_edges, expected_edges,
            "edges: projection − sources and sources − projection must both be empty"
        );
    }

    /// A cross-layer edge write covers both endpoints' layers: the authored
    /// layer union `{domain, requirements}` demands `review:requirements`
    /// through the shared predecessor map, so the gate refuses while the landed
    /// requirements write stales it — before anything is staged, projected or
    /// committed, both endpoint files untouched — and once current the same edge
    /// lands both halves in one commit with both endpoints projected.
    #[test]
    fn layer_write_precondition_covers_both_layers_of_a_cross_layer_edge() {
        let root = std::path::Path::new("/mem/precondition-edge");
        let req_fqn = "requirements.requirement.place-order";
        let mut req = node("requirements", "requirement", "place-order");
        req.body = "A customer can place an order.".to_string();
        let req_path = node_file_path(root, Layer::Requirements, "requirement", "place-order");
        let svc_path = node_file_path(root, Layer::Domain, "service", "checkout");
        let authored = BTreeSet::from([Layer::Domain, Layer::Requirements]);
        let sink = MemWriteSink::new();
        sink.seed_node(root, &req).unwrap();
        let base_bytes = sink.file(&req_path).unwrap();

        // Both endpoint halves of the one cross-layer edge.
        let edge_writes = || {
            let mut svc = node("domain", "service", "checkout");
            svc.out.push(out_edge("driven-by", req_fqn));
            let mut target = req.clone();
            target
                .in_edges
                .push(in_edge("driven-by", "domain.service.checkout"));
            vec![svc, target]
        };

        let expected_stamps = super::write::required_predecessors(&authored, false);
        assert_eq!(
            expected_stamps,
            vec![StampName::Requirements],
            "the edge write's union of both endpoint layers' rules demands review:requirements"
        );
        sink.set_predecessor_failure(Some(
            "predecessor review is stale (the content changed since the stamp was issued): missing: review:requirements",
        ));
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let (p, w) = (projection.clone(), edge_writes());
        let msg = write_project_with_sink(&sink, root, &authored, move |route| {
            apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &[], &p)
        })
        .unwrap_err()
        .to_string();
        assert!(msg.contains("review:requirements"), "{msg}");
        assert!(
            msg.contains("stale (the content changed since the stamp was issued)"),
            "{msg}"
        );
        assert_eq!(
            sink.predecessor_checks(),
            vec![expected_stamps],
            "the union's required names reach the gate"
        );
        assert!(
            sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty(),
            "a refused cross-layer edge stages and commits nothing"
        );
        assert!(
            sink.projection_calls().is_empty(),
            "a refused cross-layer edge projects nothing"
        );
        assert_eq!(
            sink.file(&svc_path),
            None,
            "a refused cross-layer edge must not land the domain endpoint"
        );
        assert_eq!(
            sink.file(&req_path),
            Some(base_bytes),
            "a refused cross-layer edge leaves the existing endpoint byte-identical"
        );
        assert_eq!(sink.read_existing_nodes(root).unwrap(), vec![req.clone()]);

        // A current predecessor lets the same edge land on both endpoints.
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let (p, w) = (projection.clone(), edge_writes());
        write_project_with_sink(&sink, root, &authored, move |route| {
            apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &[], &p)
        })
        .unwrap();
        let nodes = sink.read_existing_nodes(root).unwrap();
        let svc = nodes
            .iter()
            .find(|n| n.node_type == "service")
            .expect("the landed edge must write the domain endpoint");
        assert!(
            svc.out
                .iter()
                .any(|oe| oe.kind == "driven-by" && oe.target == req_fqn),
            "the landed edge must carry the service's out half"
        );
        let target_req = nodes.iter().find(|n| n.node_type == "requirement").unwrap();
        assert!(
            target_req
                .in_edges
                .iter()
                .any(|ie| ie.kind == "driven-by" && ie.source == "domain.service.checkout"),
            "the landed edge must carry the requirement's in half"
        );
        assert_eq!(
            sink.commits(),
            vec![(vec![svc_path, req_path], Vec::new())],
            "one cross-layer edge write commits once carrying both endpoints"
        );
        let projection = projection.borrow();
        assert!(projection.has_node("Service", "domain.service.checkout"));
        assert!(projection.has_node("Requirement", req_fqn));
        assert!(projection.has_edge("DrivenBy", "domain.service.checkout", req_fqn));
    }

    /// The two exemptions — a `global` write and an `implementation` write —
    /// demand no predecessor and land with an empty stamp log; the requirements
    /// write, while the delta touches the global layer, demands `review:global`
    /// and is refused while it is missing, then lands once current: one node
    /// file, one commit and one projected row.
    #[test]
    fn layer_write_precondition_exempts_global_and_implementation_and_lands_once_stamped() {
        let root = std::path::Path::new("/mem/precondition-exempt");
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let sink = MemWriteSink::new();

        // (1) A global-layer write is exempt: it demands no predecessor at all.
        let mut law = node("global", "constraint", "gated-law");
        law.body = "Every mutation obeys its boundary.".to_string();
        let law_path = node_file_path(root, Layer::Global, "constraint", "gated-law");
        let (p, w) = (projection.clone(), vec![law]);
        write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Global]),
            move |route| {
                apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &[], &p)
            },
        )
        .unwrap();
        assert_eq!(
            sink.predecessor_checks(),
            vec![Vec::<StampName>::new()],
            "the exempt global write demands no predecessor"
        );
        assert!(
            sink.file(&law_path).is_some(),
            "the exempt global write lands its node file"
        );
        assert_eq!(sink.commits().len(), 1, "one durable write commits once");
        assert!(
            projection
                .borrow()
                .has_node("Constraint", "global.constraint.gated-law")
        );

        // (2) An implementation-layer write is exempt too, whatever the
        // global-delta flag (the landed global write touches the global layer).
        let mut rule = node("implementation", "constraint", "gated-rule");
        rule.body = "Tier-4 code obeys this rule.".to_string();
        rule.out.push(out_edge("applies-to", "go"));
        let rule_path = node_file_path(root, Layer::Implementation, "constraint", "gated-rule");
        sink.set_global_delta_touched(true);
        let (p, w) = (projection.clone(), vec![rule]);
        write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Implementation]),
            move |route| {
                apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &[], &p)
            },
        )
        .unwrap();
        assert_eq!(
            &sink.predecessor_checks()[1..],
            &[Vec::<StampName>::new()],
            "the exempt implementation write demands no predecessor"
        );
        assert!(
            sink.file(&rule_path).is_some(),
            "the exempt implementation write lands its node file"
        );
        assert_eq!(sink.commits().len(), 2);
        assert!(
            projection
                .borrow()
                .has_node("Constraint", "implementation.constraint.gated-rule")
        );

        // (3) The requirements write demands review:global while the delta
        // touches the global layer; the missing stamp refuses it, landing no
        // node file, no commit and no projected row.
        let mut req = node("requirements", "requirement", "gated-req");
        req.body = "A gated requirement.".to_string();
        let req_path = node_file_path(root, Layer::Requirements, "requirement", "gated-req");
        sink.set_predecessor_failure(Some("missing: review:global"));
        let writes_before = sink.writes().len();
        let commits_before = sink.commits().len();
        let projections_before = sink.projection_calls().len();
        let rows_before = projection.borrow().node_rows.clone();
        let (p, w) = (projection.clone(), vec![req.clone()]);
        let msg = write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Requirements]),
            move |route| {
                apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &[], &p)
            },
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("missing: review:global"), "{msg}");
        assert_eq!(
            sink.predecessor_checks().last().unwrap(),
            &vec![StampName::Global],
            "the requirements write demands review:global when the delta touches it"
        );
        assert_eq!(
            sink.file(&req_path),
            None,
            "a refused requirements write must not land its node file"
        );
        assert_eq!(sink.writes().len(), writes_before);
        assert_eq!(sink.commits().len(), commits_before);
        assert_eq!(sink.projection_calls().len(), projections_before);
        assert_eq!(projection.borrow().node_rows, rows_before);

        // Once the predecessor is current the same write lands: its node file,
        // one commit and one projected row.
        let (p, w) = (projection.clone(), vec![req.clone()]);
        write_project_with_sink(
            &sink,
            root,
            &BTreeSet::from([Layer::Requirements]),
            move |route| {
                apply_write_delta(root, route, &w, &BTreeSet::new(), &BTreeSet::new(), &[], &p)
            },
        )
        .unwrap();
        assert!(
            sink.file(&req_path).is_some(),
            "the landed requirements write writes its node file"
        );
        assert_eq!(
            sink.commits().len(),
            commits_before + 1,
            "one durable write commits once"
        );
        assert_eq!(sink.projection_calls().len(), projections_before + 1);
        assert!(
            projection
                .borrow()
                .has_node("Requirement", "requirements.requirement.gated-req")
        );
    }

    /// Authored layers alone drive the predecessor gate (the retired e2e arm's
    /// decision, pure in memory over the stamp content-sha seam and the
    /// write-gate sink seam). A requirements-only body edit moves the
    /// requirements content sha so `review:requirements` goes stale while
    /// `review:global` stays current, and the requirements-only write gate
    /// demands only `review:global` (when the delta touches the global layer) —
    /// never the stale `review:requirements`. The refund retirement (delete
    /// `requirements.requirement.refund`, stripping the incident out halves
    /// from the referencing domain service and place-order requirement) refuses
    /// when the caller also names the domain layer (the derived-layers union
    /// demands the stale `review:requirements`), and lands when the caller
    /// names only `requirements`: the refund file is gone, the referencing out
    /// halves are stripped, the other driven-by half is kept, and the write
    /// lands in one commit.
    #[test]
    fn authored_layers_alone_drive_the_predecessor_gate() {
        use crate::artifacts::stamp::event::StampEvent;
        use crate::artifacts::stamp::gate::require_predecessor_with_log_records;
        use crate::artifacts::stamp::identity::MemoryContentSource;
        use crate::artifacts::stamp::relevant_set::stamp_sha_with_records;
        use crate::artifacts::stamp::store::StampLog;

        let project = "foo";
        let code_paths = BTreeMap::new();
        let oid = "a".repeat(40);

        // --- A requirements-only body edit moves the requirements content sha
        // (staling review:requirements) while review:global stays current. ---
        let req_path = "apg/layers/requirements/requirement/place-order.json";
        let global_path = "apg/layers/global/constraint/law.json";
        let req_before = node("requirements", "requirement", "place-order");
        let mut law = node("global", "constraint", "law");
        law.body = "Every mutation obeys its boundary.".to_string();
        let req_before_bytes = render_node(&req_before).unwrap().into_bytes();
        let law_bytes = render_node(&law).unwrap().into_bytes();
        let head: Vec<(&str, u32, &str)> = vec![
            (req_path, 0o100644, oid.as_str()),
            (global_path, 0o100644, oid.as_str()),
        ];
        let content_before = MemoryContentSource::new(
            &[
                (req_path, req_before_bytes.as_slice()),
                (global_path, law_bytes.as_slice()),
            ],
            &head,
        );
        let sha = |name: StampName, content: &MemoryContentSource| {
            stamp_sha_with_records(name, project, content, &[], &code_paths).unwrap()
        };
        let req_sha_before = sha(StampName::Requirements, &content_before);
        let global_sha = sha(StampName::Global, &content_before);

        let mut log = StampLog::new();
        for (name, stamp_sha) in [
            ("review:requirements", req_sha_before.as_str()),
            ("review:global", global_sha.as_str()),
        ] {
            log.append(StampEvent::StampIssued {
                sha: stamp_sha.to_string(),
                name: name.to_string(),
                signer: "test".to_string(),
            });
        }
        require_predecessor_with_log_records(
            project,
            &[StampName::Requirements, StampName::Global],
            &log,
            &content_before,
            &code_paths,
            &[],
        )
        .unwrap();

        let mut req_after = req_before.clone();
        req_after.body = "A customer can place an order.".to_string();
        let req_after_bytes = render_node(&req_after).unwrap().into_bytes();
        let content_after = MemoryContentSource::new(
            &[
                (req_path, req_after_bytes.as_slice()),
                (global_path, law_bytes.as_slice()),
            ],
            &head,
        );
        let req_sha_after = sha(StampName::Requirements, &content_after);
        assert_ne!(
            req_sha_after, req_sha_before,
            "a requirements body edit must move the requirements content sha"
        );
        assert_eq!(
            sha(StampName::Global, &content_after),
            global_sha,
            "a requirements body edit must leave the global content sha unchanged"
        );
        let err = require_predecessor_with_log_records(
            project,
            &[StampName::Requirements, StampName::Global],
            &log,
            &content_after,
            &code_paths,
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(
                "stale (the content changed since the stamp was issued): review:requirements"
            ),
            "{err}"
        );
        assert!(
            !err.contains("review:global"),
            "review:global stays current over the requirements body edit: {err}"
        );

        // The requirements-only write gate demands only review:global (current)
        // when the delta touches the global layer, and nothing otherwise — the
        // stale review:requirements is never required.
        let authored_req = BTreeSet::from([Layer::Requirements]);
        assert_eq!(
            super::write::required_predecessors(&authored_req, true),
            vec![StampName::Global]
        );
        assert!(
            super::write::required_predecessors(&authored_req, false).is_empty(),
            "a requirements-only write demands nothing while global is untouched"
        );
        require_predecessor_with_log_records(
            project,
            &super::write::required_predecessors(&authored_req, true),
            &log,
            &content_after,
            &code_paths,
            &[],
        )
        .expect("the requirements-only write gate passes over the stale review:requirements");

        // --- The refund retirement: delete the refund requirement and strip
        // the referencing service and place-order requirement out halves. ---
        let root = std::path::Path::new("/mem/authored-layers-gate");
        let model = crate::testutil::valid_model();
        let find = |nodes: &[NodeFile], layer: &str, node_type: &str, name: &str| {
            nodes
                .iter()
                .find(|n| n.layer == layer && n.node_type == node_type && n.name == name)
                .unwrap_or_else(|| panic!("fixture node {layer}.{node_type}.{name} is missing"))
                .clone()
        };
        let mut svc = find(&model, "domain", "service", "place-order");
        let svc_before = svc.clone();
        svc.out
            .retain(|e| !(e.kind == "driven-by" && e.target == "requirements.requirement.refund"));
        let mut place = find(&model, "requirements", "requirement", "place-order");
        let place_before = place.clone();
        place
            .out
            .retain(|e| !(e.kind == "contains" && e.target == "requirements.requirement.refund"));
        assert_ne!(
            svc.out, svc_before.out,
            "the fixture service has the refund edge"
        );
        assert_ne!(
            place.out, place_before.out,
            "the fixture requirement contains refund"
        );
        let writes = vec![svc, place];
        let refund_path = node_file_path(root, Layer::Requirements, "requirement", "refund");
        let deletes = vec![refund_path.clone()];
        let seed = |sink: &MemWriteSink| {
            for n in &model {
                sink.seed_node(root, n).unwrap();
            }
        };
        let none = BTreeSet::new();

        fn apply_retirement(
            root: &std::path::Path,
            route: &dyn WriteSink,
            writes: &[NodeFile],
            deletes: &[std::path::PathBuf],
            none: &BTreeSet<String>,
        ) -> anyhow::Result<PendingWrite> {
            let base = route.read_existing_nodes(root)?;
            validate_change_over(root, &base, writes, deletes, none, none)?;
            Ok(PendingWrite {
                apg_root: root.to_path_buf(),
                writes: writes.to_vec(),
                deletes: deletes.to_vec(),
            })
        }

        // Named with the domain layer too, the authored union demands the stale
        // review:requirements, so the write refuses before anything is staged.
        let sink = MemWriteSink::new();
        seed(&sink);
        let authored_with_domain = BTreeSet::from([Layer::Requirements, Layer::Domain]);
        assert_eq!(
            super::write::required_predecessors(&authored_with_domain, false),
            vec![StampName::Requirements],
            "naming the domain layer adds the requirements predecessor"
        );
        sink.set_predecessor_failure(Some(
            "refused: the predecessor stamp evidence is incomplete — stale (the content changed since the stamp was issued): review:requirements — issue each predecessor with `apg plan stamp foo <name>` (a stale stamp must be re-issued)",
        ));
        let err = write_project_with_sink(&sink, root, &authored_with_domain, |route| {
            apply_retirement(root, route, &writes, &deletes, &none)
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("review:requirements"), "{err}");
        assert!(
            err.contains("stale (the content changed since the stamp was issued)"),
            "{err}"
        );
        assert_eq!(
            sink.predecessor_checks(),
            vec![vec![StampName::Requirements]],
            "the authored layer union reaches the gate as review:requirements"
        );
        assert!(
            sink.writes().is_empty() && sink.deletes().is_empty() && sink.commits().is_empty(),
            "a refused retirement stages and commits nothing"
        );
        assert_eq!(
            sink.read_existing_nodes(root).unwrap().len(),
            model.len(),
            "a refused retirement leaves every fixture node in place"
        );
        let refused_svc = find(
            &sink.read_existing_nodes(root).unwrap(),
            "domain",
            "service",
            "place-order",
        );
        assert!(
            refused_svc
                .out
                .iter()
                .any(|e| e.kind == "driven-by" && e.target == "requirements.requirement.refund"),
            "a refused retirement leaves the service's refund out half in place"
        );
        assert_eq!(
            sink.file(&refund_path),
            Some(
                render_node(&find(&model, "requirements", "requirement", "refund"))
                    .unwrap()
                    .into_bytes()
            ),
            "a refused retirement leaves the refund requirement file in place"
        );

        // Named as the requirements layer alone, the same retirement lands.
        let sink = MemWriteSink::new();
        seed(&sink);
        assert!(super::write::required_predecessors(&authored_req, false).is_empty());
        write_project_with_sink(&sink, root, &authored_req, |route| {
            apply_retirement(root, route, &writes, &deletes, &none)
        })
        .unwrap();
        assert_eq!(
            sink.predecessor_checks(),
            vec![Vec::<StampName>::new()],
            "the requirements-only retirement demands no predecessor"
        );
        assert_eq!(
            sink.file(&refund_path),
            None,
            "the landed retirement must delete the refund requirement file"
        );
        let landed = sink.read_existing_nodes(root).unwrap();
        let svc_landed = find(&landed, "domain", "service", "place-order");
        assert!(
            !svc_landed
                .out
                .iter()
                .any(|e| e.kind == "driven-by" && e.target == "requirements.requirement.refund"),
            "the domain service must drop its driven-by out half to the removed requirement"
        );
        assert!(
            svc_landed.out.iter().any(
                |e| e.kind == "driven-by" && e.target == "requirements.requirement.place-order"
            ),
            "the domain service must keep its other driven-by out half"
        );
        let place_landed = find(&landed, "requirements", "requirement", "place-order");
        assert!(
            !place_landed
                .out
                .iter()
                .any(|e| e.target == "requirements.requirement.refund"),
            "the place-order requirement must drop its contains out half to the removed requirement"
        );
        assert!(
            !landed.iter().any(|n| n.layer == "requirements"
                && n.node_type == "requirement"
                && n.name == "refund"),
            "the retired requirement is gone from the landed set"
        );
        assert!(
            check_edge_pairing(&landed).is_ok(),
            "the landed model keeps every edge paired"
        );
        assert_eq!(
            sink.commits(),
            vec![(
                vec![
                    node_file_path(root, Layer::Domain, "service", "place-order"),
                    node_file_path(root, Layer::Requirements, "requirement", "place-order"),
                ],
                vec![refund_path],
            )],
            "the retirement lands its two rewrites and one delete in one commit"
        );
        assert!(sink.restores().is_empty());
        assert!(
            sink.projection_calls().is_empty(),
            "the retirement apply closure does not project"
        );
    }

    /// The requirements body-edit staleness decision, pure in memory over the
    /// stamp content-sha and gate seam. A later-tier `driven-by` edge into the
    /// reviewed requirement changes the node file's raw bytes (its in-edge
    /// half) but not the structured content sha (in-edges excluded), so
    /// `review:requirements` and `lint:requirements` stay current; a
    /// requirements body edit then moves the content sha and makes both stale.
    #[test]
    fn requirements_body_edit_stales_predecessor_tier_stamps() {
        use crate::artifacts::stamp::event::StampEvent;
        use crate::artifacts::stamp::gate::{GateRefusal, gate_refusal_with_log};
        use crate::artifacts::stamp::identity::MemoryContentSource;
        use crate::artifacts::stamp::relevant_set::stamp_sha_with_records;
        use crate::artifacts::stamp::store::StampLog;

        let project = "foo";
        let code_paths = BTreeMap::new();
        let oid = "a".repeat(40);
        let req_path = "apg/layers/requirements/requirement/place-order.json";
        let global_path = "apg/layers/global/constraint/law.json";
        let mut req = node("requirements", "requirement", "place-order");
        req.body = "A customer orders online.".to_string();
        let mut law = node("global", "constraint", "law");
        law.body = "Every mutation obeys its boundary.".to_string();
        let req_before_bytes = render_node(&req).unwrap().into_bytes();
        let law_bytes = render_node(&law).unwrap().into_bytes();
        let head: Vec<(&str, u32, &str)> = vec![
            (req_path, 0o100644, oid.as_str()),
            (global_path, 0o100644, oid.as_str()),
        ];
        let content = |req_bytes: &[u8]| {
            MemoryContentSource::new(
                &[(req_path, req_bytes), (global_path, law_bytes.as_slice())],
                &head,
            )
        };
        let sha = |content: &MemoryContentSource| {
            stamp_sha_with_records(StampName::Requirements, project, content, &[], &code_paths)
                .unwrap()
        };

        let before_content = content(&req_before_bytes);
        let before = sha(&before_content);
        let mut log = StampLog::new();
        for name in ["review:requirements", "lint:requirements"] {
            log.append(StampEvent::StampIssued {
                sha: before.clone(),
                name: name.to_string(),
                signer: "test".to_string(),
            });
        }
        let refusal = |content: &MemoryContentSource| -> GateRefusal {
            gate_refusal_with_log(
                std::path::Path::new(""),
                project,
                &[],
                false,
                &log,
                content,
                &code_paths,
            )
            .unwrap()
        };

        // Control: the later-tier driven-by edge into the reviewed requirement
        // lands in its in-edge half — the raw file bytes change, the
        // structured content sha and both requirements stamps stay current.
        let mut req_with_edge = req.clone();
        req_with_edge
            .in_edges
            .push(in_edge("driven-by", "domain.service.shipping"));
        let req_edge_bytes = render_node(&req_with_edge).unwrap().into_bytes();
        assert_ne!(
            req_edge_bytes, req_before_bytes,
            "the driven-by edge write changes the requirement file's raw bytes"
        );
        let edge_content = content(&req_edge_bytes);
        assert_eq!(
            sha(&edge_content),
            before,
            "a driven-by edge into a reviewed requirement must not move the requirements content sha"
        );
        let refused = refusal(&edge_content);
        for name in ["review:requirements", "lint:requirements"] {
            assert!(
                !refused.missing.iter().any(|n| n == name),
                "`{name}` must not be missing after the edge write: {refused:?}"
            );
            assert!(
                !refused.stale.iter().any(|n| n == name),
                "`{name}` must not be stale after the edge write: {refused:?}"
            );
        }

        // The body edit moves the content sha and stales both requirements
        // stamps (present, not missing).
        let mut req_edited = req_with_edge;
        req_edited.body = "A customer can place an order.".to_string();
        let req_edited_bytes = render_node(&req_edited).unwrap().into_bytes();
        let edited_content = content(&req_edited_bytes);
        assert_ne!(
            sha(&edited_content),
            before,
            "a requirements body edit must move the requirements content sha"
        );
        let refused = refusal(&edited_content);
        for name in ["review:requirements", "lint:requirements"] {
            assert!(
                !refused.missing.iter().any(|n| n == name),
                "`{name}` must not be missing after the body edit: {refused:?}"
            );
            assert!(
                refused.stale.iter().any(|n| n == name),
                "`{name}` must be stale after the body edit: {refused:?}"
            );
        }
    }

    /// The transient feedback-mirror pre-seed freshness decision (the retired
    /// e2e arm's decision, pure in memory over the projection double and the
    /// session `query_rows` fake): a pre-seeded `Feedback` + `Reviews` mirror —
    /// the first transient record set written to a fresh project's requirements
    /// tier mirror — projects the `Feedback` row and the `Reviews` edge, and
    /// the DB-side authored identity over that projected state folds to the
    /// same digest as the tree's assembled authored identity. No `db.lbug`
    /// open, no filesystem, git or process I/O.
    #[test]
    fn transient_feedback_mirror_preseed_keeps_the_branch_graph_fresh() {
        let store = "go.fixture.mod.Store";
        let feedback_fqn = "foo/feedback-1";

        // The pre-seeded mirror's records: the Feedback + Reviews pair, plus the
        // code placeholder the tree assembly carries for the scanned Struct the
        // Reviews edge targets (its label resolves the DB rel pair).
        let placeholder = Record::PlannedNode {
            fqn: store.to_string(),
            kind: "struct".to_string(),
            name: String::new(),
            parent: String::new(),
        };
        let feedback = Record::Feedback {
            fqn: feedback_fqn.to_string(),
            body: "review".to_string(),
            status: "open".to_string(),
            disposition: String::new(),
        };
        let reviews = Record::Reviews {
            from: feedback_fqn.to_string(),
            to: store.to_string(),
        };
        let records = vec![placeholder.clone(), feedback.clone(), reviews];

        // Tree side: the pure ingest the tree authored-digest assembler runs,
        // folded through `assembled_authored_identity`.
        let (tree_graph, _) = crate::ingest::ingest(
            records.clone(),
            &crate::ingest::IngestOptions {
                blacklist: &[],
                language: "",
                config: None,
                base: None,
                ignore: None,
                stamps: None,
            },
            None,
        );
        assert!(
            tree_graph.nodes.contains_key(feedback_fqn),
            "the tree assembly carries the Feedback node"
        );
        assert!(
            tree_graph
                .reviews
                .contains(&(feedback_fqn.to_string(), store.to_string())),
            "the tree assembly keeps the Reviews edge to the scanned code target"
        );
        let tree_identity = crate::artifacts::probe::assembled_authored_identity(&tree_graph);

        // DB side: the mirror records project into the in-memory projection
        // double (the Feedback row and the Reviews edge), with no database open.
        let projection = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let p = projection.clone();
        project_only(&BTreeSet::new(), &records, &|fqns, recs| {
            p.borrow_mut().apply(fqns, recs);
            Ok(())
        })
        .unwrap();
        let projection = projection.borrow();
        assert!(
            projection.has_node("Feedback", feedback_fqn),
            "the transient write must project the Feedback row"
        );
        assert!(
            projection.has_edge("Reviews", feedback_fqn, store),
            "the transient write must project the Reviews edge"
        );
        let db_identity = crate::artifacts::probe::seed_authored_identity_with(
            projected_authored_rows(&projection, &records),
        )
        .unwrap();
        assert_eq!(
            db_identity, tree_identity,
            "a pre-seeded feedback mirror must fold identically from the projected rows and the tree"
        );

        // Control: without the Reviews edge in the projection the DB-side fold
        // disagrees with the tree, so the equality is the Reviews row's doing.
        let partial = std::rc::Rc::new(std::cell::RefCell::new(MemProjection::new()));
        let q = partial.clone();
        project_only(&BTreeSet::new(), &records[..2], &|fqns, recs| {
            q.borrow_mut().apply(fqns, recs);
            Ok(())
        })
        .unwrap();
        let partial = partial.borrow();
        assert!(
            !partial.has_edge("Reviews", feedback_fqn, store),
            "the control projection carries no Reviews edge"
        );
        let partial_identity = crate::artifacts::probe::seed_authored_identity_with(
            projected_authored_rows(&partial, &records),
        )
        .unwrap();
        assert_ne!(
            partial_identity, tree_identity,
            "the Reviews edge row must be part of the authored identity"
        );
    }

    /// The write-path delta projection equals a fresh full-scan projection of
    /// the post-change node set, all in memory over the [`MemProjection`]
    /// double: a written node W is DETACH-deleted and re-MERGEed with only the
    /// delta records [`delta_records_for_nodes`] emits for `writes`. W's
    /// unchanged neighbour N (not in `writes`) owns the out-edge N→W and W
    /// carries the matching in-edge, so the delta must restore N→W from W's
    /// in-edge half after the DETACH dropped it; a deleted node D (in
    /// `delete_fqns`, not in `writes`) with an incident edge from an unchanged
    /// node X stays gone with its edge. If the N→W in-edge record were
    /// missing, the edge sets would disagree with the fresh full-scan
    /// projection.
    #[test]
    fn write_delta_projection_equals_full_scan_projection() {
        let n_fqn = "domain.service.n";
        let w_fqn = "domain.entity.w";
        let x_fqn = "domain.service.x";
        let d_fqn = "domain.entity.d";

        // Pre-change graph: N --reads--> W and X --reads--> D, fully paired.
        let mut n = node("domain", "service", "n");
        n.out.push(out_edge("reads", w_fqn));
        let mut w_before = node("domain", "entity", "w");
        w_before.in_edges.push(in_edge("reads", n_fqn));
        let mut x = node("domain", "service", "x");
        x.out.push(out_edge("reads", d_fqn));
        let mut d = node("domain", "entity", "d");
        d.in_edges.push(in_edge("reads", x_fqn));
        let pre_nodes = vec![n.clone(), w_before, x.clone(), d];

        // Post-change node set: W is rewritten (changed body, same edges), D
        // is deleted, and X — unchanged in the delta (not in `writes`) — has
        // the incident edge to D stripped from its source file.
        let mut w = node("domain", "entity", "w");
        w.body = "changed".to_string();
        w.in_edges.push(in_edge("reads", n_fqn));
        let writes = vec![w.clone()];
        let mut x_post = x;
        x_post.out.retain(|edge| edge.target != d_fqn);
        let post_nodes = vec![n, w, x_post];

        let scanned = BTreeSet::new();
        let planned = BTreeSet::new();

        // Seed the pre-change projection over the existing in-memory double.
        let pre_records =
            ingest_nodes(&pre_nodes, &scanned, &planned).expect("the pre-change node set ingests");
        let mut projection = MemProjection::new();
        projection.apply(&BTreeSet::new(), &pre_records);
        assert!(projection.has_edge("Reads", n_fqn, w_fqn));
        assert!(projection.has_edge("Reads", x_fqn, d_fqn));

        // The delta carries no node record for the unchanged neighbour N, and
        // its edge set includes the restored N→W record (set semantics; a
        // written-both-endpoints fixture could emit it twice, MERGE-idempotent).
        let delta = delta_records_for_nodes(&writes)
            .expect("the write delta builds from the partial node set");
        assert!(
            !delta.iter().any(|record| matches!(
                crate::artifacts::node_label_fqn(record),
                Some((_, fqn)) if fqn == n_fqn
            )),
            "the delta must contain no node record for N: {delta:?}"
        );
        let delta_edges: BTreeSet<(String, String, String)> = delta
            .iter()
            .filter_map(crate::artifacts::edge_merge)
            .map(|(table, from, to, _)| (table.to_string(), from.to_string(), to.to_string()))
            .collect();
        assert!(
            delta_edges.contains(&("Reads".to_string(), n_fqn.to_string(), w_fqn.to_string())),
            "the delta must restore N→W from W's in_edges: {delta:?}"
        );

        // Apply the write path's delete set (written FQNs ∪ deleted base FQNs)
        // plus the delta records, then compare with a fresh full projection of
        // the post-change node set.
        let delete_fqns: BTreeSet<String> = [w_fqn, d_fqn].into_iter().map(String::from).collect();
        let seeded = projection.clone();
        projection.apply(&delete_fqns, &delta);
        let full_records = ingest_nodes(&post_nodes, &scanned, &planned)
            .expect("the post-change node set ingests");
        let mut full = MemProjection::new();
        full.apply(&BTreeSet::new(), &full_records);

        let projected_nodes: BTreeSet<(String, String)> =
            projection.node_rows.iter().cloned().collect();
        let full_nodes: BTreeSet<(String, String)> = full.node_rows.iter().cloned().collect();
        assert_eq!(
            projection.node_rows.len(),
            projected_nodes.len(),
            "no duplicate node row per (label, fqn): {:?}",
            projection.node_rows
        );
        assert_eq!(
            projected_nodes, full_nodes,
            "node rows match the full projection"
        );
        assert_eq!(
            projection.edge_rows, full.edge_rows,
            "edge rows match the full projection"
        );
        assert!(
            projection.has_edge("Reads", n_fqn, w_fqn),
            "the restored N→W edge must exist after DETACH deleted it"
        );
        assert!(!projection.has_node("Entity", d_fqn));
        assert!(!projection.has_edge("Reads", x_fqn, d_fqn));

        // Control: without the unchanged neighbour's in-edge record (only
        // `records_for_nodes`, W's own node/out records), the same DETACH +
        // delta leaves N→W dropped, so the comparison against the fresh
        // full-scan projection fails.
        let mut without_in_edge_restore = seeded;
        let records_without_in_edges =
            records_for_nodes(&writes).expect("the write records build without in_edges");
        assert!(
            !records_without_in_edges
                .iter()
                .filter_map(crate::artifacts::edge_merge)
                .any(|(table, from, to, _)| table == "Reads" && from == n_fqn && to == w_fqn),
            "the control record set must omit N→W"
        );
        without_in_edge_restore.apply(&delete_fqns, &records_without_in_edges);
        assert!(!without_in_edge_restore.has_edge("Reads", n_fqn, w_fqn));
        assert_ne!(
            without_in_edge_restore.edge_rows, full.edge_rows,
            "the equality must fail when the unchanged neighbour's in-edge record is missing"
        );
    }
}
