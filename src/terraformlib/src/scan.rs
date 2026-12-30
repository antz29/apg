//! Facts for the unified JSONL stream: a Module per configuration directory, a File per
//! claimed Terraform source (shadowed and failed files included), and each parsed module's
//! block Structs with their uses, file dependencies and unresolved references. Each failed
//! parse is one stderr diagnostic; the scan continues past it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::diag::{error_summary, write_diagnostic};
use crate::module;
use crate::parse::parse;
use crate::resolve::{self, Fact};
use crate::source;
use crate::units::{self, Parsed};

/// Unified JSONL records (SPEC §2), the `terraform` stream's wire shapes.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Rec {
    Module {
        fqn: String,
    },
    File {
        path: String,
        parent: String,
        start_line: usize,
        end_line: usize,
    },
    Struct {
        id: String,
        parent: String,
        name: String,
        path: String,
        start: usize,
        end: usize,
        start_line: usize,
        end_line: usize,
    },
    Contains {
        from: String,
        to: String,
    },
    /// A Struct's file dependency (`properties.kind` `module-source` or `override`, `to` the
    /// absolute File path) or a Struct-to-Struct use (no properties).
    Uses {
        from: String,
        to: String,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        properties: BTreeMap<String, String>,
    },
    UnresolvedUse {
        from: String,
        to: String,
    },
    Unresolved {
        fqn: String,
        category: String,
    },
}

/// The key of `name` under scope `parent` (the same form pslib keys its units by).
fn key(parent: &str, name: &str) -> String {
    format!("{parent}.{name}")
}

/// The records of the claimed `files` (absolute path and bytes, sorted), with the count of
/// files whose parse failed. Each failure's diagnostic goes to `err`.
fn facts(
    root: &Path,
    files: &[(PathBuf, Vec<u8>)],
    prefix: &str,
    err: &mut impl Write,
) -> io::Result<(Vec<Rec>, usize)> {
    let paths: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
    let modules = module::modules(root, &paths);
    let shadowed: HashSet<&str> = modules
        .values()
        .flat_map(|m| m.shadowed.iter().map(String::as_str))
        .collect();
    // Each file's absolute path and line count; the unshadowed ones also parse.
    let mut meta: HashMap<String, (String, usize)> = HashMap::new();
    let mut parsed: Vec<Parsed> = Vec::new();
    let mut failed = 0;
    for (p, bytes) in files {
        let rel = module::rel(root, p);
        let abs = p.to_string_lossy().into_owned();
        let text = source::decode_mapped(bytes);
        meta.insert(rel.clone(), (abs.clone(), source::line_count(&text.text)));
        if shadowed.contains(rel.as_str()) {
            continue;
        }
        match parse(p, &text.text) {
            Ok(body) => parsed.push(Parsed {
                path: rel,
                text,
                body,
            }),
            Err(e) => {
                write_diagnostic(err, &abs, e.line, e.column, &e.message)?;
                failed += 1;
            }
        }
    }

    let mut recs = Vec::new();
    let mut named = HashSet::new();
    let mut next = 0;
    for (dir, m) in &modules {
        recs.push(Rec::Module { fqn: dir.clone() });
        for rel in m
            .base
            .iter()
            .chain(&m.overrides)
            .chain(&m.tests)
            .chain(&m.tfvars)
            .chain(&m.locks)
            .chain(&m.shadowed)
        {
            let (abs, lines) = &meta[rel.as_str()];
            recs.push(Rec::File {
                path: abs.clone(),
                parent: dir.clone(),
                start_line: 1,
                end_line: *lines,
            });
        }
        let found = units::module_units(dir, m, &parsed);
        for d in &found.diagnostics {
            write_diagnostic(err, &meta[d.file.as_str()].0, d.line, d.column, &d.message)?;
        }
        let refs = resolve::resolve(dir, &modules, &found, &parsed);
        // Ids in emission order.
        let ids: Vec<String> = found
            .structs
            .iter()
            .map(|_| {
                next += 1;
                format!("{prefix}{next}")
            })
            .collect();
        for (i, u) in found.structs.iter().enumerate() {
            let (abs, _) = &meta[u.file];
            let parent = match u.parent {
                Some(p) => key(dir, &found.structs[p].name),
                None => dir.clone(),
            };
            recs.push(Rec::Struct {
                id: ids[i].clone(),
                parent,
                name: u.name.clone(),
                path: abs.clone(),
                start: u.span.start,
                end: u.span.end,
                start_line: u.span.start_line,
                end_line: u.span.end_line,
            });
            if let Some(p) = u.parent {
                recs.push(Rec::Contains {
                    from: ids[p].clone(),
                    to: ids[i].clone(),
                });
            }
        }
        for f in refs {
            match f {
                Fact::Uses { from, to } => recs.push(Rec::Uses {
                    from: ids[from].clone(),
                    to: ids[to].clone(),
                    properties: BTreeMap::new(),
                }),
                Fact::FileUses { from, path, kind } => recs.push(Rec::Uses {
                    from: ids[from].clone(),
                    to: meta[path.as_str()].0.clone(),
                    properties: BTreeMap::from([("kind".to_string(), kind.to_string())]),
                }),
                Fact::Unresolved {
                    from,
                    name,
                    category,
                } => {
                    if named.insert(name.clone()) {
                        recs.push(Rec::Unresolved {
                            fqn: name.clone(),
                            category: category.to_string(),
                        });
                    }
                    recs.push(Rec::UnresolvedUse {
                        from: ids[from].clone(),
                        to: name,
                    });
                }
            }
        }
    }
    Ok((recs, failed))
}

