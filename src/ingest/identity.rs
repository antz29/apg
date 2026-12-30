//! Checkout-independent identity rendering: repo-relative paths, language
//! rooting of modules and scopes, and the endpoint rooters the record stream
//! uses.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::schema::Record;

pub(crate) fn file_basename(file: &str) -> String {
    std::path::Path::new(file)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.to_string())
}

/// The bare tail of a base-fused identity: a path whose single component under
/// `base`'s parent begins with `base`'s last component followed by a `.` name
/// boundary (`base` `/x/base`, path `/x/base.Ns.Sub` yields `Ns.Sub`). The C++
/// frontend concatenates a namespace chain onto a module directory's absolute
/// path, so that dot is a name boundary the path-component-wise `strip_prefix`
/// cannot see. `None` for a base with no last component, a path not directly
/// beside `base` (the fused identity is one component, so `/x/base.Ns/sub` is
/// not fused), or a string prefix with no `.` boundary (`/x/basement`).
fn base_fused_tail(base: &Path, path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let base_name = base.file_name()?.to_str()?;
    let rel = path.strip_prefix(base.parent()?).ok()?;
    let mut comps = rel.components();
    let Some(std::path::Component::Normal(first)) = comps.next() else {
        return None;
    };
    if comps.next().is_some() {
        return None;
    }
    let tail = first.to_str()?.strip_prefix(base_name)?.strip_prefix('.')?;
    if tail.is_empty() {
        return None;
    }
    Some(tail.replace('\\', "/"))
}

/// Renders a scanner path as its checkout-independent identity relative to
/// `base` (the git toplevel, or the scan root when the scanned tree is not a
/// git repository): a `/`-separated path with no leading separator, no `.`
/// component and no `..` segment. An already-relative identity (a frontend's
/// dotted package identity, e.g. `pkg.sub` or `@co/ui.src`) passes through
/// unchanged; an absolute path under `base` is stripped to its tail.
///
/// A path that resolves to `base` **itself** — the repository root, whose
/// repo-relative identity is empty — renders the empty string, NOT the
/// `file_name(base)` checkout basename: a module rooted at the repo root is
/// the bare `<language>.` root (`md.`), never a checkout-named module
/// (`md.apg`) (`requirements.constraint.no-checkout-named-module`).
///
/// A path outside `base`, or one whose tail would escape `base` with `..`,
/// falls back to its file name so an identity can never embed a checkout
/// component (a leading `/` or a `..` segment is a violation —
/// `requirements.constraint.file-identity-is-repo-relative`).
///
/// The one exception to the fallback is the base-fused boundary
/// ([`base_fused_tail`]): a C++ module/scope identity concatenates a namespace
/// chain onto a module directory's absolute path, so `/base` + `.Ns.Sub` is one
/// path component, and `strip_prefix` (path-component-wise) cannot match it.
/// Such a path strips at the `.` name boundary to its bare tail (`Ns.Sub`)
/// instead of falling back to `file_name(base)` (the checkout-named
/// `<base>.Ns.Sub`). This name-boundary strip owns ONLY that base-level fused
/// boundary; an under-base path keeps the ordinary path-component strip.
///
/// An empty `base` is the pure pass-through sentinel the in-memory renderer
/// tests use: the input is returned verbatim.
pub fn repo_relative_identity(base: &Path, path: &str) -> String {
    if base.as_os_str().is_empty() {
        return path.to_string();
    }
    let fallback = || -> String {
        let name = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if name.is_empty() {
            path.replace('\\', "/").trim_start_matches('/').to_string()
        } else {
            name
        }
    };
    let p = Path::new(path);
    let candidate = if p.is_absolute() {
        match p.strip_prefix(base) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => {
                // `/base.Ns.Sub` fuses the base with a namespace chain: strip at
                // that `.` name boundary, not to the checkout-named basename.
                if let Some(tail) = base_fused_tail(base, p) {
                    return tail;
                }
                return fallback();
            }
        }
    } else {
        p.to_path_buf()
    };
    let mut out: Vec<String> = Vec::new();
    for comp in candidate.components() {
        match comp {
            std::path::Component::Normal(s) => out.push(s.to_string_lossy().replace('\\', "/")),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if out.pop().is_none() {
                    return fallback();
                }
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
        }
    }
    if out.is_empty() {
        // The path resolves to the base itself (or an empty identity): the
        // repo-root identity is empty. Every genuinely escaping/foreign path
        // returned `fallback()` above, so only the under-base/empty case lands
        // here.
        return String::new();
    }
    out.join("/")
}

