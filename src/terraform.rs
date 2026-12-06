//! The apg-side Terraform driver: the ingestor's terraform file-edge kinds.

/// Whether a `uses` edge's `properties` `kind` is a terraformfrontend
/// Struct-to-File kind (`module-source`, `override`; exact, lowercase as the
/// frontend emits them). The ingestor rule: a `uses` edge whose kind is a
/// file-edge kind targets a File identity, not a symbol, so it is left unrooted
/// and kept Struct-to-File exactly as the ps `dot-source`/`import-module` edges.
pub fn is_file_edge_kind(kind: &str) -> bool {
    matches!(kind, "module-source" | "override")
}
