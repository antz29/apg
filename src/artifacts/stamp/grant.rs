//! The role table behind `requirements.constraint.stamp-name-vocabulary-is-role-bound`.
//!
//! A stamp name is `<kind>:<scope>`; the table keys each signer as the
//! `agent.<stem>` identity the agent frontend renders and lists the names that
//! signer may issue. Only reviewer agents hold entries — a trailing `*` covers
//! the numbered families (`review:plan-phase-<n>` and its siblings). No author,
//! builder, navigator or researcher may sign, so its stem has no row.
//!
//! The three spine reviewers each sign their own tier: `requirements-reviewer`,
//! `domain-reviewer` and `solution-reviewer` hold that tier's cumulative
//! `lint:<tier>` check beside its `review:<tier>` verdict. `constraints-reviewer`
//! is the sole `review:global` holder and holds no lint scope, because
//! `apg spec lint --tier` ends at `solution`.

/// The names each signer may issue, keyed by `agent.<stem>`.
///
/// `requirements-reviewer`, `domain-reviewer` and `solution-reviewer` each sign
/// their own tier: its cumulative `lint:<tier>` check beside its
/// `review:<tier>` verdict. `constraints-reviewer` signs `review:global` alone —
/// the sole holder of that verdict, carrying no `lint:` scope because
/// `apg spec lint --tier` has no global tier. `plan-review` signs the
/// plan-boundary verdicts: the skeleton, each phase, the holistic pass and each
/// phase pre-start revalidation. `implementation-phase-reviewer` signs the
/// per-phase implementation verdict.
pub const GRANTS: &[(&str, &[&str])] = &[
    (
        "agent.requirements-reviewer",
        &["lint:requirements", "review:requirements"],
    ),
    ("agent.domain-reviewer", &["lint:domain", "review:domain"]),
    (
        "agent.solution-reviewer",
        &["lint:solution", "review:solution"],
    ),
    ("agent.constraints-reviewer", &["review:global"]),
    (
        "agent.plan-review",
        &[
            "review:plan-skeleton",
            "review:plan-phase-*",
            "review:plan-holistic",
            "review:phase-pre-start-*",
        ],
    ),
    (
        "agent.implementation-phase-reviewer",
        &["review:implementation-phase-*"],
    ),
];

/// Whether a granted `pattern` covers the stamp `name`: an exact match, or — for
/// a pattern ending in `*` — the numbered family it prefixes.
fn granted(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

/// Whether `signer` (an `agent.<stem>` identity) may issue the stamp `name`.
///
/// An unknown signer, or a name no row grants it, is outside the grant.
pub fn check_grant(signer: &str, name: &str) -> bool {
    GRANTS
        .iter()
        .find(|(agent, _)| *agent == signer)
        .is_some_and(|(_, patterns)| patterns.iter().any(|pattern| granted(pattern, name)))
}

/// The signer identity from `APG_CALLER_AGENT`, normalised to the `agent.<stem>`
/// form [`check_grant`] keys on: a bare stem gains the `agent.` prefix, while a
/// value already carrying it is kept. Unset or blank refuses, naming the
/// variable and how it is set.
pub fn signer_from_env() -> anyhow::Result<String> {
    let Some(value) = std::env::var("APG_CALLER_AGENT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        anyhow::bail!(
            "refused: issuing a stamp needs an agent identity, but `APG_CALLER_AGENT` is unset or empty. Fix: set `APG_CALLER_AGENT` to the signing agent's stem (the suite exports it from the agent definition, e.g. `requirements-reviewer`)."
        );
    };
    Ok(if value.starts_with("agent.") {
        value
    } else {
        format!("agent.{value}")
    })
}