/// Rewrites one path-bearing fact field from the recorded identity base `from`
/// to the current base `to`: an absolute path under `from` keeps its relative
/// tail under `to`, a base-fused identity (`/from.Ns[.Sub…]`) keeps its `.Ns`
/// tail under `to`, and a relative/dotted identity or a path outside `from` is
/// left unchanged (never guessed).
fn reanchor_path(from: &Path, to: &Path, value: &str) -> String {
    let p = Path::new(value);
    if !p.is_absolute() {
        return value.to_string();
    }
    if let Ok(rel) = p.strip_prefix(from) {
        if rel.as_os_str().is_empty() {
            return to.to_string_lossy().into_owned();
        }
        return to.join(rel).to_string_lossy().into_owned();
    }
    match base_fused_tail(from, p) {
        Some(tail) => format!("{}.{tail}", to.to_string_lossy()),
        None => value.to_string(),
    }
}

/// Re-anchors a stored fact stream recorded under identity base `from` to the
/// current identity base `to`, so the facts render the same checkout-independent
/// identities at ingest. A relative/dotted module identity, a path outside
/// `from`, an empty base (the pass-through sentinel), or a same-base stream is
/// left untouched.
pub fn reanchor_facts(facts: &mut [Record], from: &Path, to: &Path) {
    if from.as_os_str().is_empty() || to.as_os_str().is_empty() || from == to {
        return;
    }
    for fact in facts {
        match fact {
            Record::Module { fqn } => *fqn = reanchor_path(from, to, fqn),
            Record::Struct { parent, path, .. } => {
                *parent = reanchor_path(from, to, parent);
                *path = reanchor_path(from, to, path);
            }
            Record::Function {
                parent, file, path, ..
            } => {
                *parent = reanchor_path(from, to, parent);
                *file = reanchor_path(from, to, file);
                *path = reanchor_path(from, to, path);
            }
            Record::File { path, parent, .. } => {
                *path = reanchor_path(from, to, path);
                *parent = reanchor_path(from, to, parent);
            }
            Record::Agent { path, .. } => *path = reanchor_path(from, to, path),
            _ => {}
        }
    }
}

/// Renders a module's canonical FQN by rooting its frontend-emitted dotted
/// identity under the `lang_switch` language id, after rendering the identity
/// repo-relative against `base` (a Markdown
/// module identity is an absolute directory path; every other frontend emits a
/// relative identity, which passes through unchanged):
///
/// ```text
/// root_module_fqn("rust", "apg.ingest", base) -> "rust.apg.ingest"
/// root_module_fqn("py",   "pkg.sub",    base) -> "py.pkg.sub"
/// root_module_fqn("ts",   "@co/ui.src", base) -> "ts.@co/ui.src"
/// root_module_fqn("md",   "/abs/docs",  base) -> "md.docs"
/// root_module_fqn("md",   "",           base) -> "md."     // the repo root
/// root_module_fqn("sh",   "",           base) -> "sh."     // the repo root
/// root_module_fqn("cpp",  "/base.Ns",   base) -> "cpp..Ns" // base-fused namespace
/// ```
///
/// A C++ base-fused identity (`/base.Ns[.Sub…]`, the base module fused with a
/// namespace chain) strips to its bare tail and roots under the EMPTY base
/// module — `root_module_fqn(language, "")` = `<language>.` re-joined with the
/// tail — so a base-level declaration's parent renders `cpp..Ns` and its FQN
/// `cpp..Ns.Type`, never the module-dotted `cpp.Ns` phantom ancestor. This
/// re-join lives here, not in a downstream scope/endpoint renderer, so module
/// records, namespace `Module→Module` contains edges, file parents and
/// declaration scopes alone agree.
///
/// The bundled structural scanner emits each module identity repo-relative to
/// the repository base — EMPTY at the repo root. Rooting an empty identity
/// therefore renders the bare `<language>.` root (`md.`, `sh.`, …), which is
/// the repo-root module, never a checkout-named module (`md.apg`); this is the
/// ingestor half of the `md.apg` → `md.` relocation (the emitter half is the
/// scanner's `repo_relative_dir`). Every non-root structural identity roots
/// under its stream id exactly like a code module (`md.docs`, `yaml.ci`).
///
/// The frontends emit the module identity VERBATIM and UNROOTED (a
/// frontend-baked root would double-root once the ingestor applies it); the
/// ingestor applies the `lang_switch` id here. Rooting is what makes two
/// languages that both define a module identity `apg` distinct (`rust.apg` vs
/// `py.apg`), so a cross-language module-module FQN collision is impossible by
/// construction. Every declaration's scope parent begins with a module identity,
/// so `parent.name` inherits the root without a second transform.
///
/// PowerShell is rendered verbatim: psfrontend emits each module identity as
/// its identity key, so the ingestor prefixes `ps.` with no path normalisation
/// (no `//` collapse, no `..` pop) — the empty root identity renders `ps.`.
pub fn root_module_fqn(language: &str, identity: &str, base: &Path) -> String {
    if language == "ps" {
        return format!("ps.{identity}");
    }
    if let Some(tail) = base_fused_tail(base, Path::new(identity)) {
        // The empty base module (`cpp.`) re-joined with the tail: `cpp..Ns`.
        return format!("{language}..{tail}");
    }
    format!("{language}.{}", repo_relative_identity(base, identity))
}

