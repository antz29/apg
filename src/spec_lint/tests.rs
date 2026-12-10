use super::*;

/// The only unit under test is the shared advisory wording classifier
/// `wording_warning` (`global.constraint.test-tier-boundaries`).
mod unit {
    use super::*;
    use crate::layers::{Context, Layer};
    use crate::testutil::{in_edge, out_edge, valid_model};

    /// Ordinary lint's model check (no skipped unmerged files). Shadows the
    /// four-argument `super::model_errors` so the fixtures below keep exercising
    /// the empty-skipped-set path.
    fn model_errors(nodes: &[NodeFile], tier: Option<Layer>, context: Context) -> Vec<String> {
        super::model_errors(nodes, tier, context, &BTreeSet::new())
    }

    /// Drop one out-edge from the named fixture node (the matching in half is
    /// irrelevant here: these tests exercise the pure cardinality/matrix
    /// validators, never the file-pairing invariant).
    fn without_edge(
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
            .retain(|e| !(e.kind == kind && e.target == target));
    }

    /// `wording_warning` flags the timeless-wording rule's classes —
    /// future/obligation (`will`/`shall`/`must`/`should`/`would`) and
    /// time-relative (`today`/`now`/`currently`/`was`/`previously`) — naming the
    /// offending token(s), and is silent on timeless present-tense prose. It
    /// **skips inline-code spans** (a literal `` `now` `` or `` `--no-progress` ``
    /// is not tokenised) and **does not flag plain negation**
    /// (`not`/`never`/`no`/`without`). A layer-scoped constraint body is exempt
    /// through the shared [`tier_body_warning`] selection, not the classifier.
    #[test]
    fn wording_warning_skips_inline_code_and_plain_negation() {
        // Inline-code spans are not tokenised, so a flagged literal is clean.
        for body in [
            "The job runs `now`.",
            "The scan accepts `--no-progress`.",
            "The rule names `will` and `today` literally.",
            "The body holds `currently` and `previously` as literals.",
        ] {
            assert_eq!(
                wording_warning(body),
                None,
                "an inline-code span must not be tokenised: {body}"
            );
        }

        // Plain negation is not flagged: a negative rule lives legitimately in
        // a layer-scoped constraint.
        for body in [
            "The system does not store passwords.",
            "Never delete a record.",
            "The service keeps no separate copy.",
            "The cache works without a lock.",
        ] {
            assert_eq!(
                wording_warning(body),
                None,
                "plain negation must stay unflagged: {body}"
            );
        }

        // Future/obligation wording is still flagged, naming the token.
        for (body, token) in [
            ("The service will retry the request.", "will"),
            ("The operator shall approve every change.", "shall"),
            ("The system must log every write.", "must"),
            ("The client should retry once.", "should"),
            ("The client would reconnect.", "would"),
        ] {
            let msg = wording_warning(body)
                .unwrap_or_else(|| panic!("future/obligation wording must be flagged: {body}"));
            assert!(
                msg.starts_with(WORDING_ADVISORY) && msg.contains(token),
                "the violation must state the rule and the offending token `{token}`: {msg}"
            );
        }

        // Time-relative wording is still flagged.
        for body in [
            "Today the price is fixed.",
            "The job now runs hourly.",
            "Currently the queue drains nightly.",
            "The old flow was synchronous.",
            "The value was previously cached.",
        ] {
            assert!(
                wording_warning(body).is_some(),
                "time-relative wording must be flagged: {body}"
            );
        }

        // A tier-1-3 constraint body is exempt from the rule (R2), whatever the
        // wording; a non-constraint tier-1-3 body gets the same finding.
        let flagged = "The service will retry the request.";
        for layer in ["requirements", "domain", "solution"] {
            assert_eq!(
                tier_body_warning(layer, "constraint", flagged),
                None,
                "a `{layer}` constraint body must be exempt"
            );
            assert!(
                tier_body_warning(layer, "requirement", flagged).is_some(),
                "a non-constraint `{layer}` body must still be flagged"
            );
        }
        assert_eq!(
            tier_body_warning("implementation", "note", flagged),
            None,
            "a non-tier-1-3 body is outside the rule"
        );
    }

