pub mod gitignore;

use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;

/// The `apg/config.json` **cache** section: the project-start cache-copy
/// choice. An absent section is no preference (the CLI, then `APG_CACHE_COPY`,
/// then `auto`).
#[derive(serde::Deserialize, Default)]
pub struct CacheSection {
    /// `cache.project-start`: `auto`|`clone`|`copy`|`skip`; absent = no
    /// preference.
    #[serde(default, rename = "project-start")]
    pub project_start: Option<String>,
}

/// Project-level scan config (`apg/config.json`): the cache-copy choice, the
/// scan `ignore` list, and the opaque per-frontend options. Code-type
/// classification is built-in-only, so the config carries no
/// `default`/`types`/`structural`; a legacy config that still does is accepted
/// (serde ignores the unknown keys) and classified by the same built-in rules.
#[derive(serde::Deserialize, Default)]
pub struct ApgConfig {
    /// The cache section (see [`CacheSection`]); `None` means absent.
    #[serde(default)]
    pub cache: Option<CacheSection>,
    /// The optional `ignore` list: gitignore-format patterns matched against
    /// repository-relative paths. Additive — an absent key is an empty list,
    /// so a config without it excludes nothing and scans unchanged.
    #[serde(default)]
    pub ignore: Vec<String>,
    /// The committed backlog-mode flag: `true` = durable (backlog items are
    /// tracked in the committed `apg/backlog/**`), absent/`false` = local.
    /// Additive — an absent key leaves the rest of the config and the scan
    /// behaviour unchanged.
    #[serde(default)]
    pub durable: bool,
    /// The opaque per-frontend options: `frontends.<id>` maps each frontend id
    /// to its own JSON property map, kept verbatim so the core never names a
    /// frontend's option keys. Additive — absent, or absent per id, is an empty
    /// map.
    #[serde(default)]
    pub frontends: BTreeMap<String, serde_json::Value>,
}

impl ApgConfig {
    /// Loads the classification config from `apg/config.json` (the committed
    /// layout root), falling back to a legacy `apg.json` at the project root.
    pub fn load(project_dir: &Path) -> Option<ApgConfig> {
        for cand in [
            project_dir.join("apg/config.json"),
            project_dir.join("apg.json"),
        ] {
            let text = std::fs::read_to_string(&cand);
            let Ok(text) = text else {
                continue;
            };
            if let Ok(cfg) = serde_json::from_str(&text) {
                return Some(cfg);
            }
        }
        None
    }
}

/// The committed `durable` backlog-mode flag from a config document's JSON
/// text — pure, with no filesystem access. An absent key is `false` (local
/// mode), a non-boolean `durable` value or malformed JSON is an error, and it
/// agrees with [`ApgConfig::durable`] because it parses the same struct.
pub fn parse_durable(text: &str) -> Result<bool> {
    let cfg: ApgConfig = serde_json::from_str(text)?;
    Ok(cfg.durable)
}

/// The bundled structural scanner's stream ids (`structfrontend`'s injected
/// `lang_switch` ids): Markdown plus the per-format text/config/data streams
/// (including the `.sln` solution stream) and the residual `misc`. These
/// streams classify `config` by the built-in rules (`md` keeps `docs`); the
/// predicate stays for the scan-hygiene and file-parent decisions that single
/// them out.
pub fn is_structural_language(language: &str) -> bool {
    matches!(
        language,
        "md" | "sh"
            | "yaml"
            | "json"
            | "toml"
            | "xml"
            | "dockerfile"
            | "makefile"
            | "ini"
            | "sln"
            | "misc"
    )
}

/// Classifies a Struct/Function/File node's code type from its path and
/// language using the built-in rules only. An `agent` stream definition is a
/// Markdown document, so it takes the `md` stream's built-in `docs`
/// classification.
pub fn classify_code_type(path: &str, language: &str) -> String {
    if language == "agent" {
        return builtin_code_type(path, "md").to_string();
    }
    builtin_code_type(path, language).to_string()
}

/// True when a JavaScript file's FILENAME carries a genuine bundle marker:
/// `*.min.js`, `*.bundle.js`, `*.min.mjs`, `*.bundle.mjs`, `*.min.cjs`,
/// `*.bundle.cjs` (and the `.jsx` analogues). This is extension-keyed, not
/// stream-id-keyed, so it fires under both the `ts` arm (a mixed/TS-detected
/// repo scans its JS under `ts`) and the `js` arm. A bare `.cjs` suffix is NEVER
/// a marker — only the explicit `min`/`bundle` infix.
fn js_bundle_filename(filename_lower: &str) -> bool {
    [".js", ".jsx", ".mjs", ".cjs"].iter().any(|ext| {
        filename_lower
            .strip_suffix(ext)
            .is_some_and(|stem| stem.ends_with(".min") || stem.ends_with(".bundle"))
    })
}

