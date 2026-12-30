//! Command-line parsing for the pinned frontend hand-off.

use std::path::PathBuf;

/// The structural claim declaration served by `--list-globs`: one entry per
/// stream id with its simple lower-case globs over the repo-relative path, and
/// a final residual `*` catch-all. Mirrors `discovery::stream_for_path`.
pub(crate) const DECLARED_GLOBS: &[(&str, &[&str], bool)] = &[
    ("md", &["*.md", "*.markdown"], false),
    ("sh", &["*.sh", "*.bash", "*.zsh", "*.ksh"], false),
    ("yaml", &["*.yaml", "*.yml"], false),
    ("json", &["*.json"], false),
    ("toml", &["*.toml", "cargo.lock"], false),
    (
        "xml",
        &[
            "*.xml",
            "*.csproj",
            "*.vbproj",
            "*.vcxproj",
            "*.sqlproj",
            "*.props",
            "*.targets",
            "*.config",
            "*.resx",
        ],
        false,
    ),
    (
        "dockerfile",
        &["dockerfile", "dockerfile.*", "*.dockerfile"],
        false,
    ),
    ("makefile", &["makefile", "gnumakefile", "*.mk"], false),
    (
        "ini",
        &[
            ".editorconfig",
            ".gitconfig",
            ".env",
            ".env.*",
            "*.ini",
            "*.cfg",
            "*.conf",
            "*.properties",
            "*.env",
        ],
        false,
    ),
    ("sln", &["*.sln"], false),
    ("misc", &["*"], true),
];

/// Parsed command line (the pinned frontend hand-off plus `--id-prefix` and the
/// per-stream selector). The cache flags are consumed and dropped — there is no
/// native artifact to key.
pub(crate) struct Args {
    pub(crate) root: PathBuf,
    /// Per-stream selector: `Some(id)` emits only that stream's records (how
    /// the scan driver spawns one stream at a time); `None` runs the full
    /// structural walk and emits the union of every stream's records.
    pub(crate) stream: Option<String>,
    pub(crate) id_prefix: String,
    pub(crate) excludes: Vec<String>,
}

fn usage() -> String {
    "usage: structfrontend <dir> [--stream <id>] [--id-prefix <p>] \
     [--cache-dir <dir>] [--cache-key <key>] [exclude...]"
        .to_string()
}

/// The `--list-globs` claim JSON: one stream object per `DECLARED_GLOBS`
/// entry, each carrying the crate package version, no triggers and
/// direct-child false. Pure — the binary prints it and exits.
pub(crate) fn list_globs_json() -> String {
    let mut out = String::from("{\"streams\":[");
    for (i, (language, globs, residual)) in DECLARED_GLOBS.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"language\":\"");
        out.push_str(language);
        out.push_str("\",\"globs\":[");
        for (j, glob) in globs.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push('"');
            out.push_str(glob);
            out.push('"');
        }
        out.push_str("],\"residual\":");
        out.push_str(if *residual { "true" } else { "false" });
        out.push_str(",\"triggers\":[],\"version\":\"");
        out.push_str(env!("CARGO_PKG_VERSION"));
        out.push_str("\",\"direct-child\":false}");
    }
    out.push_str("]}");
    out
}

pub(crate) fn parse_args(argv: &[String]) -> Result<Args, String> {
    // `--list-globs` is a single flag: declare the streams as one JSON object
    // and exit without scanning.
    if argv.len() == 1 && argv[0] == "--list-globs" {
        println!("{}", list_globs_json());
        std::process::exit(0);
    }
    let Some(first) = argv.first() else {
        return Err(usage());
    };
    let mut args = Args {
        root: PathBuf::from(first),
        stream: None,
        id_prefix: "n".to_string(),
        excludes: Vec::new(),
    };
    let mut i = 1;
    while i < argv.len() {
        let next = argv.get(i + 1).cloned();
        match argv[i].as_str() {
            "--stream" => match next {
                Some(v) => {
                    args.stream = Some(v);
                    i += 2;
                }
                None => {
                    args.excludes.push(argv[i].clone());
                    i += 1;
                }
            },
            "--id-prefix" => match next {
                Some(v) => {
                    args.id_prefix = v;
                    i += 2;
                }
                None => {
                    args.excludes.push(argv[i].clone());
                    i += 1;
                }
            },
            // Accepted for the pinned hand-off, then ignored (no native cache).
            "--cache-dir" | "--cache-key" => match next {
                Some(_) => i += 2,
                None => i += 1,
            },
            other => {
                args.excludes.push(other.to_string());
                i += 1;
            }
        }
    }
    Ok(args)
}
