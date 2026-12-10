//! Deterministic spec lint (`apg spec lint`) and the shared wording classifier.
//!
//! `apg spec lint` is the read-only, whole-durable-spec integrity check that
//! sits beside review. It reports the shared mechanical validator set (the
//! SPEC §4 edge-kind matrix, the event-only `publishes`/`subscribes` target
//! rule, and the whole-model cardinalities — the SAME functions the write path
//! calls, never a reimplementation), the mechanical R3/R4 violations, the
//! tier-1-3 body-budget rule and tier-1-3 wording that is not timeless — all as
//! **errors**, on one list and one non-zero exit path; a sound spec prints
//! exactly `no violations`.
//!
//! **Scope** (`--tier`) is cumulative (SPEC §9.2): the named tier is checked
//! together with every tier above it in the catalog ladder (`requirements`
//! alone, `domain` with `requirements`, `solution` with both), so the per-node
//! rules, R3/R4, note confinement, the body budget and the wording rule all
//! select nodes by that ladder. The shared mechanical validator still
//! receives the full model and applies its own scope ([`model_errors`]).
//! Scope and **context** are orthogonal: the context is always ordinary lint
//! (a missing Component `implemented-by` is permitted, SPEC §8.2). Save and
//! merge-strength contexts are internal caller choices of the shared
//! validator's `Context`, never lint flags.
//!
//! Ordinary lint excludes the whole-model change-set delta coverage gates
//! (SPEC §9.3): they are plan-verification concerns, owned by
//! `crate::plan_cmd::change_set_spec_delta` / `coverage_check` behind
//! `apg plan verify`, never additional lint structural rules.
//! `wording_warning` is the single definition of the tier-1-3 timeless-wording
//! rule: plain `apg spec lint` and the `apg node add` / `apg node update` write
//! hooks all consume it (never the resolution-scoped gate, which stays
//! structural). The linter is read-only — it never writes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::layers::{
    Context, Layer, NodeFile, fqn, layer_of, parse_fqn, validate_cardinalities, validate_edges,
    validate_event_targets,
};

/// The `--tier` scope of one lint run (SPEC §9.4): absent means all tiers.
const TIER_FLAG: &str = "--tier";

/// Resolve a `--tier` value to its [`Layer`] (SPEC §9.4): `requirements`,
/// `domain`, or `solution`. `implementation` is outside the tier-1-3
/// specification this lint surface implements, so it is a usage error rather
/// than a silent no-op; every other value is invalid.
fn parse_tier(value: &str) -> anyhow::Result<Layer> {
    match value {
        "requirements" => Ok(Layer::Requirements),
        "domain" => Ok(Layer::Domain),
        "solution" => Ok(Layer::Solution),
        "implementation" => anyhow::bail!(
            "usage: `--tier implementation` is outside the tier-1-3 spec-lint surface — expected requirements|domain|solution"
        ),
        other => anyhow::bail!(
            "usage: invalid `--tier` value `{other}` — expected requirements|domain|solution"
        ),
    }
}

/// Parse `apg spec lint`'s flags (SPEC §9.4): the optional `--tier <tier>`
/// scope, or all tiers when omitted. Unknown flags, a repeated `--tier`, a
/// missing/invalid tier value, and unexpected positional arguments are usage
/// errors.
fn parse_lint_args(args: &[String]) -> anyhow::Result<Option<Layer>> {
    let mut tier: Option<Layer> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            TIER_FLAG => {
                if tier.is_some() {
                    anyhow::bail!("usage: `--tier` may be given at most once");
                }
                let Some(value) = iter.next() else {
                    anyhow::bail!(
                        "usage: `--tier` requires a value (requirements|domain|solution)"
                    );
                };
                tier = Some(parse_tier(value)?);
            }
            other if other.starts_with('-') => {
                anyhow::bail!("usage: unknown flag `{other}` for `apg spec lint`")
            }
            other => anyhow::bail!(
                "usage: unexpected argument `{other}` for `apg spec lint` — the surface is `apg spec lint [--tier requirements|domain|solution]`"
            ),
        }
    }
    Ok(tier)
}

