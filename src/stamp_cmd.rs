//! `apg plan stamp` — issue a signed stamp of a named relevant set.
//!
//! One verb: `apg plan stamp <project> <name>`. It is a project-context act
//! (R3): the worktree/branch guard runs before the named project is resolved,
//! then the project is resolved to its own worktree `apg/` root through the plan
//! envelope's one project seam. From there [`cmd_stamp`] carries the whole
//! issuance refusal surface — a malformed `<kind>:<scope>` name, an
//! undeterminable signer, a name outside the signer's granted role, and a name
//! whose reviewed artifact does not exist — delegating the name parse, the
//! signer and the grant table to [`relevant_set`] and [`grant`], and the append
//! itself to [`issue`]. On success the content sha the event recorded is
//! printed.

use crate::artifacts::stamp::{grant, issue, relevant_set};

/// Issues a stamp of `name`'s reviewed set in `project` as the signing agent
/// `APG_CALLER_AGENT` names, printing the content sha it recorded.
pub fn cmd_stamp(args: &[String]) -> anyhow::Result<()> {
    let (Some(project), Some(name)) = (
        args.first().map(String::as_str),
        args.get(1).map(String::as_str),
    ) else {
        anyhow::bail!(
            "usage: apg plan stamp <project> <name> — issue a signed stamp of `<name>`'s reviewed set in `<project>`"
        );
    };

    // R3: a stamp is a project-context act. The guard runs before the named
    // project is resolved, so an absent context refuses as such rather than as
    // an unregistered project.
    let apg_root_hint = crate::plan_cmd::envelope::require_apg_root()?;
    crate::git::require_project_context(&apg_root_hint)?;
    let apg_root = crate::plan_cmd::envelope::project_apg_root(&apg_root_hint, project)?;

    // The name's parse yields the set selector and the kind; the raw string
    // `name` is the exact `<kind>:<scope>` the parse accepted, recorded verbatim
    // as the event's `name`.
    let (stamp, _kind) = relevant_set::parse_name(name)?;
    let signer = grant::signer_from_env()?;
    if !grant::check_grant(&signer, name) {
        anyhow::bail!(
            "refused: `{signer}` is not granted the stamp name `{name}`. Fix: issue it as a reviewer the grant table covers that name for (`requirements-reviewer` ahead of `review:requirements`, `domain-reviewer` ahead of `review:domain`, `solution-reviewer` ahead of `review:solution`, `agent.constraints-reviewer` as `review:global`'s sole holder and holder of no lint scope, `plan-review` for the plan bounds, `implementation-phase-reviewer` for an implementation phase), or pick a name `{signer}` holds."
        );
    }
    if !relevant_set::artifact_exists(stamp, &apg_root, project)? {
        anyhow::bail!(
            "refused: stamp name `{name}` has no reviewed artifact in project `{project}` — the `apg/layers/` files or plan phase it covers do not exist. Fix: author the artifact this name reviews, then re-run `apg plan stamp {project} {name}`."
        );
    }

    let sha = issue::issue_stamp(stamp, name, &apg_root, project, &signer)?;
    println!("{sha}");
    Ok(())
}
