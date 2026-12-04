//! The scan-hygiene predicate `is_blacklisted`: the user blacklist, the
//! default build-output trees, the containing checkout's gitignore, the config
//! `ignore` list, and the structural config scope.

use std::path::Path;

use super::IngestOptions;
use super::identity::structural_scope_excludes;

/// The scan-hygiene predicate: a record is out of scope when
///
/// - its canonical FQN carries a user blacklist prefix, or
/// - its repo-relative source path (or identity) sits under a default
///   build-output tree — `.git/**` or `target/**`, via the shared
///   [`crate::classify::is_build_output_path`] predicate, or
/// - the prebuilt config `ignore` matcher ([`IngestOptions::ignore`]) covers
///   that path — the authoritative `apg/config.json` `ignore` drop for every
///   path-carrying record (code, structural and Agent alike) and for a
///   structural module identity — or
/// - that path is gitignored by the containing checkout: the scan's content
///   identity already excludes ignored content, so keeping it would make the
///   graph a function of checkout state rather than of authored content. A
///   scan installs one [`crate::git::IgnoreProbe`] as its context, so the
///   per-record question is answered from that single index read; with no
///   probe installed the verdict falls back to
///   [`crate::git::path_is_ignored`], which re-discovers the repository and
///   re-reads the index on every call.
///
/// A record on a STRUCTURAL stream (see
/// [`crate::classify::is_structural_language`]) is additionally dropped when the
/// config scope excludes it, so the scanner's claim walk and this blacklist
/// agree exactly on `target`/`.git`/gitignored/config-excluded paths and a
/// structural record is never silently kept or lost. Code streams are
/// unaffected.
///
/// A record also never belongs in the graph when its repo-relative path — or,
/// on a structural stream, its module identity — is the tool-owned top-level
/// `apg/` layout: that directory holds config, layers and transient state,
/// never authored source. This is config-independent (the layout is present in
/// every project) and matches only a TOP-LEVEL `apg` component, so a source
/// directory legitimately named `apg` elsewhere (`src/apg/...`) survives.
///
/// `path` is `None` for records that carry no source location (modules) and
/// for edge endpoints, whose FQN prefix is still honoured. A **structural
/// module** identity is a repo-relative tree in disguise (`misc.apg/.trans`):
/// the scanner's walk prunes only `target`/`node_modules`/`.git`/`.worktrees`
/// and never consults `.gitignore`, so a path-less structural module whose
/// identity sits under a gitignored/build-output/config-ignored tree is dropped
/// here exactly as its File records are — otherwise an empty `module:misc.<ignored-tree>`
/// would survive. The check is scoped to an fqn actually rooted under the
/// current structural language id, so a code FQN or an opaque id is never
/// re-interpreted as a path. An edge into a dropped record dangles and is
/// pruned by the final cleanup.
pub(crate) fn is_blacklisted(
    fqn: &str,
    path: Option<&str>,
    language: &str,
    opts: &IngestOptions,
) -> bool {
    if opts.blacklist.iter().any(|p| fqn.starts_with(p.as_str())) {
        return true;
    }
    let Some(path) = path else {
        // The bare `<language>.` root (empty identity) is the repo root: it is
        // never build-output/gitignored, so it always survives.
        if crate::classify::is_structural_language(language)
            && let Some(identity) = fqn
                .strip_prefix(language)
                .and_then(|rest| rest.strip_prefix('.'))
        {
            if under_apg_layout(identity) {
                return true;
            }
            if opts
                .ignore
                .is_some_and(|matcher| matcher.is_ignored(&format!("{identity}/")))
            {
                return true;
            }
            if crate::classify::is_build_output_path(identity) {
                return true;
            }
            let ignored = crate::git::with_current_probe(|probe| match probe {
                Some(probe) => probe.is_ignored(Path::new(identity)),
                None => opts
                    .base
                    .is_some_and(|base| crate::git::path_is_ignored(base, Path::new(identity))),
            });
            if ignored {
                return true;
            }
        }
        return false;
    };
    if opts.ignore.is_some_and(|matcher| matcher.is_ignored(path)) {
        return true;
    }
    if crate::classify::is_build_output_path(path) {
        return true;
    }
    if under_apg_layout(path) {
        return true;
    }
    if crate::classify::is_structural_language(language)
        && structural_scope_excludes(path, opts.config)
    {
        return true;
    }
    crate::git::with_current_probe(|probe| match probe {
        Some(probe) => probe.is_ignored(Path::new(path)),
        None => opts
            .base
            .is_some_and(|base| crate::git::path_is_ignored(base, Path::new(path))),
    })
}

/// True when a repo-relative identity is the tool-owned top-level `apg/` layout
/// itself or anything below it. Only the FIRST component is matched, so a
/// legitimate source tree named `apg` deeper in the repo (`src/apg/...`) is
/// untouched.
fn under_apg_layout(identity: &str) -> bool {
    identity == "apg" || identity.starts_with("apg/")
}