/// The assembled FQN → node-file view the shared validators take.
fn assembled_nodes(nodes: &[NodeFile]) -> BTreeMap<String, &NodeFile> {
    nodes
        .iter()
        .map(|n| (fqn(layer_of(&n.layer), &n.node_type, &n.name), n))
        .collect()
}

/// The shared mechanical validator set over the durable model (SPEC §9.1):
/// the SPEC §4 edge-kind matrix ([`validate_edges`]), the event-only
/// `publishes`/`subscribes` target rule ([`validate_event_targets`]) plus the
/// whole-model cardinalities ([`validate_cardinalities`]) — the SAME functions
/// the write path calls, never a reimplementation. Returns one message per
/// violation.
///
/// `tier` is the **scope** ([`Layer`] or all tiers) and `context` is the
/// **consistency boundary** (SPEC §9.2): scope selects which tier's rules are
/// checked, context only governs the deferred Component `implemented-by`
/// presence rule (SPEC §8.2).
///
/// A scoped run validates one cumulative source-layer slice: an edge is in
/// scope when its SOURCE layer is the selected tier or a tier above it, so
/// `--tier requirements` validates requirements-sourced edges alone,
/// `--tier domain` adds domain-sourced edges, and `--tier solution` adds
/// solution-sourced edges; no `--tier` validates every edge. The same `tier`
/// is handed to [`validate_cardinalities`]. Every validated edge's authored
/// endpoints must exist in the model — endpoint existence is structural
/// (drift), not an out-of-scope "downstream completeness" question, so a
/// single-tier run flags a dangling authored endpoint on the edges it
/// validates (SPEC §9.2).
///
/// `unmerged` names the path-derived identities of conflict-marker node files
/// the resolution walk skipped: such a file still exists at its identity, so an
/// edge naming one of those identities is not a dangling reference. Ordinary
/// lint passes an empty set; the resolution-scoped gate
/// ([`lint_resolution_scoped`]) passes the skipped identities.
/// Pure — no I/O.
pub(crate) fn model_errors(
    nodes: &[NodeFile],
    tier: Option<Layer>,
    context: Context,
    unmerged: &BTreeSet<String>,
) -> Vec<String> {
    let assembled = assembled_nodes(nodes);
    let mut errors: Vec<String> = Vec::new();

    // Cumulative source-layer scope: the selected tier plus every tier above
    // it in catalog order (requirements < domain < solution), so a single-tier
    // run validates the edges its own layer sources.
    let mut edges: Vec<(&str, &str, &str)> = Vec::new();
    for (from, node) in &assembled {
        let src_layer = layer_of(&node.layer);
        for edge in &node.out {
            let in_scope = tier.is_none_or(|scope| src_layer <= scope);
            if in_scope {
                edges.push((edge.kind.as_str(), from.as_str(), edge.target.as_str()));
            }
        }
    }

    // Matrix + endpoint identity/direction. One `validate_edges` call per edge
    // so lint reports every violation (the write path's batch stops at the
    // first) while still running the one shared implementation.
    let mut missing: BTreeSet<String> = BTreeSet::new();
    for triple in &edges {
        if let Err(err) = validate_edges(std::slice::from_ref(triple)) {
            errors.push(err.to_string());
        }
        // The property half of the `publishes`/`subscribes` matrix rows: an
        // event-only target is not expressible in `validate_edges` (it never
        // sees properties), so run the write path's shared
        // `validate_event_targets` over the same selected edges — the lint
        // reports the identical message the write surface does.
        if let Err(err) = validate_event_targets(std::slice::from_ref(triple), &assembled) {
            errors.push(err.to_string());
        }
        let (kind, source, target) = *triple;
        for endpoint in [source, target] {
            if parse_fqn(endpoint).is_ok()
                && !assembled.contains_key(endpoint)
                && !unmerged.contains(endpoint)
            {
                missing.insert(format!(
                    "edge `{kind}` endpoint `{endpoint}` is not a node of the model (dangling authored reference)"
                ));
            }
        }
    }
    errors.extend(missing);

    errors.extend(validate_cardinalities(&assembled, tier, context));
    errors
}