/// COBOL: copybooks (`.cpy`) are hand-written source, so they stay `src`.
fn cobol_code_type(filename_lower: &str, has_seg: impl Fn(&[&str]) -> bool) -> &'static str {
    if filename_lower.starts_with("test_")
        || filename_lower.contains("_test.")
        || filename_lower.contains("-test.")
        || has_seg(&["test", "tests"])
    {
        return "test";
    }
    if has_seg(&["gen", "generated"]) {
        return "generated";
    }
    if has_seg(&["vendor", "third_party", "thirdparty"]) {
        return "external";
    }
    "src"
}

/// SQL: path segments only (no filename marker); `obj` is SSDT build output.
fn sql_code_type(has_seg: impl Fn(&[&str]) -> bool) -> &'static str {
    if has_seg(&["test", "tests"]) {
        return "test";
    }
    if has_seg(&["gen", "generated", "obj"]) {
        return "generated";
    }
    if has_seg(&["vendor", "third_party", "thirdparty"]) {
        return "external";
    }
    "src"
}

/// PowerShell: every comparison is case-insensitive (Windows-born trees mix
/// `Tests`/`tests`); a Pester `*.Tests.ps1` filename marks a test.
fn ps_code_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    let (filename, dirs) = segments.split_last().unwrap_or((&"", &[]));
    let has_seg = |names: &[&str]| dirs.iter().any(|s| names.contains(s));
    if filename.ends_with(".tests.ps1") || has_seg(&["test", "tests"]) {
        return "test";
    }
    if has_seg(&["gen", "generated"]) {
        return "generated";
    }
    if has_seg(&["vendor", "third_party", "thirdparty"]) {
        return "external";
    }
    "src"
}

/// Terraform: every comparison is case-insensitive (a mixed-case tree still
/// claims its files); a `.tftest.hcl`/`.tofutest.hcl` filename marks a test, and
/// a `.terraform` directory is external (downloaded modules, provider plugins
/// and state — always a directory, so the directory-segment check covers it).
fn terraform_code_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    let (filename, dirs) = segments.split_last().unwrap_or((&"", &[]));
    let has_seg = |names: &[&str]| dirs.iter().any(|s| names.contains(s));
    if filename.ends_with(".tftest.hcl")
        || filename.ends_with(".tofutest.hcl")
        || has_seg(&["test", "tests"])
    {
        return "test";
    }
    if has_seg(&["gen", "generated"]) {
        return "generated";
    }
    if has_seg(&["vendor", "third_party", "thirdparty", ".terraform"]) {
        return "external";
    }
    "src"
}

/// Bicep: every comparison is case-insensitive (a mixed-case tree still claims
/// its files); there is no Bicep test-filename marker, so only a `test`/`tests`
/// segment marks a test, and a `.terraform` directory is external (downloaded
/// modules, provider plugins and state — always a directory, so the
/// directory-segment check covers it).
fn bicep_code_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    let (_, dirs) = segments.split_last().unwrap_or((&"", &[]));
    let has_seg = |names: &[&str]| dirs.iter().any(|s| names.contains(s));
    if has_seg(&["test", "tests"]) {
        return "test";
    }
    if has_seg(&["gen", "generated"]) {
        return "generated";
    }
    if has_seg(&["vendor", "third_party", "thirdparty", ".terraform"]) {
        return "external";
    }
    "src"
}