/// True when `name` is a known module identity or begins with one over a `.`/`/`
/// boundary (walked right-to-left, so a nested module matches its parent).
fn has_module_prefix(identities: &HashSet<String>, name: &str) -> bool {
    identities.contains(name)
        || name.bytes().enumerate().rev().any(|(sep, b)| {
            (b == b'.' || b == b'/') && sep > 0 && identities.contains(&name[..sep])
        })
}

/// Applies [`root_module_fqn`] to a declaration's scope parent (or a module
/// identity), leaving an EMPTY parent empty — a declaration with no scope is a
/// scanner anomaly and must not become the bare `<language>.` root. COBOL is
/// the exception: a program in a file at the repository root is declared with
/// an empty parent, and its root module `cobol.` renders `cobol..PROG`. A
/// root-level COBOL scope parent (`PROG`, `PROG.SEC`) that names no module
/// prefix roots under that same empty root module (`cobol..PROG.SEC`).
/// csharp is the other exception: a global-namespace type is declared with an
/// empty parent and roots at the bare `csharp` Language id (`csharp.Alpha`,
/// never `csharp..Alpha`), the same parent a namespace-less file hangs off.
/// terraform also excepts: a declaration with no directory scope is at the
/// repository root, whose module identity is empty, so its parent roots at the
/// `terraform.` directory module (never the bare `terraform` Language id).
/// PowerShell bypasses all of the above: psfrontend emits every scope parent as
/// its identity key, rendered `ps.` + key verbatim — an empty parent is the
/// root module `ps.`, and a root-level key `.build.ps1` renders `ps..build.ps1`.
/// A C++ base-fused parent (`/base.Ns[.Sub…]`) roots through [`root_module_fqn`]
/// as `cpp..Ns[.Sub…]` — the same form its namespace module record renders — and
/// a parent exactly at the base (`/base`) roots as `cpp.`, so a base-level
/// declaration's FQN is `cpp..Name`.
pub(crate) fn rooted_scope(
    language: &str,
    parent: &str,
    module_identities: &HashMap<String, HashSet<String>>,
    base: &Path,
) -> String {
    if language == "ps" {
        return format!("ps.{parent}");
    }
    if parent.is_empty() && language == "csharp" {
        return language.to_string();
    }
    if parent.is_empty() && language == "terraform" {
        // A declaration with no directory scope is at the repository root, whose
        // terraform module identity is empty and renders `terraform.`.
        return root_module_fqn(language, "", base);
    }
    if parent.is_empty() && language != "cobol" {
        return String::new();
    }
    let root_level = language == "cobol"
        && !parent.is_empty()
        && module_identities
            .get(language)
            .is_some_and(|ids| ids.contains("") && !has_module_prefix(ids, parent));
    if root_level {
        format!("{}.{parent}", root_module_fqn(language, "", base))
    } else {
        root_module_fqn(language, parent, base)
    }
}