/// The wording-rule message [`wording_warning`] returns for tier-1-3 prose that
/// is not timeless — the single source of truth both plain lint and the
/// `apg node add` / `apg node update` write hooks report.
pub const WORDING_ADVISORY: &str = "wording: body carries future/obligation or time-relative wording — a tier-1-3 body states the rule in the timeless present (global.constraint.spec-timelessness)";

/// The shared timeless-wording classifier over a tier-1-3 node body (R1/R5):
/// returns a violation message naming the offending token(s) when `body`
/// carries future/obligation (`will`/`shall`/`must`/`should`/`would`) or
/// time-relative (`today`/`now`/`currently`/`was`/`previously`) wording, and
/// `None` when it is timeless. Pure — no I/O.
///
/// Inline-code spans between backticks are not tokenised, so a literal such as
/// `` `now` `` or `` `--no-progress` `` never trips the rule. Plain negation
/// (`not`/`never`/`no`/`without`) is not flagged: a negative rule legitimately
/// lives in a layer-scoped constraint, and [`tier_body_warning`] exempts the
/// constraint body itself. Words are matched as whole tokens
/// (case-insensitively) with edge punctuation stripped.
pub fn wording_warning(body: &str) -> Option<String> {
    const FUTURE: [&str; 5] = ["will", "shall", "must", "should", "would"];
    const TIME_RELATIVE: [&str; 5] = ["today", "now", "currently", "was", "previously"];
    let mut offending: Vec<&str> = Vec::new();
    for word in body
        .split('`')
        .step_by(2)
        .flat_map(|span| span.split_whitespace())
    {
        // Edge punctuation is stripped, interior punctuation is not: `(now)` is
        // the token `now`, while `--no-progress` stays one token.
        let tok = word.trim_matches(|c: char| !c.is_alphanumeric());
        let lowered = tok.to_lowercase();
        if (FUTURE.contains(&lowered.as_str()) || TIME_RELATIVE.contains(&lowered.as_str()))
            && !offending.contains(&tok)
        {
            offending.push(tok);
        }
    }
    if offending.is_empty() {
        None
    } else {
        Some(format!(
            "{WORDING_ADVISORY} (offending token(s): {})",
            offending.join(", ")
        ))
    }
}

/// The shared tier-1-3 wording-violation selection: a node in a tier-1-3 layer
/// (`requirements`/`domain`/`solution`) that is not a constraint — a negative
/// rule legitimately lives in a layer-scoped constraint (R2) — and whose body
/// carries non-timeless wording, a blocking violation for plain [`lint`].
/// [`lint`] and the `apg node add` / `apg node update` write hooks both consume
/// this, so their finding sets agree by construction. `pub(crate)` — the write
/// surface's single source of truth for the selection, never a public unit.
pub(crate) fn tier_body_warning(layer_dir: &str, node_type: &str, body: &str) -> Option<String> {
    let is_tier = matches!(layer_dir, "requirements" | "domain" | "solution");
    if is_tier && node_type != "constraint" {
        wording_warning(body)
    } else {
        None
    }
}

/// The note-confinement rule (`global.constraint.note-implementation-only`):
/// a `note` attaches only to implementation-layer code, so every `note` node
/// whose layer is not `implementation` yields one error string naming the
/// rule. Pure — no I/O — so the unit tier pins it over in-memory [`NodeFile`]s;
/// [`lint`] feeds it the nodes it read from the durable layer files.
/// `pub(crate)` — the lint's single source of truth for the rule, never a
/// public unit.
pub(crate) fn note_confinement_errors(nodes: &[NodeFile]) -> Vec<String> {
    nodes
        .iter()
        .filter(|n| n.node_type == "note" && n.layer != "implementation")
        .map(|n| {
            let fqn =
                crate::layers::fqn(crate::layers::layer_of(&n.layer), &n.node_type, &n.name);
            format!(
                "note `{}` is in layer `{}` — a note attaches only to implementation-layer code (global.constraint.note-implementation-only)",
                fqn, n.layer
            )
        })
        .collect()
}

