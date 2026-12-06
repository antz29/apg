//! The apg-side Bicep driver: the ingestor's bicep file-edge kinds.

/// Whether a `uses` edge's `properties` `kind` is a bicepfrontend Struct-to-File
/// kind (`module`, `using`, `extends`, `import`; exact, lowercase as the
/// frontend emits them). The ingestor rule: a `uses` edge whose kind is a
/// file-edge kind targets a File identity, not a symbol, so it is left unrooted
/// and kept Struct-to-File exactly as the ps `dot-source`/`import-module` edges.
pub fn is_file_edge_kind(kind: &str) -> bool {
    matches!(kind, "module" | "using" | "extends" | "import")
}