/// A COBOL opaque record id (`cb<digits>`, the `cobol` id prefix) is never a
/// declaration name, so the root-module fallback must not re-root it.
fn is_cobol_opaque_id(endpoint: &str) -> bool {
    endpoint
        .strip_prefix("cb")
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// A psfrontend opaque record id: `ps<digits>` (the merged-scan `--id-prefix`)
/// or `n<digits>` (its default prefix in a single-language scan). No ps
/// identity key has that shape, so it is never rendered `ps.<id>`.
fn is_ps_opaque_id(endpoint: &str) -> bool {
    ["ps", "n"].iter().any(|p| {
        endpoint
            .strip_prefix(p)
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Roots a `contains` endpoint iff it is a known module identity (the frontends
/// emit `Module -> Module` containment with the raw identity endpoints, while
/// declaration containment uses opaque ids this must never rewrite). Module
/// records for both endpoints are emitted before their containment edge (the
/// frontends emit global module scaffolding first), so membership is exact.
pub(crate) fn root_module_endpoint(
    language: &str,
    endpoint: &str,
    module_identities: &HashMap<String, HashSet<String>>,
    base: &Path,
) -> String {
    // psfrontend emits no Module->Module contains: a module named `ps1`/`n3`
    // must not re-root an opaque id.
    if language == "ps" && is_ps_opaque_id(endpoint) {
        return endpoint.to_string();
    }
    match module_identities.get(language) {
        Some(ids) if ids.contains(endpoint) => root_module_fqn(language, endpoint, base),
        _ => endpoint.to_string(),
    }
}

/// Roots a streamed scanner-fact edge endpoint that names a **project symbol**,
/// not a module: a `Calls`/`Uses` endpoint is an opaque id for an emitted unit or
/// the target's canonical FQN, which the frontend emits UNROOTED. The endpoint
/// is rooted by its longest module-identity prefix (walked right-to-left over
/// `.`/`/` boundaries, so a nested module wins over its parent); an opaque id or
/// a foreign name has no such prefix and is left unchanged. Only the CURRENT
/// stream's language identities are consulted, so two languages that both define
/// `apg` can never cross.
///
/// A psfrontend opaque record id is never a symbol name and is left unchanged
/// even when a directory module shares its spelling ([`is_ps_opaque_id`]). A
/// C++ base-fused endpoint (`/base.Ns.Type`) is matched by the base module
/// identity and roots through [`root_module_fqn`] to `cpp..Ns.Type`, exactly the
/// declaration parent's rendering; an under-base endpoint keeps the ordinary
/// path-component strip (`/base/src/cpplib.Ns.Name` → `cpp.src/cpplib.Ns.Name`).
pub(crate) fn root_edge_endpoint(
    language: &str,
    endpoint: &str,
    module_identities: &HashMap<String, HashSet<String>>,
    base: &Path,
) -> String {
    // A psfrontend opaque record id is never a module identity: leave it
    // unchanged even beside a directory module of the same spelling.
    if language == "ps" && is_ps_opaque_id(endpoint) {
        return endpoint.to_string();
    }
    let Some(identities) = module_identities.get(language) else {
        return endpoint.to_string();
    };
    if has_module_prefix(identities, endpoint) {
        return root_module_fqn(language, endpoint, base);
    }
    // A COBOL root-level declaration (`PROG`, `PROG.MAIN-PARA`) names the empty
    // root module, which no `/`/`.` prefix can match.
    if language == "cobol" && identities.contains("") && !is_cobol_opaque_id(endpoint) {
        return format!(
            "{}.{endpoint}",
            rooted_scope(language, "", module_identities, base)
        );
    }
    endpoint.to_string()
}

/// [`root_edge_endpoint`] for a streamed edge: a csharp endpoint it leaves
/// unchanged (no module-identity prefix) that is not a declaration record id
/// the stream already admitted is a global-namespace canonical FQN (`Alpha.M`),
/// rooted at the bare `csharp` Language id like its declaration
/// ([`rooted_scope`]). The C# frontend emits every declaration record before
/// its edges, so the admitted-id test is exact.
pub(crate) fn root_stream_edge_endpoint(
    language: &str,
    endpoint: &str,
    is_declaration_id: impl Fn(&str) -> bool,
    module_identities: &HashMap<String, HashSet<String>>,
    base: &Path,
) -> String {
    let rooted = root_edge_endpoint(language, endpoint, module_identities, base);
    if language == "csharp" && rooted == endpoint && !is_declaration_id(endpoint) {
        return format!("{language}.{endpoint}");
    }
    rooted
}