/// The details-shape rule (`global.constraint.note-details-shape`,
/// `domain.constraint.details-canonical-target-set`): each `note`'s `details`
/// edge names exactly one target, and that target is a single **code** identity
/// — the code FQN the note deepens. An authored-node target is off-model: a
/// note target is refused (`global.constraint.note-implementation-only`
/// confines notes to implementation-layer code), and any other authored FQN
/// (`crate::layers::parse_fqn(target).is_ok()`) is off-model too because a
/// `details` edge names a code FQN, never a spec node — the same shape the
/// write surface's `validate_edge` enforces. One error string per violation;
/// pure — no I/O — so the unit tier pins it over in-memory [`NodeFile`]s;
/// [`lint`] feeds it the nodes it read from the durable layer files.
/// `pub(crate)` — the lint's single source of truth for the rule, never a
/// public unit.
pub(crate) fn details_shape_errors(nodes: &[NodeFile]) -> Vec<String> {
    let fqn_of =
        |n: &NodeFile| crate::layers::fqn(crate::layers::layer_of(&n.layer), &n.node_type, &n.name);
    let note_fqns: BTreeSet<String> = nodes
        .iter()
        .filter(|n| n.node_type == "note")
        .map(&fqn_of)
        .collect();

    let mut errors: Vec<String> = Vec::new();
    for n in nodes {
        if n.node_type != "note" {
            continue;
        }
        let note = fqn_of(n);
        let details: Vec<&str> = n
            .out
            .iter()
            .filter(|e| e.kind == "details")
            .map(|e| e.target.as_str())
            .collect();
        if details.len() != 1 {
            errors.push(format!(
                "R4: note `{note}` has {} `details` edge(s) — a note's details edge names exactly one code FQN",
                details.len()
            ));
            continue;
        }
        let target = details[0];
        let names_a_note = note_fqns.contains(target)
            || crate::layers::parse_fqn(target)
                .map(|(_, node_type, _)| node_type == "note")
                .unwrap_or(false);
        if names_a_note {
            errors.push(format!(
                "R4: note `{note}` details another note (`{target}`) — a note's details edge names exactly one code FQN, not another note"
            ));
        } else if crate::layers::parse_fqn(target).is_ok() {
            errors.push(format!(
                "R4: note `{note}` details authored node `{target}` — a note's details edge names exactly one code FQN, not an authored node"
            ));
        }
    }
    errors
}

/// The authored tier-1-3 body budget, in **characters** — never bytes —
/// (`requirements.requirement.spec-body-budget`): one present-tense sentence
/// of at most 244 characters. Single source of truth for the rule's threshold
/// and its message.
pub(crate) const TIER_BODY_BUDGET: usize = 244;

/// The tier-1-3 body-budget rule (`requirements.requirement.spec-body-budget`):
/// every authored body in a tier-1-3 layer (`requirements`/`domain`/`solution`)
/// is one sentence of at most [`TIER_BODY_BUDGET`] **characters** (not bytes),
/// so a body over budget yields one blocking error naming the node, its
/// character count, and the budget.
///
/// The requirement scopes the budget to the tier ("every authored requirement,
/// domain, and solution node body"), not to a node type, and states no
/// exemption. The timeless-wording rule's constraint carve-out is about a
/// constraint's negative *wording* (`global.constraint.spec-timelessness`), not
/// its *length*, so a layer-scoped constraint is included here — a negative
/// rule is still one sentence within the same budget. Pure — no I/O — so the
/// unit tier pins it over in-memory [`NodeFile`]s; [`lint`] feeds it the nodes
/// it read from the durable layer files. `pub(crate)` — the lint's single
/// source of truth for the rule, never a public unit.
pub(crate) fn body_budget_errors(nodes: &[NodeFile]) -> Vec<String> {
    let fqn_of =
        |n: &NodeFile| crate::layers::fqn(crate::layers::layer_of(&n.layer), &n.node_type, &n.name);
    nodes
        .iter()
        .filter(|n| matches!(n.layer.as_str(), "requirements" | "domain" | "solution"))
        .map(|n| (n, n.body.chars().count()))
        .filter(|(_, chars)| *chars > TIER_BODY_BUDGET)
        .map(|(n, chars)| {
            format!(
                "body budget: `{}` body is {chars} characters — an authored tier-1-3 body is one sentence of at most {TIER_BODY_BUDGET} characters (requirements.requirement.spec-body-budget)",
                fqn_of(n)
            )
        })
        .collect()
}