    /// The note-confinement rule (`global.constraint.note-implementation-only`)
    /// is the pure helper [`note_confinement_errors`]: a `note` in the
    /// requirements, domain, solution or global layer yields exactly one error
    /// naming the rule and the offending layer, an `implementation`-layer note
    /// yields none, and a non-`note` node in any layer yields none.
    ///
    /// The helper is pure over in-memory `NodeFile`s — the only unit under test
    /// (assembly of the error strings).
    #[test]
    fn note_confinement_errors_confines_notes_to_implementation() {
        fn note_in(layer: &str) -> NodeFile {
            NodeFile {
                layer: layer.to_string(),
                node_type: "note".to_string(),
                name: format!("{layer}-note"),
                body: String::new(),
                properties: Default::default(),
                out: Vec::new(),
                in_edges: Vec::new(),
            }
        }

        // A note in any non-implementation layer is one error naming the rule.
        for layer in ["requirements", "domain", "solution", "global"] {
            let errors = note_confinement_errors(&[note_in(layer)]);
            assert_eq!(errors.len(), 1, "a `{layer}` note must be one error");
            assert!(
                errors[0].contains("global.constraint.note-implementation-only"),
                "the error must name the rule: {}",
                errors[0]
            );
            assert!(
                errors[0].contains(&format!("layer `{layer}`")),
                "the error must name the offending layer: {}",
                errors[0]
            );
        }

        // The implementation layer is the note's sanctioned home.
        assert!(
            note_confinement_errors(&[note_in("implementation")]).is_empty(),
            "an implementation-layer note must pass"
        );

        // A non-note node in any layer never trips the note-confinement rule.
        let requirement = NodeFile {
            layer: "requirements".to_string(),
            node_type: "requirement".to_string(),
            name: "place-order".to_string(),
            body: String::new(),
            properties: Default::default(),
            out: Vec::new(),
            in_edges: Vec::new(),
        };
        assert!(
            note_confinement_errors(&[requirement]).is_empty(),
            "a non-note node must never trip the note-confinement rule"
        );
    }

    /// The details-shape rule (`global.constraint.note-details-shape`,
    /// `domain.constraint.details-canonical-target-set`) is the pure helper
    /// [`details_shape_errors`]: a note whose `details` edge names exactly one
    /// **code** FQN yields no error, while a note with zero or two-plus details
    /// edges, or whose single details target is an authored-node FQN (any
    /// layer, including another note), yields exactly one error naming the
    /// code-FQN requirement.
    ///
    /// The helper is pure over in-memory `NodeFile`s — the only unit under test
    /// (assembly of the error strings).
    #[test]
    fn details_shape_errors_requires_exactly_one_code_fqn_target() {
        use crate::testutil::{node, out_edge};

        fn note(name: &str, targets: &[&str]) -> NodeFile {
            let mut n = node("implementation", "note", name);
            n.out = targets.iter().map(|t| out_edge("details", t)).collect();
            n
        }

        // One code FQN target is the sanctioned shape — no error.
        assert!(
            details_shape_errors(&[note("deepens-lint", &["rust.apg.spec_lint.lint"])]).is_empty(),
            "a note with exactly one code FQN details target must pass"
        );

        // Zero details edges is off-model — one error naming the code-FQN rule.
        let zero = details_shape_errors(&[note("no-target", &[])]);
        assert_eq!(
            zero.len(),
            1,
            "a note with no details edge must be one error"
        );
        assert!(
            zero[0].contains("code FQN"),
            "the error must name the code-FQN requirement: {}",
            zero[0]
        );

        // Two details edges is off-model — one error naming the code-FQN rule.
        let two = details_shape_errors(&[note(
            "two-targets",
            &[
                "rust.apg.spec_lint.lint",
                "rust.apg.spec_lint.wording_warning",
            ],
        )]);
        assert_eq!(
            two.len(),
            1,
            "a note with two details edges must be one error"
        );
        assert!(
            two[0].contains("code FQN"),
            "the error must name the code-FQN requirement: {}",
            two[0]
        );

        // A single authored-node target (any layer, including another note) is
        // off-model — one error naming the code-FQN rule.
        for authored in ["requirements.requirement.r1", "requirements.note.n2"] {
            let errors = details_shape_errors(&[note("authored-target", &[authored])]);
            assert_eq!(
                errors.len(),
                1,
                "an authored details target `{authored}` must be one error"
            );
            assert!(
                errors[0].contains("code FQN"),
                "the error must name the code-FQN requirement: {}",
                errors[0]
            );
        }
    }

