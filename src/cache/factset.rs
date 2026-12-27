//! The per-language **current fact set**: the pure decisions that judge a
//! language's stored facts complete as a whole and replace it wholesale.
//!
//! The store holds one current fact set per language — that language's file
//! units, module scaffolding and refs ([`crate::cache::ModuleScaffolding`]). A
//! fact set is judged complete only as a whole against its observed files and
//! module scaffolding; a language whose set is absent or incomplete is a scan
//! target. These decisions are pure over an injected fact-set view, so they are
//! pinned by unit and int tests alone.

use std::collections::{BTreeMap, BTreeSet};

use crate::cache::ModuleScaffolding;

/// One language's current fact set in the shared fact store: its file units,
/// module scaffolding and refs, replaced wholesale by a scanner run for that
/// language and judged complete as a whole.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanguageFactSet {
    /// The language id this set belongs to.
    pub lang: String,
    /// The repo-relative path -> blob OID of every stored file unit in the set.
    pub units: BTreeMap<String, String>,
    /// The language's stored module scaffolding, when a record exists.
    pub scaffolding: Option<ModuleScaffolding>,
    /// The language's stored refs: its observed file set, repo-relative path ->
    /// blob OID.
    pub refs: BTreeMap<String, String>,
}

/// The injected fact-set view the pure decision tables read: for every language
/// in play, its stored fact set (when one exists — an absent key is no stored
/// set) alongside its observed files (repo-relative path -> blob OID). Pure and
/// in-memory, so unit and int tests drive the tables with no store, git or
/// filesystem read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FactSetView {
    /// The stored fact set per language in play.
    pub fact_sets: BTreeMap<String, LanguageFactSet>,
    /// The observed files per language in play: repo-relative path -> blob OID.
    pub observed: BTreeMap<String, BTreeMap<String, String>>,
}

/// The per-language completeness decision: true when `fact_set` is complete as a
/// whole for `lang` against its observed files (`observed`: repo-relative path ->
/// blob OID). An absent set is incomplete; a set is complete only when its file
/// units and refs match the observed file set exactly — every observed file at
/// its observed OID, with no superseded entry — and its stored module
/// scaffolding is present and its own.
pub fn language_fact_set_complete(
    lang: &str,
    fact_set: Option<&LanguageFactSet>,
    observed: &BTreeMap<String, String>,
) -> bool {
    let Some(fact_set) = fact_set else {
        return false;
    };
    if fact_set.lang != lang || fact_set.units != *observed || fact_set.refs != *observed {
        return false;
    }
    let Some(scaffolding) = &fact_set.scaffolding else {
        return false;
    };
    let prefix = format!("{lang}.");
    let rooted = |fqn: &str| fqn == lang || fqn.starts_with(&prefix);
    !scaffolding.languages.is_empty()
        && scaffolding.languages.iter().all(|l| l == lang)
        && scaffolding.modules.iter().all(|m| rooted(m))
        && scaffolding
            .language_edges
            .iter()
            .all(|(from, to)| from == lang && rooted(to))
}

/// The scan-target selection table: every language in play whose stored fact
/// set is absent or incomplete ([`language_fact_set_complete`]); a language
/// with a complete fact set is reused and absent from the result. The languages
/// in play are the view's stored fact sets and observed file sets keyed
/// together.
pub fn target_languages(view: &FactSetView) -> BTreeSet<String> {
    let empty: BTreeMap<String, String> = BTreeMap::new();
    view.fact_sets
        .keys()
        .chain(view.observed.keys())
        .filter(|lang| {
            let observed = view.observed.get(*lang).unwrap_or(&empty);
            !language_fact_set_complete(lang.as_str(), view.fact_sets.get(*lang), observed)
        })
        .cloned()
        .collect()
}

/// One language L's wholesale-replacement outcome: the emitted fact set that
/// replaces L's stored set, beside the entries of L's superseded set that are
/// dropped. The outcome names only L, so replacing it leaves every other
/// language's stored fact set untouched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FactSetReplacement {
    /// The language id whose fact set is replaced.
    pub lang: String,
    /// The emitted fact set that replaces L's stored set wholesale — its file
    /// units, module scaffolding and refs.
    pub fact_set: LanguageFactSet,
    /// The superseded stored unit entries to drop: repo-relative path -> old
    /// blob OID (a stored entry that differs from the emitted one or is absent
    /// from it).
    pub dropped_units: BTreeMap<String, String>,
    /// The superseded stored ref entries to drop: repo-relative path -> old
    /// blob OID (a stored entry that differs from the emitted one or is absent
    /// from it).
    pub dropped_refs: BTreeMap<String, String>,
    /// Whether a superseded stored module scaffolding is dropped (the stored
    /// scaffolding is absent from the emitted set or differs from it).
    pub dropped_scaffolding: bool,
}

/// The wholesale-replacement decision table for language `lang`: from the
/// language's emitted fact set (its file units, module scaffolding and refs)
/// and the stored state (`view`), produce the replacement outcome for `lang`.
/// The emitted fact set replaces `lang`'s stored set wholesale when one exists,
/// every superseded stored unit, ref or scaffolding entry is listed to drop,
/// and no other language's stored fact set is named or read into the outcome —
/// replacing `lang` leaves every other language untouched.
pub fn fact_set_replacement_decision(
    lang: &str,
    emitted: &LanguageFactSet,
    view: &FactSetView,
) -> FactSetReplacement {
    let mut fact_set = emitted.clone();
    fact_set.lang = lang.to_string();
    let stored = view.fact_sets.get(lang);
    let mut dropped_units = BTreeMap::new();
    let mut dropped_refs = BTreeMap::new();
    let mut dropped_scaffolding = false;
    if let Some(stored) = stored {
        for (path, oid) in &stored.units {
            if fact_set.units.get(path) != Some(oid) {
                dropped_units.insert(path.clone(), oid.clone());
            }
        }
        for (path, oid) in &stored.refs {
            if fact_set.refs.get(path) != Some(oid) {
                dropped_refs.insert(path.clone(), oid.clone());
            }
        }
        dropped_scaffolding = stored
            .scaffolding
            .as_ref()
            .is_some_and(|stored_scaffolding| {
                fact_set.scaffolding.as_ref() != Some(stored_scaffolding)
            });
    }
    FactSetReplacement {
        lang: lang.to_string(),
        fact_set,
        dropped_units,
        dropped_refs,
        dropped_scaffolding,
    }
}