/// The whole-durable-spec deterministic check. Returns the blocking rule
/// violations — wording included — as one error list. Read-only — it reads the
/// durable node files and never writes, nor does it read the merge-base tree or
/// the plan store (the change-set delta coverage gates are plan-verification
/// concerns, SPEC §9.3).
///
/// `tier` is the **scope** (SPEC §9.2/§9.4) and it is cumulative: `Some(layer)`
/// checks that tier together with every tier above it in the catalog ladder
/// (`requirements` alone, `domain` with `requirements`, `solution` with both),
/// so the per-node rules, R3/R4, note confinement, the body budget and the
/// wording rule select nodes by the ladder; the shared mechanical validator
/// still receives the full model and applies its own scope ([`model_errors`]).
/// `None` checks all tiers. Scope is not context: lint always enforces the
/// ordinary-lint `Context::Lint` boundary (a missing Component `implemented-by`
/// is permitted, SPEC §8.2).
///
/// Errors (blocking — `cmd_spec` reports them and exits non-zero):
/// - **the shared mechanical validator set** — [`model_errors`] runs the SPEC
///   §4 edge-kind matrix ([`validate_edges`]), the event-only
///   `publishes`/`subscribes` target rule ([`validate_event_targets`]) and the
///   whole-model cardinalities ([`validate_cardinalities`]), the SAME functions
///   the write path uses (SPEC §9.1);
/// - **R3** — a node holds at most one note (two notes detailing one target);
/// - **R4** — each note's `details` edge names exactly one **code** identity:
///   the single code FQN the note deepens, never another note and never any
///   authored-node FQN (`global.constraint.note-details-shape`,
///   `domain.constraint.details-canonical-target-set`);
/// - **the note-confinement rule** — a note attaches only to
///   implementation-layer code, so a `note` node in the requirements, domain,
///   solution, or global layer is a violation
///   (`global.constraint.note-implementation-only`);
/// - **the tier-1-3 body budget** — an authored body in the requirements,
///   domain, or solution layer is one sentence of at most
///   [`TIER_BODY_BUDGET`] characters (counted in characters, never bytes), so
///   an over-budget body is a violation
///   (`requirements.requirement.spec-body-budget`);
/// - **the tier-1-3 timeless-wording rule** — a requirements/domain/solution
///   body that carries future/obligation or time-relative wording (inline-code
///   spans and plain negation excepted) is a violation; a layer-scoped
///   constraint is exempt (`global.constraint.spec-timelessness`).
pub fn lint(apg_root: &Path, tier: Option<Layer>) -> anyhow::Result<Vec<String>> {
    let nodes = crate::layers::read_existing_nodes(apg_root)?;
    let mut errors = lint_nodes(&nodes, tier, &BTreeSet::new());
    // Wording is a blocking rule of plain lint alone — [`lint_resolution_scoped`]
    // stays structural. One violation per scoped tier-1-3 body, the shared
    // [`tier_body_warning`] selection exempting a constraint.
    for n in &nodes {
        let in_scope = tier.is_none_or(|scope| layer_of(&n.layer) <= scope);
        if in_scope && let Some(msg) = tier_body_warning(&n.layer, &n.node_type, &n.body) {
            errors.push(format!(
                "{}: {msg}",
                fqn(layer_of(&n.layer), &n.node_type, &n.name)
            ));
        }
    }
    Ok(errors)
}