fn builtin_code_type(path: &str, language: &str) -> &'static str {
    let segments: Vec<&str> = path.split('/').collect();
    let has_seg = |names: &[&str]| segments.iter().any(|s| names.contains(s));
    let filename = segments.last().copied().unwrap_or("");
    let filename_lower = filename.to_ascii_lowercase();

    match language {
        "go" => {
            if filename_lower.ends_with("_test.go") || has_seg(&["test", "tests"]) {
                return "test";
            }
            if filename_lower.ends_with(".pb.go") || has_seg(&["gen", "generated"]) {
                return "generated";
            }
            if has_seg(&["vendor"]) {
                return "external";
            }
            "src"
        }
        "java" => {
            if filename_lower.ends_with("test.java")
                || filename_lower.ends_with("tests.java")
                || has_seg(&["test", "tests"])
            {
                return "test";
            }
            if has_seg(&["gen", "generated"]) {
                return "generated";
            }
            if has_seg(&["vendor", "third_party", "thirdparty"]) {
                return "external";
            }
            "src"
        }
        "cpp" => {
            if filename_lower.ends_with("_test.cpp")
                || filename_lower.ends_with("_test.cc")
                || filename_lower.ends_with("_test.c")
                || filename_lower.starts_with("test_")
                || has_seg(&["test", "tests"])
            {
                return "test";
            }
            if filename_lower.ends_with(".pb.cc")
                || filename_lower.ends_with(".pb.h")
                || has_seg(&["gen", "generated"])
            {
                return "generated";
            }
            if has_seg(&["vendor", "third_party", "thirdparty", "external"]) {
                return "external";
            }
            "src"
        }
        "rust" => {
            if filename_lower.ends_with("_test.rs")
                || filename_lower == "tests.rs"
                || has_seg(&["test", "tests"])
            {
                return "test";
            }
            if has_seg(&["gen", "generated"]) {
                return "generated";
            }
            if has_seg(&["vendor"]) {
                return "external";
            }
            "src"
        }
        "cobol" => cobol_code_type(&filename_lower, has_seg),
        "sql" => sql_code_type(has_seg),
        "ps" => ps_code_type(path),
        "terraform" => terraform_code_type(path),
        "bicep" => bicep_code_type(path),
        "ts" => {
            // The unified JS/TS frontend scans `.ts/.tsx/.mts/.cts` AND
            // `.js/.jsx/.mjs/.cjs` under the one `ts` id, so the JS
            // test-suffix rules (formerly only in the retired `js` arm) fold
            // in here: a colocated JS test file still classifies `test`.
            if filename_lower.ends_with("_test.ts")
                || filename_lower.ends_with("_test.tsx")
                || filename_lower.ends_with("_test.js")
                || filename_lower.ends_with("_test.jsx")
                || filename_lower.ends_with("_test.mjs")
                || filename_lower.ends_with("_test.cjs")
                || filename_lower.ends_with(".test.ts")
                || filename_lower.ends_with(".test.tsx")
                || filename_lower.ends_with(".test.js")
                || filename_lower.ends_with(".test.jsx")
                || filename_lower.ends_with(".test.mjs")
                || filename_lower.ends_with(".test.cjs")
                || filename_lower.ends_with(".spec.ts")
                || filename_lower.ends_with(".spec.tsx")
                || filename_lower.ends_with(".spec.js")
                || filename_lower.ends_with(".spec.jsx")
                || filename_lower.ends_with(".spec.mjs")
                || filename_lower.ends_with(".spec.cjs")
                || has_seg(&["test", "tests", "__tests__"])
            {
                return "test";
            }
            // Extension-keyed JS bundle rule (fires here for a TS-detected repo's
            // incidental JavaScript too: `src/app.min.js` under the `ts` id).
            if js_bundle_filename(&filename_lower)
                || has_seg(&["gen", "generated", "dist", "build", "out"])
            {
                return "generated";
            }
            if has_seg(&["vendor"]) {
                return "external";
            }
            "src"
        }
        "js" => {
            if filename_lower.ends_with("_test.js")
                || filename_lower.ends_with("_test.jsx")
                || filename_lower.ends_with("_test.mjs")
                || filename_lower.ends_with("_test.cjs")
                || filename_lower.ends_with(".test.js")
                || filename_lower.ends_with(".test.jsx")
                || filename_lower.ends_with(".test.mjs")
                || filename_lower.ends_with(".test.cjs")
                || filename_lower.ends_with(".spec.js")
                || filename_lower.ends_with(".spec.jsx")
                || filename_lower.ends_with(".spec.mjs")
                || filename_lower.ends_with(".spec.cjs")
                || has_seg(&["test", "tests", "__tests__"])
            {
                return "test";
            }
            if js_bundle_filename(&filename_lower)
                || has_seg(&["gen", "generated", "dist", "build", "out"])
            {
                return "generated";
            }
            if has_seg(&["vendor"]) {
                return "external";
            }
            "src"
        }
        "csharp" => {
            if filename_lower.ends_with("test.cs")
                || filename_lower.ends_with("tests.cs")
                || filename_lower.starts_with("test")
                || has_seg(&["test", "tests", "Test", "Tests"])
            {
                return "test";
            }
            if filename_lower.ends_with(".g.cs")
                || filename_lower.ends_with(".designer.cs")
                || filename_lower.ends_with(".generated.cs")
                || has_seg(&["gen", "generated", "obj"])
            {
                return "generated";
            }
            if has_seg(&["vendor", "packages", "bin", "third_party", "thirdparty"]) {
                return "external";
            }
            "src"
        }
        // Python: a `.pyi` stub is hand-written (`src`, the `.d.ts` analog) and
        // is never itself a generated marker, while a stub under a
        // `gen`/`generated` tree still classifies generated. `__pycache__` is a
        // generated segment; there is no `site-packages` segment because the
        // discovery exclusion never scans one.
        "py" => {
            if filename_lower.ends_with("_test.py")
                || filename_lower.starts_with("test_")
                || filename_lower.ends_with(".test.py")
                || has_seg(&["test", "tests", "__tests__"])
            {
                return "test";
            }
            if has_seg(&["__pycache__", "gen", "generated"]) {
                return "generated";
            }
            if has_seg(&["vendor", "third_party", "thirdparty"]) {
                return "external";
            }
            "src"
        }
        // Markdown: ordinary docs stay in the graph classified `docs` (all-code-
        // included, filter not omission); generated trees (`gen`/`generated`/
        // `dist`/`build`/`out`) are `generated` and `vendor`/`third_party` are
        // `external`.
        "md" => {
            if has_seg(&["gen", "generated", "dist", "build", "out"]) {
                return "generated";
            }
            if has_seg(&["vendor", "third_party"]) {
                return "external";
            }
            "docs"
        }
        // The bundled structural scanner's non-Markdown streams: the structural
        // formats are configuration/data, so they classify `config` — never the
        // code default `src`. Markdown keeps its own `md` arm above (`docs`).
        "sh" | "yaml" | "json" | "toml" | "xml" | "dockerfile" | "makefile" | "ini" | "sln"
        | "misc" => "config",
        _ => "src",
    }
}

