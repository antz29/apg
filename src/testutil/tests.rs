//! Unit tests for the code-graph parity comparator. Pure in-memory: no
//! database, filesystem, git or process access.

use super::*;

mod unit {
    use super::*;

    fn node(label: &str, fqn: &str) -> NodeRow {
        NodeRow::new(label, fqn)
    }

    fn edge(source: &str, kind: &str, target: &str) -> EdgeRow {
        EdgeRow::new(source, kind, target)
    }

    fn snapshot(nodes: Vec<NodeRow>, edges: Vec<EdgeRow>) -> CodeGraphSnapshot {
        CodeGraphSnapshot::new(nodes, edges)
    }

    /// Same rows in a different order are the same graph: the comparator is a
    /// set/multiset comparison, never a row-by-row one.
    #[test]
    fn identical_rows_in_a_different_order_compare_equal() {
        let nodes = || vec![node("Module", "go"), node("File", "a.go")];
        let edges = || vec![edge("go", "Contains", "a.go"), edge("a.f", "Calls", "b.g")];
        let first = snapshot(nodes(), edges());
        let mut second_nodes = nodes();
        second_nodes.reverse();
        let mut second_edges = edges();
        second_edges.reverse();
        let second = snapshot(second_nodes, second_edges);

        assert!(first.matches(&second));
        assert_eq!(first.first_difference(&second), None);
    }

    /// A row that agrees on source/kind/target but differs only in a
    /// `properties` value is a different edge, reported by identity with the
    /// differing column named — on every live `properties` carrier.
    #[test]
    fn a_property_only_difference_is_reported_by_edge_identity() {
        for kind in ["Contains", "Calls", "Uses"] {
            let mut left_row = edge("a", kind, "b");
            left_row.properties = Some(r#"{"kind":"write"}"#.to_string());
            let mut right_row = edge("a", kind, "b");
            right_row.properties = Some(r#"{"kind":"read"}"#.to_string());

            let left = snapshot(Vec::new(), vec![left_row]);
            let right = snapshot(Vec::new(), vec![right_row]);
            let diff = left
                .first_difference(&right)
                .unwrap_or_else(|| panic!("`{kind}` property difference must be reported"));

            assert!(diff.contains(&format!("`{kind}`")), "{diff}");
            assert!(diff.contains("`a`"), "{diff}");
            assert!(diff.contains("`b`"), "{diff}");
            assert!(diff.contains("`properties`"), "{diff}");
            assert!(diff.contains(r#"{"kind":"write"}"#), "{diff}");
            assert!(diff.contains(r#"{"kind":"read"}"#), "{diff}");
            assert!(!left.matches(&right));
        }
    }

    /// The `UnresolvedCall.target_type` column is part of the edge identity, so
    /// a `target_type`-only difference is a different edge reported by identity.
    #[test]
    fn an_unresolved_call_target_type_difference_is_reported_by_edge_identity() {
        let mut left_row = edge("a.f", "UnresolvedCall", "ext.Fn");
        left_row.target_type = Some("func()".to_string());
        let mut right_row = edge("a.f", "UnresolvedCall", "ext.Fn");
        right_row.target_type = None;

        let left = snapshot(Vec::new(), vec![left_row]);
        let right = snapshot(Vec::new(), vec![right_row]);
        let diff = left
            .first_difference(&right)
            .expect("a target_type difference must be reported");

        assert!(diff.contains("`UnresolvedCall`"), "{diff}");
        assert!(diff.contains("`a.f`"), "{diff}");
        assert!(diff.contains("`ext.Fn`"), "{diff}");
        assert!(diff.contains("`target_type`"), "{diff}");
        assert!(diff.contains("func()"), "{diff}");
    }

    /// The empty map has several textual spellings — an absent column, the
    /// empty/whitespace-only string, and `{}` — and they all canonicalise to
    /// the same property set, so they compare equal.
    #[test]
    fn equivalent_property_encodings_compare_equal() {
        for raw in [None, Some(""), Some("   "), Some("{}")] {
            let left_row = edge("a", "Contains", "b");
            let mut right_row = edge("a", "Contains", "b");
            right_row.properties = raw.map(str::to_string);
            let left = snapshot(Vec::new(), vec![left_row]);
            let right = snapshot(Vec::new(), vec![right_row]);

            assert!(
                left.matches(&right),
                "properties {raw:?} must canonicalise to the empty map"
            );
        }
    }

    /// A node present on only one side (or under a different label) is a
    /// difference reported by node identity.
    #[test]
    fn node_only_differences_are_reported() {
        let left = snapshot(
            vec![node("File", "a.go"), node("Struct", "a.A")],
            Vec::new(),
        );
        let right = snapshot(vec![node("File", "a.go")], Vec::new());
        let missing = left
            .first_difference(&right)
            .expect("a node-only difference must be reported");
        assert!(missing.contains("node"), "{missing}");
        assert!(missing.contains("`a.A`"), "{missing}");
        assert!(missing.contains("`Struct`"), "{missing}");

        let relabelled = snapshot(vec![node("Module", "a.A")], Vec::new());
        let other_label = left
            .first_difference(&relabelled)
            .expect("a label-only difference must be reported");
        assert!(other_label.contains("`a.A`"), "{other_label}");
        assert!(other_label.contains("`Struct`"), "{other_label}");
    }
}