/// The rule core shared by [`lint`] and [`lint_resolution_scoped`]: run the
/// R3/R4, note-confinement, body-budget and shared mechanical validator rules
/// over an already-read durable node set. Pure — no I/O — so the
/// resolution-scoped entry can hand it the parseable subset of the tree.
/// `unmerged` is the resolution walk's skipped-identity set (empty for ordinary
/// lint). Returns the blocking structural/mechanical errors only — the wording
/// rule is plain [`lint`]'s, folded in there so the resolution gate never
/// refuses on wording.
fn lint_nodes(nodes: &[NodeFile], tier: Option<Layer>, unmerged: &BTreeSet<String>) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();

    let fqn_of =
        |n: &NodeFile| crate::layers::fqn(crate::layers::layer_of(&n.layer), &n.node_type, &n.name);

    // Scope is cumulative: the selected tier together with every tier above it
    // in the catalog ladder (`Layer`'s declaration order — requirements above
    // domain above solution), because this one selection feeds R3/R4, note
    // confinement and the body budget. The shared validator below still sees
    // the whole model and applies its own scope.
    let scoped: Vec<NodeFile> = match tier {
        Some(scope) => nodes
            .iter()
            .filter(|n| layer_of(&n.layer) <= scope)
            .cloned()
            .collect(),
        None => nodes.to_vec(),
    };

    // R3 — a node holds at most one note: count the notes detailing each target
    // (a note's `details` out-edge) and report every target with two or more.
    let mut notes_per_target: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for n in &scoped {
        if n.node_type != "note" {
            continue;
        }
        let note = fqn_of(n);
        for oe in &n.out {
            if oe.kind == "details" {
                notes_per_target
                    .entry(oe.target.clone())
                    .or_default()
                    .push(note.clone());
            }
        }
    }
    for (target, notes) in &notes_per_target {
        if notes.len() > 1 {
            errors.push(format!(
                "R3: node `{target}` holds {} notes ({}) — a node holds at most one note",
                notes.len(),
                notes.join(", ")
            ));
        }
    }

    // R4 — each note's `details` edge names exactly one **code** identity: the
    // single code FQN the note deepens, never another note and never any
    // authored-node FQN (`global.constraint.note-details-shape`,
    // `domain.constraint.details-canonical-target-set`). The pure helper is the
    // single source of truth, unit-pinned in `src/spec_lint/tests.rs`.
    errors.extend(details_shape_errors(&scoped));

    // The note-confinement rule (`global.constraint.note-implementation-only`)
    // — a note attaches only to implementation-layer code, so a `note` node in
    // the requirements, domain, solution, or global layer is a violation.
    // `read_existing_nodes` reads only durable layer files (plans holds no note
    // type and is never serialized under `apg/layers/`), so any note whose
    // layer is not `implementation` is off-model.
    errors.extend(note_confinement_errors(&scoped));

    // The tier-1-3 body budget (`requirements.requirement.spec-body-budget`) —
    // every authored requirement/domain/solution body is one sentence of at
    // most [`TIER_BODY_BUDGET`] characters (counted in characters). The pure
    // helper is the single source of truth, unit-pinned in
    // `src/spec_lint/tests.rs`.
    errors.extend(body_budget_errors(&scoped));

    // The shared mechanical validator set (SPEC §9.1): the SPEC §4 edge matrix
    // plus the whole-model cardinalities, implemented once in `layers::validate`
    // and shared with the write path. Lint enforces the ordinary-lint context
    // (SPEC §8.2): a missing Component `implemented-by` claim is permitted; a
    // present one is validated. The full model is passed so an in-scope node's
    // upstream spine path resolves even under a single-tier scope.
    errors.extend(model_errors(nodes, tier, Context::Lint, unmerged));

    errors
}