/// Writes every record as one JSON line.
fn write_jsonl(recs: &[Rec], w: &mut impl Write) -> io::Result<()> {
    for rec in recs {
        writeln!(
            w,
            "{}",
            serde_json::to_string(rec).expect("serialize record")
        )?;
    }
    Ok(())
}

const USAGE: &str = "usage: terraformfrontend <dir> [--id-prefix <p>] \
     [--cache-dir <dir>] [--cache-key <key>] [exclude...]";

/// The parsed command line (see [`run`]).
#[derive(Debug)]
struct Args {
    root: String,
    id_prefix: String,
    excludes: Vec<String>,
}

/// Parses the argv after the program name. A value flag left without its value, and any
/// unknown argument, is an exclude substring.
fn parse_args(argv: &[String]) -> Result<Args, String> {
    if argv.len() == 1 && argv[0] == "--list-globs" {
        let json = concat!(
            r#"{"streams":[{"language":"terraform","globs":["*.tf","*.tfvars","*.tf.json","*.tfvars.json","*.tofu","*.tofu.json","*.tftest.hcl","*.tofutest.hcl","*.terraform.lock.hcl"],"residual":false,"triggers":[],"version":""#,
            env!("CARGO_PKG_VERSION"),
            r#"","direct-child":false}]}"#
        );
        println!("{json}");
        std::process::exit(0);
    }
    let Some((root, rest)) = argv.split_first() else {
        return Err(USAGE.to_string());
    };
    let mut args = Args {
        root: root.clone(),
        id_prefix: "n".to_string(),
        excludes: Vec::new(),
    };
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        i += 1;
        let Some(value) = rest.get(i).filter(|_| value_flag(arg)).cloned() else {
            args.excludes.push(arg.to_string());
            continue;
        };
        i += 1;
        if arg == "--id-prefix" {
            args.id_prefix = value;
        }
        // `--cache-dir` / `--cache-key` are accepted for the pinned hand-off, then
        // ignored (no native cache).
    }
    Ok(args)
}

/// True for the flags that consume the following argument.
fn value_flag(arg: &str) -> bool {
    matches!(arg, "--id-prefix" | "--cache-dir" | "--cache-key")
}

/// `path` made absolute and symlink-resolved when it exists.
fn absolutize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().map_or_else(|_| path.to_path_buf(), |d| d.join(path))
        }
    })
}

/// Runs the Terraform frontend over `argv` (the process arguments after the program name):
/// walks the whole tree under the positional directory, scans every claimed file writing its
/// diagnostics to stderr, then writes the facts to stdout.
pub fn run(argv: &[String]) -> Result<(), String> {
    let args = parse_args(argv)?;
    let root = absolutize(Path::new(&args.root));

    let mut paths = source::claimed_files(&root);
    paths.retain(|p| {
        let s = p.to_string_lossy();
        !args.excludes.iter().any(|x| s.contains(x.as_str()))
    });
    let files: Vec<(PathBuf, Vec<u8>)> = paths
        .into_iter()
        .filter_map(|p| match std::fs::read(&p) {
            Ok(bytes) => Some((p, bytes)),
            Err(_) => {
                eprintln!("warning: could not read {}", p.display());
                None
            }
        })
        .collect();

    let mut err = io::stderr();
    let (recs, failed) =
        facts(&root, &files, &args.id_prefix, &mut err).map_err(|e| e.to_string())?;
    writeln!(err, "{}", error_summary(failed)).map_err(|e| e.to_string())?;
    let mut out = BufWriter::new(io::stdout().lock());
    write_jsonl(&recs, &mut out).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())
}