    /// The tier-1-3 body-budget rule
    /// (`requirements.requirement.spec-body-budget`) is the pure helper
    /// [`body_budget_errors`]: a node in a tier-1-3 layer
    /// (`requirements`/`domain`/`solution`) whose body is **at most**
    /// [`TIER_BODY_BUDGET`] (244) **characters** passes, a body one character
    /// over budget yields exactly one error naming the node FQN, its character
    /// count and the budget, and a non-tier node (`global`/`implementation`) is
    /// never subject to the budget however long its body.
    ///
    /// The helper is pure over in-memory `NodeFile`s — the only unit under test
    /// (assembly of the error strings).
    #[test]
    fn body_budget_errors_caps_tier_1_3_bodies_at_244_chars() {
        use crate::testutil::node;

        fn with_body(layer: &str, node_type: &str, name: &str, body: String) -> NodeFile {
            let mut n = node(layer, node_type, name);
            n.body = body;
            n
        }

        // One representative node per tier-1-3 layer.
        let tier_1_3 = [
            ("requirements", "requirement"),
            ("domain", "entity"),
            ("solution", "container"),
        ];

        // A body of exactly the budget is "at most 244" — no error.
        for (layer, node_type) in tier_1_3 {
            let at_budget = with_body(layer, node_type, "at-budget", "a".repeat(TIER_BODY_BUDGET));
            assert!(
                body_budget_errors(&[at_budget]).is_empty(),
                "a `{layer}` body of exactly {TIER_BODY_BUDGET} chars is at budget and must pass"
            );
        }

        // One character over budget — exactly one error naming the node, its
        // character count and the budget.
        for (layer, node_type) in tier_1_3 {
            let over = with_body(
                layer,
                node_type,
                "over-budget",
                "a".repeat(TIER_BODY_BUDGET + 1),
            );
            let errors = body_budget_errors(&[over]);
            assert_eq!(
                errors.len(),
                1,
                "a `{layer}` body of {} chars is over budget and must be one error",
                TIER_BODY_BUDGET + 1
            );
            assert!(
                errors[0].contains(&format!("{layer}.{node_type}.over-budget")),
                "the error must name the offending node FQN: {}",
                errors[0]
            );
            assert!(
                errors[0].contains(&(TIER_BODY_BUDGET + 1).to_string()),
                "the error must name the body's character count: {}",
                errors[0]
            );
            assert!(
                errors[0].contains(&TIER_BODY_BUDGET.to_string()),
                "the error must name the budget: {}",
                errors[0]
            );
        }

        // The rule is tier-1-3 only: a non-tier node with a far-over-budget
        // body is never subject to it.
        for (layer, node_type) in [("global", "constraint"), ("implementation", "note")] {
            let over = with_body(
                layer,
                node_type,
                "off-tier",
                "a".repeat(TIER_BODY_BUDGET + 100),
            );
            assert!(
                body_budget_errors(&[over]).is_empty(),
                "a non-tier `{layer}` node is not subject to the body budget"
            );
        }
    }

    /// `--tier` parsing (SPEC §9.4): the approved scopes resolve to their
    /// layers, omission is all tiers, and every usage error the spec names —
    /// unknown flag, repeated `--tier`, missing/invalid value, and unexpected
    /// positional argument — is refused. `implementation` is outside the
    /// tier-1-3 document, so it is a usage error rather than a silent no-op.
    #[test]
    fn tier_flag_parses_the_approved_scope_and_refuses_usage_errors() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(parse_lint_args(&args(&[])).unwrap(), None);
        for (value, layer) in [
            ("requirements", Layer::Requirements),
            ("domain", Layer::Domain),
            ("solution", Layer::Solution),
        ] {
            assert_eq!(
                parse_lint_args(&args(&["--tier", value])).unwrap(),
                Some(layer)
            );
        }