/// The resolution-scoped spec lint — the `apg spec resolve` gate.
///
/// It is [`lint`] over the **parseable** durable node files only: every
/// `apg/layers/<layer>/<type>/<name>.json` that deserializes as a [`NodeFile`]
/// and whose `layer`/`type`/`name` fields match its path is included in the
/// model (the same identity rule
/// [`read_existing_nodes`](crate::layers::read_existing_nodes) enforces), while
/// a file whose text carries git conflict-marker lines (`<<<<<<<`, `=======`,
/// `>>>>>>>`) is an unresolved file the resolve verb is working among, so it is
/// skipped **without error**. The shared rule helpers then run over the
/// included set ([`lint_nodes`]) and only real violations are returned — a
/// genuinely corrupt file with no marker line is still an error, exactly as
/// plain [`lint`] reports it.
///
/// This is what lets a resolution land while other `apg/layers/**` files are
/// still unmerged: the gate checks the model the resolution will leave, not the
/// half-merged tree it is resolving. A skipped file's **path-derived identity**
/// still exists, so an edge whose endpoint names a skipped identity is not a
/// dangling reference — a parseable node can be the source of an edge into a
/// still-conflicted file without blocking its own resolution.
///
/// Beyond the tier rules, the gate asserts the SPEC §4.1 in/out edge pairing
/// over the parseable subset ([`in_edge_pairing_errors`]): `model_errors` walks
/// out-halves only, so an `apg spec resolve` in-edge selection could otherwise
/// stage an in-half whose counterpart out-half disagrees and the mismatch would
/// surface only at the next scan. An in-half whose counterpart file is itself
/// unmerged (skipped here) cannot be checked — that window stays open to the
/// next scan. Returns the blocking **structural/mechanical** errors only: the
/// wording rule is plain [`lint`]'s concern, so the resolve gate never refuses
/// on wording.
pub fn lint_resolution_scoped(apg_root: &Path) -> anyhow::Result<Vec<String>> {
    let (nodes, unmerged) = read_parseable_nodes(apg_root)?;
    let mut errors = lint_nodes(&nodes, None, &unmerged);
    errors.extend(in_edge_pairing_errors(&nodes));
    Ok(errors)
}

/// The resolution window's in/out edge pairing rule (SPEC §4.1): every authored
/// in-half of a parseable node file must have its matching out-half in the
/// counterpart node file — the same kind, this node as the target, and equal
/// edge properties (the exact match `check_edge_pairing` requires at scan
/// time).
///
/// An in-half whose source is code-side (not a `<layer>.<type>.<name>` FQN) has
/// no node file, and one whose source file is absent from `nodes` is still
/// unmerged — its conflict-marker file was skipped by [`read_parseable_nodes`] —
/// so neither pairing can be checked in the resolution window; both are skipped
/// and left to the next scan. Pure — no I/O.
fn in_edge_pairing_errors(nodes: &[NodeFile]) -> Vec<String> {
    // FQN -> node file: the parseable identity universe an authored in-half is
    // checked against (the FQN is derived, never read from the file).
    let by_fqn: BTreeMap<String, &NodeFile> = nodes
        .iter()
        .map(|n| (fqn(layer_of(&n.layer), &n.node_type, &n.name), n))
        .collect();
    let mut errors = Vec::new();
    for (from, node) in &by_fqn {
        for in_edge in &node.in_edges {
            if parse_fqn(&in_edge.source).is_err() {
                continue;
            }
            let Some(source) = by_fqn.get(&in_edge.source) else {
                // The counterpart file is unmerged/absent — cannot check it here.
                continue;
            };
            let paired = source.out.iter().any(|out_edge| {
                out_edge.kind == in_edge.kind
                    && out_edge.target == *from
                    && out_edge.properties == in_edge.properties
            });
            if !paired {
                errors.push(format!(
                    "node `{from}` in edge `{}` <- `{}` has no matching out edge on `{}` (same kind, target, and properties) — the resolution would leave the in/out halves unpaired",
                    in_edge.kind, in_edge.source, in_edge.source
                ));
            }
        }
    }
    errors
}