/// The default build-output directory segments the scanner never treats as
/// source: the git store (`.git/**`) and cargo/build output trees
/// (`target/**`). These are the shared path predicate's two default exclusion
/// globs — nothing under them is authored content.
const BUILD_OUTPUT_DIRS: &[&str] = &[".git", "target"];

/// The shared build-output path predicate (the default exclusion globs
/// `.git/**` and `target/**`): true when `path` lies under a default
/// build-output tree — i.e. one of its `/`- or `\`-separated components is
/// `.git` or `target`. `path` may be a scanner path or a repo-relative
/// identity; matching is segment-keyed, so `.gitignore`, `targets/` and
/// `target_file.go` stay ordinary source. Both the scan-hygiene defaults and
/// the ingestor's record drop consult this one predicate, so a tree excluded
/// at the frontend and a tree dropped at ingest can never disagree.
pub fn is_build_output_path(path: &str) -> bool {
    path.split(['/', '\\'])
        .any(|seg| BUILD_OUTPUT_DIRS.contains(&seg))
}

/// Simple glob matcher: `*` matches any run (including `/`), `?` matches a
/// single character.
pub fn matches_glob(pattern: &str, path: &str) -> bool {
    matches_claim_glob(pattern, path, false)
}

/// Claim-glob matcher: like [`matches_glob`], but with `direct_child` true a
/// `*` matches a single path segment (never `/`); `?` still matches one
/// character.
pub fn matches_claim_glob(pattern: &str, path: &str, direct_child: bool) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star = None;
    let mut star_ti = 0usize;
    while ti < path.len() {
        let tc = path[ti..].chars().next().expect("ti < path.len()");
        let pc = pattern[pi..].chars().next();
        if let Some(c) = pc
            && (c == '?' || c == tc)
        {
            pi += c.len_utf8();
            ti += tc.len_utf8();
        } else if pc == Some('*') {
            star = Some(pi);
            star_ti = ti;
            pi += 1;
            while pattern[pi..].starts_with('*') {
                pi += 1;
            }
        } else if let Some(sp) = star {
            pi = sp + 1;
            let next = path[star_ti..]
                .chars()
                .next()
                .expect("star_ti < ti < path.len()");
            if direct_child && next == '/' {
                return false;
            }
            star_ti += next.len_utf8();
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pattern[pi..].starts_with('*') {
        pi += 1;
    }
    pi == pattern.len()
}

#[cfg(test)]
mod tests;
