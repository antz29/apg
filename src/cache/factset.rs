//! The per-stream **write-through fact set**: a stream's [`LanguageSet`] — its
//! record metadata beside its standard [`crate::schema::Record`] facts —
//! replaced wholesale by [`replace_language_set`] over an injected store view.
//! These decisions are pure over that injected view, so they are pinned by
//! unit and int tests alone.

use std::collections::BTreeMap;

use crate::cache::LanguageRecordRow;
use crate::schema::Record;

/// One stream's write-through fact set: its stream id, its stored record
/// metadata (provenance and diff baseline) beside its standard
/// [`Record`] facts in emitted order. A scanner run's set replaces the
/// stream's stored set wholesale — record and facts travel as one set — and
/// names no other stream's set.
#[derive(Debug, Clone, PartialEq)]
pub struct LanguageSet {
    /// The stream id this set belongs to.
    pub lang: String,
    /// The stream's record metadata row: provenance and diff baseline.
    pub record: LanguageRecordRow,
    /// The stream's standard `schema::Record` facts, in emitted order.
    pub facts: Vec<Record>,
}

/// The wholesale-replacement decision for stream `lang` over the injected
/// store view `stored` (each stream id's stored set): returns the set that
/// replaces `lang`'s stored set wholesale beside the superseded stored set it
/// drops (`None` when the stream had no stored set). Every stored entry of
/// `lang` — its record and its fact set — is superseded: no stored fact
/// survives into the replacement unless the emitted set carries it, and the
/// record and fact set are replaced as one set. No other stream's set is named
/// or read: the outcome depends only on `stored.get(lang)`, so replacing
/// `lang` leaves every other stream's stored set untouched.
pub fn replace_language_set(
    lang: &str,
    emitted: &LanguageSet,
    stored: &BTreeMap<String, LanguageSet>,
) -> (LanguageSet, Option<LanguageSet>) {
    let mut replacement = emitted.clone();
    replacement.lang = lang.to_string();
    (replacement, stored.get(lang).cloned())
}