/// Read the parseable durable node files under `apg/layers/` — the walk of
/// [`read_existing_nodes`](crate::layers::read_existing_nodes) with one
/// difference: a file carrying git conflict markers is skipped, treated as an
/// unresolved node file rather than a corrupt one. Returns the parseable nodes
/// and the **path-derived identities** of the skipped files (the FQN is the
/// path's layer/type/name segments), so the resolution gate can treat those
/// still-existing identities as non-dangling endpoints.
fn read_parseable_nodes(apg_root: &Path) -> anyhow::Result<(Vec<NodeFile>, BTreeSet<String>)> {
    let mut nodes: Vec<NodeFile> = Vec::new();
    let mut unmerged: BTreeSet<String> = BTreeSet::new();
    for (layer_dir, types) in crate::layers::LAYERS_TREE {
        for node_type in *types {
            let dir = apg_root
                .join(crate::layers::LAYERS_DIR)
                .join(layer_dir)
                .join(node_type);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.extension().is_some_and(|e| e == "json") {
                    continue;
                }
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
                if has_conflict_markers(&text) {
                    unmerged.insert(fqn(layer_of(layer_dir), node_type, &name));
                    continue;
                }
                let nf: NodeFile = serde_json::from_str(&text)
                    .map_err(|e| anyhow::anyhow!("{}: bad node file: {e}", path.display()))?;
                if nf.layer != *layer_dir || nf.node_type != *node_type || nf.name != name {
                    anyhow::bail!(
                        "node file {}: layer/type/name fields must match the path segments",
                        path.display()
                    );
                }
                nodes.push(nf);
            }
        }
    }
    nodes.sort_by(|a, b| (&a.layer, &a.node_type, &a.name).cmp(&(&b.layer, &b.node_type, &b.name)));
    Ok((nodes, unmerged))
}

/// Whether `text` carries a git conflict-marker line (`<<<<<<<`, `=======`, or
/// `>>>>>>>` at column zero): a node file left unmerged by a merge or rebase.
fn has_conflict_markers(text: &str) -> bool {
    text.lines().any(|line| {
        ["<<<<<<<", "=======", ">>>>>>>"]
            .iter()
            .any(|m| line.starts_with(*m))
    })
}

/// `apg spec` — the argv handler for the `spec` subcommand: the read-only
/// `lint`, git's node-file `merge-driver`, the unmerged durable-node-file
/// `conflicts` report, or the conflict-scoped `resolve`. For `lint`: parse the
/// optional `--tier` scope
/// (`requirements`/`domain`/`solution`, the named tier plus every tier above
/// it; omitted = all tiers, SPEC §9.4),
/// resolve the layout root, run [`lint`], print the blocking errors to stderr,
/// and exit non-zero (via the returned error) when any error is found; a sound
/// spec prints exactly `no violations` to stdout. Unknown flags, a repeated
/// `--tier`, a missing/invalid tier value,
/// and unexpected positional arguments are usage errors. Any other subcommand
/// is a usage error. `pub` so the CLI dispatch in `main` wires it
/// (`rust.apg.main`).
pub fn cmd_spec(args: &[String]) -> anyhow::Result<()> {
    let Some((sub, rest)) = args.split_first() else {
        anyhow::bail!(
            "usage: apg spec lint [--tier requirements|domain|solution] | merge-driver <base> <ours> <theirs> | conflicts | resolve <fqn> [--side base|ours|theirs] [--field <field>=<side>]... [--edge <out|in>:<kind>:<other>=<side>]..."
        );
    };
    match sub.as_str() {
        "lint" => {
            let tier = parse_lint_args(rest)?;
            let apg_root = crate::plan_cmd::require_apg_root()?;
            let errors = lint(&apg_root, tier)?;
            if errors.is_empty() {
                println!("no violations");
                return Ok(());
            }
            for error in &errors {
                eprintln!("apg: spec lint: {error}");
            }
            anyhow::bail!("spec lint found {} violation(s)", errors.len());
        }
        "merge-driver" => crate::spec_merge::cmd_merge_driver(rest),
        "conflicts" => crate::spec_conflict::cmd_conflicts(),
        "resolve" => crate::spec_conflict::cmd_resolve(rest),
        other => anyhow::bail!(
            "usage: apg spec lint | merge-driver | conflicts | resolve (got `{other}`)"
        ),
    }
}

#[cfg(test)]
mod tests;