        for bad in [
            &["--tier"][..],
            &["--tier", "implementation"],
            &["--tier", "bogus"],
            &["--tier", "domain", "--tier", "solution"],
            &["--bogus"],
            &["extra"],
            &["--tier", "domain", "extra"],
        ] {
            let err = parse_lint_args(&args(bad)).unwrap_err().to_string();
            assert!(
                err.contains("usage:"),
                "`{bad:?}` must be a usage error, got: {err}"
            );
        }
    }

    /// Scope is separate from context (SPEC §9.2) and is **cumulative**: a
    /// scoped run checks the selected tier's rules plus every tier above it in
    /// catalog order (`Requirements < Domain < Solution`), so a requirements
    /// violation is visible to every scope while a solution violation is not.
    /// The two supplying-tier coverage rules stay gated on their supplier:
    /// requirement coverage (every Requirement is `driven-by` a Service) runs
    /// only with Domain in scope and service realisation (every Service is
    /// realised by a Component) only with Solution in scope. The complete
    /// fixture passes every scope.
    #[test]
    fn tier_scope_hides_other_tiers_violations() {
        assert!(model_errors(&valid_model(), None, Context::Lint).is_empty());
        for scope in [Layer::Requirements, Layer::Domain, Layer::Solution] {
            assert!(
                model_errors(&valid_model(), Some(scope), Context::Lint).is_empty(),
                "the complete model must pass the `{}` scope",
                scope.layer_dir()
            );
        }

        // Domain-supplied coverage: a Requirement `driven-by` no Service. The
        // rule belongs to Domain, so it is reported by the solution scope (a
        // cumulative superset) but not by the requirements scope, where the
        // supplier is out of scope.
        let mut domain_coverage_broken = valid_model();
        without_edge(
            &mut domain_coverage_broken,
            "domain",
            "service",
            "place-order",
            "driven-by",
            "requirements.requirement.place-order",
        );
        let coverage_rule =
            "Requirement `requirements.requirement.place-order` is `driven-by` no Service";
        for (scope, label) in [
            (None, "all-tier"),
            (Some(Layer::Domain), "domain"),
            (Some(Layer::Solution), "solution"),
        ] {
            assert!(
                model_errors(&domain_coverage_broken, scope, Context::Lint)
                    .iter()
                    .any(|e| e.contains(coverage_rule)),
                "{label} lint must report the domain-supplied coverage violation"
            );
        }
        let requirements_errors = model_errors(
            &domain_coverage_broken,
            Some(Layer::Requirements),
            Context::Lint,
        );
        assert!(
            !requirements_errors
                .iter()
                .any(|e| e.contains(coverage_rule)),
            "requirements lint must not report the domain-supplied coverage rule: {requirements_errors:?}"
        );

        // Solution-supplied coverage: a Service realised by no Component. The
        // rule belongs to Solution, so both the domain and requirements scopes
        // exclude its supplier.
        let mut solution_coverage_broken = valid_model();
        without_edge(
            &mut solution_coverage_broken,
            "solution",
            "component",
            "order-handler",
            "realises",
            "domain.service.place-order",
        );
        let realisation_rule = "Service `domain.service.place-order` is realised by no Component";
        for (scope, label) in [(None, "all-tier"), (Some(Layer::Solution), "solution")] {
            assert!(
                model_errors(&solution_coverage_broken, scope, Context::Lint)
                    .iter()
                    .any(|e| e.contains(realisation_rule)),
                "{label} lint must report the solution-supplied coverage violation"
            );
        }
        for (scope, label) in [
            (Some(Layer::Domain), "domain"),
            (Some(Layer::Requirements), "requirements"),
        ] {
            let errors = model_errors(&solution_coverage_broken, scope, Context::Lint);
            assert!(
                !errors.iter().any(|e| e.contains(realisation_rule)),
                "{label} lint must not report the solution-supplied coverage rule: {errors:?}"
            );
        }

        // Requirements-local: a User requiring no Requirement. Cumulative scope
        // keeps this rule in every window.
        let mut requirements_broken = valid_model();
        without_edge(
            &mut requirements_broken,
            "requirements",
            "user",
            "customer",
            "requires",
            "requirements.requirement.place-order",
        );
        let requirements_rule = "`requirements.user.customer` requires no Requirement";
        for (scope, label) in [
            (None, "all-tier"),
            (Some(Layer::Requirements), "requirements"),
            (Some(Layer::Domain), "domain"),
            (Some(Layer::Solution), "solution"),
        ] {
            assert!(
                model_errors(&requirements_broken, scope, Context::Lint)
                    .iter()
                    .any(|e| e.contains(requirements_rule)),
                "{label} lint must report the requirements violation"
            );
        }
    }

    /// The shared mechanical validator set surfaces through lint (SPEC §9.1):
    /// [`model_errors`] reports the SPEC §4 matrix's refusal for an invalid
    /// edge shape — with the identical message the write path's
    /// [`validate_edges`] produces — and a dangling authored endpoint.
    #[test]
    fn shared_matrix_and_endpoint_existence_errors_surface() {
        let mut bad_shape = valid_model();
        bad_shape
            .iter_mut()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .out
            .push(out_edge("driven-by", "domain.group.ordering"));

        let direct = validate_edges(&[(
            "driven-by",
            "domain.service.place-order",
            "domain.group.ordering",
        )])
        .unwrap_err()
        .to_string();
        assert!(
            model_errors(&bad_shape, None, Context::Lint).contains(&direct),
            "lint must report the write path's matrix message verbatim: {direct}"
        );

        let mut dangling = valid_model();
        dangling
            .iter_mut()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .out
            .push(out_edge("driven-by", "requirements.requirement.missing"));
        assert!(
            model_errors(&dangling, None, Context::Lint)
                .iter()
                .any(|e| e
                    .contains("edge `driven-by` endpoint `requirements.requirement.missing`")
                    && e.contains("dangling authored reference")),
            "lint must report a dangling authored endpoint"
        );
    }

    /// The event-only `publishes`/`subscribes` target rule (SPEC §9.1) reaches
    /// lint through the SAME shared validator the write path runs: a Service
    /// that `publishes` a plain `Entity (kind: entity)` is reported by
    /// [`model_errors`] with the identical message
    /// [`validate_assembled_rules`] produces.
    #[test]
    fn event_only_publish_target_is_reported_with_the_write_path_message() {
        use crate::layers::validate_assembled_rules;

        let mut model = valid_model();
        model
            .iter_mut()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .out
            .push(out_edge("publishes", "domain.entity.order"));

        let assembled: BTreeMap<String, &NodeFile> = model
            .iter()
            .map(|n| (fqn(layer_of(&n.layer), &n.node_type, &n.name), n))
            .collect();
        let universe: BTreeSet<(Layer, String, String)> =
            assembled.keys().filter_map(|f| parse_fqn(f).ok()).collect();
        let write_path = validate_assembled_rules(&assembled, &universe)
            .unwrap_err()
            .to_string();

        let errors = model_errors(&model, None, Context::Lint);
        assert!(
            write_path.contains("must be an Entity with kind `event`"),
            "the write path must refuse a non-event publish target: {write_path}"
        );
        assert!(
            errors.contains(&write_path),
            "lint must report the write path's event-target message verbatim: {write_path}\n{errors:?}"
        );
    }

    /// Scoped lint flags a dangling authored endpoint on an in-scope edge (the
    /// SPEC §9.2 "drift" reading): endpoint existence is structural for the
    /// edges a scope validates, not a "downstream completeness" question. A
    /// `driven-by` edge is DOMAIN-sourced, so a missing target Requirement is
    /// out of the requirements scope and is reported only by the domain scope
    /// (and every cumulative superset of it).
    #[test]
    fn a_dangling_driven_by_target_is_out_of_the_requirements_scope_and_reported_by_the_domain_scope()
     {
        let mut dangling = valid_model();
        dangling
            .iter_mut()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .out
            .push(out_edge("driven-by", "requirements.requirement.missing"));

        let requirements_errors = model_errors(&dangling, Some(Layer::Requirements), Context::Lint);
        assert!(
            !requirements_errors.iter().any(|e| e
                .contains("edge `driven-by` endpoint `requirements.requirement.missing`")),
            "requirements scope must not validate a domain-sourced edge: {requirements_errors:?}"
        );

        let domain_errors = model_errors(&dangling, Some(Layer::Domain), Context::Lint);
        assert!(
            domain_errors.iter().any(|e| e
                .contains("edge `driven-by` endpoint `requirements.requirement.missing`")
                && e.contains("dangling authored reference")),
            "domain scope must flag the dangling authored endpoint as drift: {domain_errors:?}"
        );
    }

    /// The sole deferred obligation (SPEC §8.2/§9.2): a Component's missing
    /// `implemented-by` claim is permitted under `Lint` and is an error under
    /// `MergeStrength`; one present claim satisfies merge strength, and a
    /// Component may claim more than one code node.
    #[test]
    fn implemented_by_presence_depends_on_context_not_scope() {
        let model = valid_model();
        let errors = model_errors(&model, None, Context::Lint);
        assert!(
            errors.is_empty(),
            "a missing Component claim is deferred under lint: {errors:?}"
        );
        assert!(
            model_errors(&model, Some(Layer::Solution), Context::MergeStrength)
                .iter()
                .any(|e| e.contains("has no `implemented-by` claim")),
            "merge strength must refuse a missing Component code link"
        );

        let mut linked = valid_model();
        linked
            .iter_mut()
            .find(|n| n.layer == "solution" && n.name == "order-handler")
            .unwrap()
            .out
            .push(out_edge("implemented-by", "rust.apg.main"));
        assert!(
            model_errors(&linked, None, Context::MergeStrength).is_empty(),
            "one present claim satisfies merge strength"
        );

        linked
            .iter_mut()
            .find(|n| n.layer == "solution" && n.name == "order-handler")
            .unwrap()
            .out
            .push(out_edge("implemented-by", "rust.apg.spec_lint.lint"));
        assert!(
            model_errors(&linked, None, Context::Lint).is_empty(),
            "a component may claim more than one code node (no at-most-one restriction)"
        );
    }

    /// The resolution window's in/out pairing rule (`apg spec resolve`'s gate):
    /// a resolved in-half must have the matching out-half — same kind, this node
    /// as the target, and equal edge properties — in a counterpart file the
    /// parseable set holds. A counterpart that is absent (its file is still
    /// unmerged and was skipped) or an in-half whose source is code-side cannot
    /// be checked and is skipped, leaving that window to the next scan.
    #[test]
    fn in_edge_pairing_errors_requires_the_parseable_counterpart_out_half() {
        // The complete fixture is fully paired — nothing to report.
        assert!(in_edge_pairing_errors(&valid_model()).is_empty());

        // The service's `realises` in-half loses its counterpart out-half: the
        // component still exists but no longer realises this service.
        let mut model = valid_model();
        let component = model
            .iter_mut()
            .find(|n| {
                n.layer == "solution" && n.node_type == "component" && n.name == "order-handler"
            })
            .unwrap();
        for edge in &mut component.out {
            if edge.kind == "realises" {
                edge.target = "domain.service.other".to_string();
            }
        }
        let errors = in_edge_pairing_errors(&model);
        assert_eq!(errors.len(), 1, "one unpaired in-half: {errors:?}");
        assert!(
            errors[0].contains("domain.service.place-order")
                && errors[0].contains("realises")
                && errors[0].contains("solution.component.order-handler")
                && errors[0].contains("unpaired"),
            "the error must name the unpaired in-half and its counterpart: {errors:?}"
        );

        // The endpoints match but the properties differ: the scan's pairing rule
        // compares properties too, so this is still unpaired.
        let mut model = valid_model();
        model
            .iter_mut()
            .find(|n| {
                n.layer == "solution" && n.node_type == "component" && n.name == "order-handler"
            })
            .unwrap()
            .out
            .iter_mut()
            .find(|e| e.kind == "realises")
            .unwrap()
            .properties
            .insert("flavor".to_string(), "different".to_string());
        assert_eq!(
            in_edge_pairing_errors(&model).len(),
            1,
            "a differing edge property is unpaired"
        );

        // A counterpart that is absent (its file is still unmerged and was
        // skipped) and an in-half whose source is code-side cannot be checked
        // here.
        let mut model = valid_model();
        model.retain(|n| !(n.layer == "solution" && n.name == "order-handler"));
        model
            .iter_mut()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .unwrap()
            .in_edges
            .push(in_edge("calls", "rust.apg.main"));
        assert!(
            in_edge_pairing_errors(&model).is_empty(),
            "an unmerged/absent counterpart and a code-side source are skipped"
        );
    }
}
