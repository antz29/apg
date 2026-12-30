//! Relocated e2e tests for `apg project`.
//! The `project_cmd` module is e2e-only — every test
//! does real I/O — so there is no sibling `src/project_cmd/tests.rs` and this
//! crate holds both the tests and their `mod tests`-root support helpers.

mod common;

use apg::artifacts;
use apg::artifacts::stamp::event::{StampEvent, record_event};
use apg::artifacts::stamp::serialise::serialise_log;
use apg::artifacts::stamp::store::StampStore;
use apg::git;
use apg::layers::{self, InEdge, NodeFile, OutEdge};
use apg::plan_cmd;
use apg::project_cmd::*;
use apg::registry;
use apg::schema::Record;
use apg::specs;
use apg::testutil::{self, Repo};
use common::wt_commit;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The module/fqn namespace the payload fixtures use.
const MOD: &str = "fixture.mod";
/// The synthetic scanned source path: repo-relative, as every `File` identity
/// is — the stamp content fold resolves it through the git HEAD tree.
const FILE: &str = "code/seed.go";
/// The hermetic scan (`testutil::scan_checkout`, lang_switch `go`) roots the
/// frontend-emitted module identity, so the canonical FQN of the fixture's
/// scanned code is `go.fixture.mod.*` — the form every scanned-code
/// expectation and every authored `implemented-by` target must use.
const MOD_FQN: &str = "go.fixture.mod";

fn start_scan(dir: &Path) -> anyhow::Result<()> {
    testutil::scan_checkout(dir)
}

/// Rewrites the fixture's committed `apg/config.json` (the whole file)
/// and commits it, so the layout declares `version` (`None` → the
/// unversioned, pre-versioning shape).
fn set_layout_version(repo: &Repo, version: Option<&str>) {
    let json = match version {
        Some(v) => {
            format!("{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{v}\"\n}}\n")
        }
        None => "{ \"default\": \"src\", \"types\": [] }\n".to_string(),
    };
    repo.write("apg/config.json", &json);
    repo.commit_all("set layout version");
}

/// The binary's version with a patch bump — same major.minor, so the R10
/// gate must proceed (patch differences never block).
fn patch_shifted_version() -> String {
    let v: Vec<u64> = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|p| p.parse().unwrap())
        .collect();
    format!("{}.{}.{}", v[0], v[1], v[2] + 1)
}

/// A version whose major.minor is guaranteed older than the binary's
/// (e.g. 0.9.x for a 0.10.4 binary).
fn older_minor_version() -> String {
    let v: Vec<u64> = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|p| p.parse().unwrap())
        .collect();
    if v[1] > 0 {
        format!("{}.{}.0", v[0], v[1] - 1)
    } else {
        format!("{}.99.0", v[0].saturating_sub(1))
    }
}

/// A version whose major.minor is guaranteed newer than the binary's
/// (e.g. 0.11.x / 1.x for a 0.10.4 binary).
fn newer_minor_version() -> String {
    let v: Vec<u64> = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|p| p.parse().unwrap())
        .collect();
    format!("{}.{}.0", v[0], v[1] + 1)
}

// ------------------------------------------------------------------
// task-4 AC (int): one command yields worktree + branch + branch DB off
// the DEFAULT branch; in-context re-run no-ops and prints the path;
// identity correct in worktree vs main.
// ------------------------------------------------------------------

// ------------------------------------------------------------------
// task-12 (e2e): start on main -> mutate -> verify -> merge -> main
// rebuild; verify rejects unrealized planned nodes, dangling targets,
// and unresolved feedback.
// ------------------------------------------------------------------

/// Authors the durable spec as a node file under `apg/layers/` (the
/// new-model store) rather than the retired `apg/specs/` JSONL: one
/// requirement node rooted in a User through `requires` (the minimum a
/// whole-model merge-strength check accepts), written through the node-file
/// mutation funnel (guard → validate → atomic write → commit → re-merge).
/// `implemented_by` is the Component's single `implemented-by` target — a real
/// scanned-code FQN in the calling fixture's code universe.
///
/// `project` is the fixture's registry name: the phase-2 write gate refuses this
/// requirements/domain/solution write without a current predecessor, so
/// [`testutil::issue_plan_stamps`] runs over it immediately ahead of the write —
/// singular and per-write, because a tier stamp's sha covers the content it
/// reviews and the write stales it.
fn write_spec_node(wt_apg: &Path, project: &str, implemented_by: &str) {
    testutil::issue_plan_stamps(wt_apg, project).unwrap();
    let mut requirement = nf(
        "requirements",
        "requirement",
        "timer",
        "A workitem can be started",
        &[("id", "R1")],
    );
    requirement
        .in_edges
        .push(in_e("requires", "requirements.user.agent"));
    requirement
        .in_edges
        .push(in_e("driven-by", "domain.service.tick-svc"));
    let mut user = nf(
        "requirements",
        "user",
        "agent",
        "The codebase agent that starts workitems.",
        &[],
    );
    user.out
        .push(out_e("requires", "requirements.requirement.timer"));
    let mut svc = nf("domain", "service", "tick-svc", "One tick", &[]);
    svc.out
        .push(out_e("driven-by", "requirements.requirement.timer"));
    svc.in_edges.push(in_e("contains", "domain.group.billing"));
    svc.in_edges
        .push(in_e("realises", "solution.component.tick-cmp"));
    let mut grp = nf("domain", "group", "billing", "the billing group", &[]);
    grp.out.push(out_e("contains", "domain.service.tick-svc"));
    let mut cmp = nf("solution", "component", "tick-cmp", "tick component", &[]);
    cmp.out.push(out_e("realises", "domain.service.tick-svc"));
    cmp.out.push(out_e("is-role", "solution.role.tick-role"));
    cmp.out.push(out_e("implemented-by", implemented_by));
    let mut role = nf(
        "solution",
        "role",
        "tick-role",
        "the tick role",
        &[("applies-to", "component")],
    );
    role.in_edges
        .push(in_e("is-role", "solution.component.tick-cmp"));
    layers::write_project(wt_apg, &[requirement, user, svc, grp, cmp, role], &[]).unwrap();
}

/// A plan whose single task plans `fixture.mod.Widget` (not yet real
/// code) and carries one open feedback on the task.
fn plan_records(with_feedback: bool) -> Vec<Record> {
    let mut r: Vec<Record> = vec![
        Record::PlanPhase {
            fqn: "foo/plan.phase-01".into(),
            number: 1,
            title: "P1".into(),
            deliverable: "D".into(),
            status: "pending".into(),
            completion: None,
        },
        Record::Task {
            fqn: "foo/plan.phase-01.task-1".into(),
            title: "T".into(),
            status: "pending".into(),
        },
        Record::StructCreate {
            from: "foo/plan.phase-01.task-1".into(),
            to: format!("{MOD_FQN}.Widget"),
        },
        Record::Contains {
            from: "foo/plan.phase-01".into(),
            to: "foo/plan.phase-01.task-1".into(),
            properties: layers::NodeProperties::default(),
        },
        Record::PlannedNode {
            fqn: format!("{MOD_FQN}.Widget"),
            kind: "struct".into(),
            name: "Widget".into(),
            parent: MOD_FQN.into(),
        },
    ];
    if with_feedback {
        r.push(Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "unresolved".into(),
            status: "open".into(),
            disposition: String::new(),
        });
        r.push(Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
    }
    r
}

/// The split store's one write for `project`: the records are saved first so
/// the declared phases are readable, each phase's
/// `review:implementation-phase-<n>` review stamp is issued over them
/// (`testutil::issue_implementation_phase_stamps`), and the store is saved once
/// more so that save derives the completion latch over all four conditions —
/// the phase's non-empty task set, every task `done` or `cancelled`, the valid
/// `review:implementation-phase-<n>` stamp and zero open Feedback — never a
/// recorded review. Each scenario's record set carries only the phases,
/// tasks, planned nodes and (where asserted) the `Feedback`/`Reviews` pair its
/// subject needs.
fn write_plan(apg_root: &Path, project: &str, records: &[Record]) -> anyhow::Result<()> {
    plan_cmd::store::save_store(apg_root, project, records)?;
    testutil::issue_implementation_phase_stamps(apg_root, project)?;
    plan_cmd::store::save_store(apg_root, project, records)
}

/// A minimal renderable plan store content for `project`: one `PlanPhase`
/// carrying `deliverable`. The rendered `## Phases` table's Deliverable cell
/// carries that text, so a binding test can tell which checkout's store a bound
/// read actually touched (the `# Plan — <project>` header is identical for
/// both).
fn plan_with_deliverable(project: &str, deliverable: &str) -> Vec<Record> {
    vec![Record::PlanPhase {
        fqn: format!("{project}/plan.phase-01"),
        number: 1,
        title: "P1".to_string(),
        deliverable: deliverable.to_string(),
        status: "pending".to_string(),
        completion: None,
    }]
}

// ------------------------------------------------------------------
// phase-5 task-1 (e2e): bootstrap dogfood — the apg-projects change-set
// re-materializes in the layers model through the REAL project flow
// (SPEC §6: "this spec ... will be re-materialized in the new model
// later" — this is that re-materialization): start from the main
// checkout (worktree + branch + copied scan) -> author the tiers as node
// files through the write_project funnel (the same funnel `apg node`/
// `apg edge` use) -> the transient plan ingests alongside -> verify ->
// merge -> main rebuild. Plus the SPEC §6 guard: the test worktree
// `apg/.worktrees/test` stays until before shipping and cleanup deletes
// no branch.
// ------------------------------------------------------------------

/// The code FQNs the solution tier's `implemented-by` edges claim — all
/// resolve in the fixture's scanned graph, and the plan's tasks must touch
/// every one of them for derived solution coverage (SPEC §5).
const IMPL_FQNS: [&str; 5] = [
    "go.fixture.mod.ProjectStart",
    "go.fixture.mod.MutationGuard",
    "go.fixture.mod.LayersSerializer",
    "go.fixture.mod.PlanBridge",
    "go.fixture.mod.InitVersionGate",
];

/// A bare node file (identity + prose + metadata; edges added by the
/// pairing helpers below).
fn nf(layer: &str, node_type: &str, name: &str, body: &str, props: &[(&str, &str)]) -> NodeFile {
    NodeFile {
        layer: layer.to_string(),
        node_type: node_type.to_string(),
        name: name.to_string(),
        body: body.to_string(),
        properties: props
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        out: Vec::new(),
        in_edges: Vec::new(),
    }
}

fn out_e(kind: &str, target: &str) -> OutEdge {
    OutEdge {
        kind: kind.to_string(),
        target: target.to_string(),
        properties: BTreeMap::new(),
    }
}

fn in_e(kind: &str, source: &str) -> InEdge {
    InEdge {
        kind: kind.to_string(),
        source: source.to_string(),
        properties: BTreeMap::new(),
    }
}

/// Pushes a node and records its FQN (`<layer>.<type>.<name>`) in `idx`.
fn tier_push(nodes: &mut Vec<NodeFile>, idx: &mut BTreeMap<String, usize>, n: NodeFile) {
    let f = format!("{}.{}.{}", n.layer, n.node_type, n.name);
    idx.insert(f, nodes.len());
    nodes.push(n);
}

/// Adds one edge to BOTH endpoint files (SPEC §4.1 pairwise rule — out in
/// the source's file, matching in in the target's).
fn tier_edge(
    nodes: &mut [NodeFile],
    idx: &BTreeMap<String, usize>,
    kind: &str,
    from: &str,
    to: &str,
) {
    nodes[idx[from]].out.push(out_e(kind, to));
    nodes[idx[to]].in_edges.push(in_e(kind, from));
}

/// The re-materialized apg-projects tiers in the layers model: tier 1
/// (stakeholder/user + the 20 requirements R1–R20 with their `contains`
/// decomposition edges, AC constraints), tier 2 (the
/// change-sets domain: group/entities/events/value + the four domain laws
/// as constraints), tier 3 (the apg-cli C4 solution: system + five
/// containers, each with a component that realises the change-set-records
/// service and is `implemented-by` its code FQN), plus the
/// implementation-layer notes (each detailing exactly one code FQN —
/// notes are confined to the implementation layer), threaded through the
/// strictly sequential spine (Requirement ←driven-by— Service ←realises—
/// Component —implemented-by→ code). Bodies are condensed from
/// plans/SPEC-apg-projects.md §1–6 and the old-model bootstrap
/// apg/specs/apg-projects.jsonl — the lossy mapping is the spec-writer's
/// judgement (SPEC §4.1 "re-materialize instead").
fn apg_projects_tier_nodes() -> Vec<NodeFile> {
    let mut nodes: Vec<NodeFile> = Vec::new();
    let mut idx: BTreeMap<String, usize> = BTreeMap::new();

    // --- Tier 1: requirements -------------------------------------
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "stakeholder",
            "maintainer",
            "The apg maintainers — anyone with an interest in the projects model and its dogfooding (SPEC §1: a thing that has an opinion).",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "user",
            "agent",
            "The codebase agents (navigator/implementer) — a thing that uses the system (SPEC §6 agent flow: the navigator runs `apg project start <name>` from the main checkout and operates with cwd inside the worktree).",
            &[],
        ),
    );
    // (id, feature, body) — condensed from the old-model bootstrap
    // requirements (apg/specs/apg-projects.jsonl), source cites kept.
    let reqs: &[(&str, &str, &str)] = &[
        (
            "R1",
            "project-start",
            "`apg project start <name>` creates the project context in one command: worktree + branch off the default branch + branch DB, at <main>/apg/.worktrees/<project>, idempotent only for the current context (SPEC §2.1).",
        ),
        (
            "R2",
            "project-start",
            "Hard refusals at project start: non-git dirs (suggest `apg init`), a dirty main, an unborn HEAD, and a collision naming the actual state plus the fix; a start inside a worktree refuses as start is a main-checkout operation (SPEC §2.1).",
        ),
        (
            "R3",
            "mutation-guard",
            "The membership guard covers writes only — reads stay allowed and `project start` is unguarded — and a refused write names which half of membership failed: the worktree or the branch, since main is never a mutation place (SPEC §2.2).",
        ),
        (
            "R4",
            "mutation-guard",
            "The guard lives in the central mutation funnel — `write_jsonl_and_reingest` beside the staleness gate — so one check covers every mutation, and non-git test fixtures carry a real project context with a branch and a worktree (SPEC §2.3).",
        ),
        (
            "R5",
            "mutation-guard",
            "`apg plan apply` is named `apg plan verify`: the guarded pre-merge coherence gate that refuses planned nodes, dangling nodes and open feedback, while `apg project merge` runs it, merges and rebuilds main from the main checkout.",
        ),
        (
            "R6",
            "binary-plumbing",
            "The git2 crate is built with `default-features = false` — no https or ssh, so no OpenSSL — the git CLI is never shelled out to, push and tag stay human-approved acts, and `cargo check` plus `cargo test` pass green (SPEC §2.3).",
        ),
        (
            "R7",
            "binary-plumbing",
            "Root resolution stays split — the walk-up finds the checkout-local `apg/`, git2 supplies identity (branch, checkout path, main path, worktree existence), and a cheap check errors when the git root lacks the walked-up `apg/` (SPEC §2.3).",
        ),
        (
            "R8",
            "binary-plumbing",
            "Graph mutations auto-commit on the project branch through git2 — one commit per logical mutation, with the staleness anchor re-recorded — while plan mutations never commit, since `.trans` is gitignored and transient (SPEC §2.3/§4.2).",
        ),
        (
            "R9",
            "init-version-gate",
            "`apg init` scaffolds `apg/.worktrees/` with its gitignore entry and writes the binary version into `apg/config.json` as a binary-managed `version` field, which `apg project start` self-heals along with the dir and gitignore when absent.",
        ),
        (
            "R10",
            "init-version-gate",
            "The version gate blocks rather than warns — a same-major.minor layout proceeds, a missing `version` or any major/minor mismatch blocks with upgrade guidance, and both `apg scan` and `apg project start` apply it (SPEC §2.4).",
        ),
        (
            "R11",
            "tier-model",
            "One model per layer under the 2.0 catalog: requirements (stakeholder, user, requirement tree, note, constraint), domain, solution, the transient `plans` bridge and the scanned implementation code, to which notes attach only (SPEC §3.1).",
        ),
        (
            "R12",
            "tier-model",
            "Domain names stay plain: groups nest groups, attributes are core, supporting or generic with an optional root, an entity is an entity or an event, a value is immutable, a service is stateless, and the solution tier is C4 only (SPEC §3.1).",
        ),
        (
            "R13",
            "tier-model",
            "Write time enforces the sequential spine and the relationship catalogue beside the node rules: the name allowlist, the FQN form `<layer>.<type>.<name>`, unique names per layer and type, an acyclic contains tree and no dangling references.",
        ),
        (
            "R14",
            "tier-model",
            "Coupling is derived, never stored, and the context-map flavours are attributes on `calls`, `publishes` and `subscribes` edges rather than node types, while a constraint is prose over things that exist whose satisfaction is a review judgement.",
        ),
        (
            "R15",
            "serialization",
            "Storage policy is separate from the six-layer catalog: plans serialize under `apg/.trans/plans/`, implementations stay scanned, and one durable `apg/layers/` file per node — its name the identity — holds its layer, type, name and edges.",
        ),
        (
            "R16",
            "serialization",
            "Every edge lives in both endpoint files, a half-edge without its match fails ingestion, code endpoints are exempt from that pairing, and a rename or deletion is one atomic write-through that commits once and restores on failure.",
        ),
        (
            "R17",
            "serialization",
            "Legacy `apg/specs/*.jsonl` and `apg/notes/` go unread and the version gate blocks an old layout, so the model is re-materialized by judgement, and the vocabularies hold only the catalog, code and transient kinds.",
        ),
        (
            "R18",
            "plans-transient",
            "Plans are the transient tier-4 bridge: plan nodes, phases, tasks and feedback live only under `apg/.trans/plans/`, joined by contains and gates edges, and verification items are the plan's test tier, not graph content.",
        ),
        (
            "R19",
            "plans-transient",
            "Coverage is derived and enforced: every solution node's `implemented-by` FQN is touched by at least one plan task, so the plan is the HOW for the whole solution and the bridge is complete exactly when coverage holds (SPEC §5).",
        ),
        (
            "R20",
            "rollout",
            "The apg repo dogfoods the model: the navigator runs `apg project start <name>` from the main checkout, the binary prints the worktree path, and the suite tools work unchanged inside it, while this bootstrap change-set predates the command.",
        ),
    ];
    for (id, feature, body) in reqs {
        tier_push(
            &mut nodes,
            &mut idx,
            nf(
                "requirements",
                "requirement",
                &id.to_lowercase(),
                body,
                &[("id", id), ("feature", feature)],
            ),
        );
    }
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "constraint",
            "ac-start-one-command",
            "R1 AC (§2.1): one `apg project start <name>` command yields the worktree + branch + branch DB — the branch DB exists after start.",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "constraint",
            "ac-refusals-name-fix",
            "R2 AC (§2.1): every hard-refusal case exits 1 with a fix line on stderr naming the actual state and the command that fixes it.",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "requirements",
            "constraint",
            "ac-membership-names-half",
            "R3 AC (§2.2): a refused mutation's error names which membership half failed (branch half vs worktree half) plus one actionable fix line.",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "implementation",
            "note",
            "bootstrap-dogfood",
            "This session is the bootstrap dogfood: branch/worktree created manually because `apg project start` does not exist yet; from the next feature onward the binary handles it. This change-set is standalone (SPEC §6).",
            &[("kind", "background")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "implementation",
            "note",
            "worktree-safety",
            "The fixed worktree location <main>/apg/.worktrees/<project> is a gitignored path INSIDE the main checkout — tested and verified safe; the test worktree apg/.worktrees/test stays until before shipping; cleanup deletes no branch (SPEC §2.1/§6).",
            &[("kind", "background")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "implementation",
            "note",
            "write-through-regression",
            "Regression target (bootstrap note-18): a node rewrite must preserve/rewrite ALL incident edges — never drop them silently. The old-model body-upsert did exactly that; the 2.0 atomic write-through (R16, §4.1) is the fix.",
            &[("kind", "design")],
        ),
    );

    // --- Tier 2: domain -------------------------------------------
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "group",
            "change-sets",
            "The domain models the change-set: a project is a container for a change-set over the graph and its code — not a spec, not a plan — and the worktree context, the membership guard, the node files and the plan bridge all express that concept.",
            &[("attribute", "core")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "service",
            "change-set-records",
            "The change-set bookkeeping behaviour: recording project membership, node-file writes, and the pairwise-edge invariants every mutation holds (SPEC §4).",
            &[],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "entity",
            "project",
            "The change-set container from `apg project start <name>`: a git worktree at <main>/apg/.worktrees/<project> on a branch named after the project — branch name == project name is the membership mechanism — off the repo's DEFAULT branch.",
            &[("kind", "entity")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "entity",
            "graph-node",
            "The universal graph node the serialization and pairwise-edge rules talk about: code nodes (scanned, never serialized) and tier-1–3 nodes (one file per node under the apg/layers/ tree) (SPEC §3.1/§5).",
            &[("kind", "entity")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "entity",
            "project-started",
            "The event a change-set comes into being: `apg project start <name>` creates the project context — worktree + branch + auto-scan branch DB in one command (SPEC §2.1).",
            &[("kind", "event")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "entity",
            "node-file-written",
            "The event a node file lands in the worktree: every node/edge mutation writes its file(s) and auto-commits on the project branch — one commit per logical mutation (SPEC §4.2).",
            &[("kind", "event")],
        ),
    );
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "domain",
            "value",
            "node-name",
            "A node's file name IS its identity — the name allowlist [a-z0-9][a-z0-9-]* (refuse, never sanitize); FQN = <layer>.<type>.<name>, no project prefix (SPEC §3.3/§4.1).",
            &[],
        ),
    );
    for (name, body) in [
        (
            "project-name",
            "A project's branch-name identity — branch name == project name is the membership mechanism (SPEC §2.1).",
        ),
        (
            "start-command",
            "The command that creates a project context: `apg project start <name>` (SPEC §2.1).",
        ),
        (
            "node-file-path",
            "A node file's path under apg/layers/: <layer>/<type>/<name>.json (SPEC §3.3/§4.1).",
        ),
    ] {
        tier_push(&mut nodes, &mut idx, nf("domain", "value", name, body, &[]));
    }
    for (name, body) in [
        (
            "mutation-requires-project",
            "\"It is not possible to mutate the graph without a project — at all\" (SPEC §2.2): writes refuse outside a project context — membership = the project's worktree on the project's branch.",
        ),
        (
            "pairwise-edge-matching",
            "An edge appears in BOTH endpoint files (out in the source's, in in the target's); a match requires the same source, kind, target, AND properties; outgoing edges are canonical (SPEC §4.1).",
        ),
        (
            "plan-covers-solution",
            "Every solution node's implemented-by FQN must be touched by at least one plan task; the bridge is complete iff coverage holds (SPEC §5).",
        ),
        (
            "drift-is-error",
            "An implemented-by code FQN gone from the scanned graph is spec drift and an error — the scanned graph is the stronger check (resolves → real, planned → pending, gone → error) (SPEC §4.1).",
        ),
    ] {
        tier_push(
            &mut nodes,
            &mut idx,
            nf("domain", "constraint", name, body, &[]),
        );
    }

    // --- Tier 3: solution -----------------------------------------
    tier_push(
        &mut nodes,
        &mut idx,
        nf(
            "solution",
            "system",
            "apg-cli",
            "The apg binary itself — the single C4 system that hosts the project commands, the mutation guard, the layers serializer, the plan bridge and the init/version gate (SPEC §2.3/§6).",
            &[],
        ),
    );
    for (name, kind, body) in [
        (
            "project-commands",
            "app",
            "The `apg project` command surface: `apg project start <name>` (§2.1) and `apg project merge` = verify gate → merge → main rebuild, binary-operated via git2 from the main checkout (§2.3).",
        ),
        (
            "mutation-guard",
            "service",
            "The cross-cutting enforcement point: the project membership guard in the central mutation funnel write_jsonl_and_reingest beside the staleness gate (§2.2/§2.3), plus the pre-merge coherence gate behind `apg plan verify` (§2.2).",
        ),
        (
            "layers-serializer",
            "app",
            "The node-file serializer behind §3 (tier model, edge-kind validation matrix) and §4 (apg/layers/ layout, one file per node, pairwise edges, atomic write-throughs, auto-commit).",
        ),
        (
            "plan-bridge",
            "app",
            "The transient tier-4 bridge (§5): PlanPhase/Task/planned Implementation nodes live only in apg/.trans/plans/ per branch, never durable; Task→Implementation verbs; feedback transient in .trans mirrors.",
        ),
        (
            "init-version-gate",
            "app",
            "`apg init` scaffolding apg/.worktrees/ + gitignore entry + binary-managed `version` in apg/config.json (§2.4), and the version gate (blocks not warns; applies to apg scan + apg project start; init is the upgrade act).",
        ),
    ] {
        tier_push(
            &mut nodes,
            &mut idx,
            nf("solution", "container", name, body, &[("kind", kind)]),
        );
    }
    // --- Roles: the architectural classification of each container and its
    // component (SPEC §3.3/§4.4: exactly one `is-role` target each).
    for (name, body) in [
        (
            "command-surface",
            "The command-surface role: the project command entry points.",
        ),
        (
            "guard",
            "The enforcement role: the membership and pre-merge coherence guards.",
        ),
        (
            "serializer",
            "The persistence role: the node-file serializer and auto-commit.",
        ),
        (
            "bridge",
            "The bridge role: the transient tier-4 plan bridge.",
        ),
        (
            "version-gate",
            "The scaffolding role: init scaffolding and the version gate.",
        ),
    ] {
        tier_push(
            &mut nodes,
            &mut idx,
            nf("solution", "role", name, body, &[("applies-to", "both")]),
        );
    }

    // --- The spine + trees (paired both halves, SPEC §4) ----
    let req_fqns: Vec<String> = (1..=20)
        .map(|i| format!("requirements.requirement.r{i}"))
        .collect();
    // requires: User → every Requirement.
    for r in &req_fqns {
        tier_edge(&mut nodes, &idx, "requires", "requirements.user.agent", r);
    }
    // requires: the Stakeholder roots the rollout requirement (every
    // Stakeholder/User requires at least one Requirement, SPEC §4.1).
    tier_edge(
        &mut nodes,
        &idx,
        "requires",
        "requirements.stakeholder.maintainer",
        "requirements.requirement.r20",
    );
    // contains: the requirement decomposition (SPEC §4.1 source ordering; the
    // R8→R6/R7 pair mirrors the bootstrap feedback-1 resolution).
    for (from, to) in [
        ("r2", "r1"),
        ("r3", "r1"),
        ("r4", "r3"),
        ("r5", "r4"),
        ("r7", "r6"),
        ("r8", "r6"),
        ("r8", "r7"),
        ("r10", "r9"),
        ("r15", "r10"),
        ("r16", "r15"),
        ("r17", "r10"),
        ("r19", "r18"),
    ] {
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            &format!("requirements.requirement.{from}"),
            &format!("requirements.requirement.{to}"),
        );
    }
    // driven-by: the change-set-records domain service → every Requirement.
    for r in &req_fqns {
        tier_edge(
            &mut nodes,
            &idx,
            "driven-by",
            "domain.service.change-set-records",
            r,
        );
    }
    // contains: the change-sets group hosts its service and entities.
    for (name, node_type) in [
        ("change-set-records", "service"),
        ("project", "entity"),
        ("graph-node", "entity"),
        ("project-started", "entity"),
        ("node-file-written", "entity"),
    ] {
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            "domain.group.change-sets",
            &format!("domain.{node_type}.{name}"),
        );
    }
    // contains: an Entity owns its Value(s) (SPEC §4.2 — every Entity owns at
    // least one Value).
    for (entity, value) in [
        ("graph-node", "node-name"),
        ("project", "project-name"),
        ("project-started", "start-command"),
        ("node-file-written", "node-file-path"),
    ] {
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            &format!("domain.entity.{entity}"),
            &format!("domain.value.{value}"),
        );
    }
    // contains: System ⊃ the five Containers.
    for c in [
        "project-commands",
        "mutation-guard",
        "layers-serializer",
        "plan-bridge",
        "init-version-gate",
    ] {
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            "solution.system.apg-cli",
            &format!("solution.container.{c}"),
        );
    }
    // Each Container contains one Component; the Component realises the
    // change-set-records service and is `implemented-by` its scanned code FQN
    // (the external boundary — code-exempt, spec-side only, validated against
    // the scanned graph at write time and at scan).
    for (i, container) in [
        "project-commands",
        "mutation-guard",
        "layers-serializer",
        "plan-bridge",
        "init-version-gate",
    ]
    .iter()
    .enumerate()
    {
        let component = format!("{container}-impl");
        tier_push(
            &mut nodes,
            &mut idx,
            nf(
                "solution",
                "component",
                &component,
                "The implementation component behind its container (SPEC §3.1).",
                &[],
            ),
        );
        tier_edge(
            &mut nodes,
            &idx,
            "contains",
            &format!("solution.container.{container}"),
            &format!("solution.component.{component}"),
        );
        tier_edge(
            &mut nodes,
            &idx,
            "realises",
            &format!("solution.component.{component}"),
            "domain.service.change-set-records",
        );
        nodes[idx[&format!("solution.component.{component}")]]
            .out
            .push(out_e("implemented-by", IMPL_FQNS[i]));
    }
    // is-role: each Container and its Component classify under exactly one Role
    // (SPEC §4.4 — a Role may classify several architectural elements).
    for (container, role) in [
        ("project-commands", "command-surface"),
        ("mutation-guard", "guard"),
        ("layers-serializer", "serializer"),
        ("plan-bridge", "bridge"),
        ("init-version-gate", "version-gate"),
    ] {
        for source in [
            format!("solution.container.{container}"),
            format!("solution.component.{container}-impl"),
        ] {
            tier_edge(
                &mut nodes,
                &idx,
                "is-role",
                &source,
                &format!("solution.role.{role}"),
            );
        }
    }
    // details: an implementation-layer note attaches to the code it explains
    // (`global.constraint.note-implementation-only`): notes live only in the
    // implementation layer, and each `details` edge names exactly one non-note
    // node — here a scanned CODE FQN (`global.constraint.note-details-shape`).
    // A code endpoint has no node file, so only the note's out-half exists; the
    // pairing check parses-and-skips a code target.
    for (note, code) in [
        (
            "implementation.note.bootstrap-dogfood",
            "go.fixture.mod.ProjectStart",
        ),
        (
            "implementation.note.worktree-safety",
            "go.fixture.mod.MutationGuard",
        ),
        (
            "implementation.note.write-through-regression",
            "go.fixture.mod.LayersSerializer",
        ),
    ] {
        nodes[idx[note]].out.push(out_e("details", code));
    }

    nodes
}

/// The transient plan that pairs with the re-materialized tiers (SPEC §5):
/// one phase, and one `modifies` task per solution `implemented-by` FQN —
/// derived coverage holds, no planned
/// nodes, no feedback, so the verify gate passes green. FQNs are
/// project-prefixed (`<project>/plan…`), matching the branch/project name
/// the plan JSONL lives under (`.trans/plans/<project>.jsonl`).
fn apg_projects_plan_records(project: &str) -> Vec<Record> {
    let mut r: Vec<Record> = vec![Record::PlanPhase {
        fqn: format!("{project}/plan.phase-01"),
        number: 1,
        title: "rollout".to_string(),
        deliverable: "re-materialized tiers".to_string(),
        status: "pending".to_string(),
        completion: None,
    }];
    for (i, code) in IMPL_FQNS.iter().enumerate() {
        let task = format!("{project}/plan.phase-01.task-{}", i + 1);
        r.push(Record::Task {
            fqn: task.clone(),
            title: format!("touch {code}"),
            status: "pending".to_string(),
        });
        r.push(Record::StructModify {
            from: task.clone(),
            to: code.to_string(),
        });
        r.push(Record::Contains {
            from: format!("{project}/plan.phase-01"),
            to: task,
            properties: layers::NodeProperties::default(),
        });
    }
    r
}

/// Every durable FQN the re-materialization authors — the e2e asserts the
/// branch DB holds all of them (tier 1 + tier 2 + tier 3).
fn expected_tier_fqns() -> Vec<String> {
    let mut fqns: Vec<String> = (1..=20)
        .map(|i| format!("requirements.requirement.r{i}"))
        .collect();
    fqns.extend([
        "requirements.stakeholder.maintainer".to_string(),
        "requirements.user.agent".to_string(),
        "requirements.constraint.ac-start-one-command".to_string(),
        "requirements.constraint.ac-refusals-name-fix".to_string(),
        "requirements.constraint.ac-membership-names-half".to_string(),
        "implementation.note.bootstrap-dogfood".to_string(),
        "implementation.note.worktree-safety".to_string(),
        "implementation.note.write-through-regression".to_string(),
        "domain.group.change-sets".to_string(),
        "domain.entity.project".to_string(),
        "domain.entity.graph-node".to_string(),
        "domain.entity.project-started".to_string(),
        "domain.entity.node-file-written".to_string(),
        "domain.value.node-name".to_string(),
        "domain.constraint.mutation-requires-project".to_string(),
        "domain.constraint.pairwise-edge-matching".to_string(),
        "domain.constraint.plan-covers-solution".to_string(),
        "domain.constraint.drift-is-error".to_string(),
        "solution.system.apg-cli".to_string(),
        "solution.container.project-commands".to_string(),
        "solution.container.mutation-guard".to_string(),
        "solution.container.layers-serializer".to_string(),
        "solution.container.plan-bridge".to_string(),
        "solution.container.init-version-gate".to_string(),
    ]);
    fqns
}

/// Opens the project worktree's repository, mutates one tracked path in a
/// new commit, and returns its head sha — the "project work in progress"
/// state a delete abandons.
fn wt_append_commit(wt: &Path, rel: &str, content: &str, msg: &str) -> String {
    let p = wt.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, content).unwrap();
    wt_commit(wt, &[rel], msg)
}

/// Asserts the project `name` of the fixture `repo` is fully present:
/// branch exists, worktree registered, worktree dir exists.
fn assert_project_present(repo: &testutil::Repo, name: &str) {
    let main_repo = git2_repo_test(repo);
    assert!(
        main_repo.find_branch(name, git2::BranchType::Local).is_ok(),
        "project `{name}` branch must exist"
    );
    assert!(
        main_repo.find_worktree(name).is_ok(),
        "project `{name}` worktree must be registered"
    );
    assert!(
        repo.project_worktree_dir(name).is_dir(),
        "project `{name}` worktree dir must exist"
    );
}

/// Asserts the project `name` of the fixture `repo` is fully gone:
/// branch deleted, worktree unregistered, worktree dir removed.
fn assert_project_gone(repo: &testutil::Repo, name: &str) {
    let main_repo = git2_repo_test(repo);
    assert!(
        main_repo
            .find_branch(name, git2::BranchType::Local)
            .is_err(),
        "project `{name}` branch must be deleted"
    );
    assert!(
        main_repo.find_worktree(name).is_err(),
        "project `{name}` worktree must be unregistered"
    );
    assert!(
        !repo.project_worktree_dir(name).exists(),
        "project `{name}` worktree dir must be removed"
    );
}

/// Asserts `landed` is `branch`'s tree plus the one rendered change-set log the
/// merge stages at `apg/logs/<project>.log`: every other entry carries the same
/// blob at the same mode, so the landing is the squashed branch tree — never a
/// tree of its own and never the default branch's.
fn assert_landing_equals_branch_tree_plus_log(
    landed: &git2::Tree<'_>,
    branch: &git2::Tree<'_>,
    project: &str,
) {
    let log_rel = format!("{}/logs/{project}.log", specs::LAYOUT);
    assert!(
        landed.get_path(Path::new(&log_rel)).is_ok(),
        "the landing must stage the rendered change-set log at `{log_rel}`"
    );
    assert!(
        branch.get_path(Path::new(&log_rel)).is_err(),
        "the branch tip must not already carry the merge-staged log `{log_rel}`"
    );
    let entries = |tree: &git2::Tree<'_>| -> Vec<(String, git2::Oid, u32)> {
        let mut entries = Vec::new();
        tree.walk(git2::TreeWalkMode::PreOrder, |root, entry| {
            if entry.kind() != Some(git2::ObjectType::Tree) {
                entries.push((
                    format!("{root}{}", entry.name().unwrap_or_default()),
                    entry.id(),
                    entry.filemode() as u32,
                ));
            }
            0
        })
        .unwrap();
        entries.retain(|(path, _, _)| path != &log_rel);
        entries.sort();
        entries
    };
    assert_eq!(
        entries(landed),
        entries(branch),
        "the landed tree must equal the merged (branch) tree apart from the staged change-set log"
    );
}

/// Spawns `apg project delete <name> [--dump-log]` as a real CLI child from the
/// main checkout (delete is a main-checkout operation), capturing its output.
/// An isolated `HOME` keeps the child off the developer's global config — the
/// same form the other spawned-delete case uses.
fn spawn_project_delete(repo: &testutil::Repo, name: &str, dump_log: bool) -> std::process::Output {
    let home = repo.root.join("home");
    let mut args = vec!["project", "delete", name];
    if dump_log {
        args.push("--dump-log");
    }
    testutil::ApgCommand::new(&args)
        .cwd(&repo.root)
        .env("HOME", home.to_str().unwrap())
        .output()
}

fn git2_repo_test(repo: &testutil::Repo) -> git2::Repository {
    git2::Repository::open(&repo.root).unwrap()
}

/// The main checkout's project-registry path, canonicalized the way the
/// production commands resolve it: `git::repo_identity` canonicalizes the
/// checkout root, so a `/var` → `/private/var` temp symlink must never split
/// the store into two files (one the fixture writes, one the binary reads).
fn registry_path_of(repo: &testutil::Repo) -> PathBuf {
    registry::registry_path(&repo.root.canonicalize().unwrap())
}

/// The project-context refusal contract: the caller's current branch is named,
/// exactly one `Fix:` line is present, and exactly one of `apg project start` /
/// `apg project claim` (as given by `fix`) appears.
fn assert_refusal_contract(stderr: &str, current_branch: &str, fix: &str) {
    assert!(
        stderr.contains(&format!("branch `{current_branch}`")),
        "the refusal must name the caller's current branch `{current_branch}`: {stderr}"
    );
    assert_eq!(
        stderr.matches("Fix:").count(),
        1,
        "exactly one fix line expected: {stderr}"
    );
    assert_eq!(
        stderr.matches(fix).count(),
        1,
        "exactly one `{fix}` expected: {stderr}"
    );
}

/// A scratch repo whose main checkout holds a real `db.lbug` and whose
/// registered `alpha` worktree holds none: the main checkout's registry carries
/// `alpha` on its branch, owned by `session-a`. Returns the repo, the canonical
/// worktree root and the worktree's (absent) database path. The main database
/// existing is what makes an empty stdout/read meaningful: a fall-through would
/// find it and answer.
fn missing_worktree_db_fixture(tag: &str) -> (Repo, PathBuf, PathBuf) {
    let repo = Repo::new(tag);
    repo.write(
        "code/seed.scan.jsonl",
        &testutil::code_payload(MOD, FILE, &["Store"]),
    );
    repo.commit_all("seed code");
    testutil::scan_checkout(&repo.root).unwrap();
    let main_db = repo.apg_root().join(specs::TRANS).join("db.lbug");
    assert!(
        main_db.exists(),
        "the main checkout must hold a real database: {}",
        main_db.display()
    );

    let wt_canon = repo.start_project("alpha").canonicalize().unwrap();
    let wt_db = wt_canon
        .join(specs::LAYOUT)
        .join(specs::TRANS)
        .join("db.lbug");
    assert!(
        !wt_db.exists(),
        "the alpha worktree must hold no database: {}",
        wt_db.display()
    );

    let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
    let mut row = registry::RegistryEntry::new("alpha", &wt_canon);
    row.branch = Some("alpha".to_string());
    row.owner = Some("session-a".to_string());
    reg.put(&row).unwrap();
    (repo, wt_canon, wt_db)
}

/// A scratch git repo with real Go sources + a versioned `apg/` layout,
/// driven by the REAL candidate binary. The isolated `home` is a sibling
/// OUTSIDE the repo, so the checkout stays clean for `project start`.
fn warm_scratch(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("apg-warm-start-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo_dir = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin")).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();
    let mut opts = git2::RepositoryInitOptions::new();
    opts.initial_head("refs/heads/main");
    let repo = git2::Repository::init_opts(&repo_dir, &opts).unwrap();
    {
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "apg warm test").unwrap();
        cfg.set_str("user.email", "apg-warm@example.com").unwrap();
    }
    std::fs::write(
        repo_dir.join(".gitignore"),
        "apg/.trans/\napg/.worktrees/\napg/.scratch/\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo_dir.join(specs::LAYOUT).join(specs::TRANS)).unwrap();
    // `apg init` scaffolds the scratch dir too, and libgit2's dir-only ignore
    // entry (`apg/.scratch/`) only matches an existing directory — absent,
    // `project start`'s self-heal probe reads it as unignored and commits.
    std::fs::create_dir_all(repo_dir.join(specs::LAYOUT).join(specs::SCRATCH)).unwrap();
    std::fs::write(
        repo_dir.join(specs::LAYOUT).join("config.json"),
        format!(
            "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\"\n}}\n",
            env!("CARGO_PKG_VERSION")
        ),
    )
    .unwrap();
    std::fs::write(repo_dir.join("go.mod"), "module scratch\n\ngo 1.21\n").unwrap();
    let fixture = [
        (
            "a/a.go",
            "package a\n\ntype A struct {\n\tX int\n}\n\nfunc Leaf() int { return 1 }\n",
        ),
        (
            "b/b.go",
            "package b\n\nimport \"scratch/a\"\n\ntype B struct {\n\tA a.A\n}\n\nfunc Foo() int { return a.Leaf() }\n",
        ),
        (
            "c/c.go",
            "package c\n\nimport \"scratch/b\"\n\nfunc Bar() int { return b.Foo() }\n",
        ),
    ];
    for (rel, body) in fixture {
        let p = repo_dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    warm_commit_all(&repo_dir, "init source");
    (base, repo_dir, home)
}

fn warm_commit_all(dir: &Path, msg: &str) {
    let repo = git2::Repository::open(dir).unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let sig = repo.signature().unwrap();
    let head = repo.head().ok().map(|h| h.peel_to_commit().unwrap());
    let parents: Vec<&git2::Commit> = head.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, parents.as_slice())
        .unwrap();
}

/// Runs the candidate binary with the isolated `HOME`.
fn warm_run(repo_dir: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    testutil::ApgCommand::new(args)
        .cwd(repo_dir)
        .env("HOME", &home.to_string_lossy())
        .output()
}

/// Seeds the backlog item whose id is the project name so `apg project start
/// <id>` can claim it, committed on `dir`'s main checkout (so the tracked tree
/// stays clean at entry). Local-mode start's own backlog-layout self-heal then
/// ignores/untracks the item; a durable fixture keeps it tracked. Works on the
/// bare repo dir the CLI fixtures use.
fn seed_start_item_at(dir: &Path, id: &str) {
    // The item's `kind: feature` must resolve against a definition committed on
    // main, so the merge kind gate accepts it; seed the defaults into this same
    // commit so main stays clean.
    apg::backlog::types::seed_default_types(dir).unwrap();
    let backlog = dir.join(specs::LAYOUT).join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{id}.md")),
        format!("---\nstate: now\nrank: 10\nkind: feature\n---\n{id} body\n"),
    )
    .unwrap();
    warm_commit_all(dir, &format!("seed backlog item {id}"));
}

/// [`seed_start_item_at`] over a fixture [`Repo`].
fn seed_start_item(repo: &Repo, id: &str) {
    seed_start_item_at(&repo.root, id);
}

/// Seeds the backlog item whose id is the project name for a fixture whose
/// local backlog layout is ALREADY healed (a committed `apg/backlog/`
/// gitignore entry + `durable: false`): the `kind: feature` type definitions
/// are committed on main first, then the item is written untracked+ignored with
/// no commit of its own, so `apg project start`'s layout self-heal and claim add
/// no commit and main's HEAD — and its fresh scan — stay put.
fn seed_start_item_ignored(repo: &Repo, id: &str) {
    // The `kind: feature` definition is committed on main first (so it is
    // clean and the branch inherits it), then the item is written untracked:
    // only the item stays uncommitted.
    apg::backlog::types::seed_default_types(&repo.root).unwrap();
    warm_commit_all(&repo.root, "seed backlog types");
    let backlog = repo.apg_root().join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{id}.md")),
        format!("---\nstate: now\nrank: 10\nkind: feature\n---\n{id} body\n"),
    )
    .unwrap();
}

/// [`seed_start_item_ignored`] over a bare repo dir (the CLI fixtures).
fn seed_start_item_ignored_at(dir: &Path, id: &str) {
    // Definition committed first, item untracked (see
    // [`seed_start_item_ignored`]).
    apg::backlog::types::seed_default_types(dir).unwrap();
    warm_commit_all(dir, "seed backlog types");
    let backlog = dir.join(specs::LAYOUT).join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{id}.md")),
        format!("---\nstate: now\nrank: 10\nkind: feature\n---\n{id} body\n"),
    )
    .unwrap();
}

/// The complete durable-spec merge-driver `.gitattributes` binding: both the
/// `apg/layers/**` node files and the `apg/backlog/**` items, exactly what
/// [`apg::install::scaffold_merge_driver`] writes. A fixture that pre-commits
/// this makes `project start`'s merge-driver self-heal a no-op (a fixture that
/// committed only the layers line leaves the backlog binding to be added as an
/// extra tracked-file commit before the claim).
const MERGE_DRIVER_ATTRIBUTES: &str =
    "apg/layers/** merge=apg-durable-node\napg/backlog/** merge=apg-durable-node\n";

/// A durable-mode scratch repo driven by the REAL candidate binary: the
/// committed `apg/config.json` carries `durable: true` beside a hand-written
/// `apg/backlog/**` `ignore` entry (fixture data — the scaffold adds no
/// scan-exclusion rule; the tool-owned top-level `apg/` layout is what keeps
/// item markdown out of the graph), the merge-driver binding is already
/// committed (so `project start`'s self-heals are no-ops), and one tracked
/// `apg/backlog/<item>.md` sits in `state`.
fn durable_scratch(tag: &str, item: &str, state: &str) -> (PathBuf, PathBuf, PathBuf) {
    let (base, repo_dir, home) = warm_scratch(tag);
    std::fs::write(repo_dir.join(".gitattributes"), MERGE_DRIVER_ATTRIBUTES).unwrap();
    std::fs::write(
        repo_dir.join(specs::LAYOUT).join("config.json"),
        format!(
            "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\",\n  \"durable\": true,\n  \"ignore\": [\"apg/backlog/**\"]\n}}\n",
            env!("CARGO_PKG_VERSION")
        ),
    )
    .unwrap();
    // The tracked item's `kind: feature` resolves against the default
    // definitions committed in this same fixture commit.
    apg::backlog::types::seed_default_types(&repo_dir).unwrap();
    let backlog = repo_dir.join(specs::LAYOUT).join("backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    std::fs::write(
        backlog.join(format!("{item}.md")),
        format!("---\nstate: {state}\nrank: 10\nkind: feature\n---\n{item} body\n"),
    )
    .unwrap();
    warm_commit_all(&repo_dir, "durable backlog fixture");
    (base, repo_dir, home)
}

/// The backlog item `id` as committed at `commit` — read from the commit's
/// tree, never the working tree.
fn item_at(
    repo: &git2::Repository,
    commit: &git2::Commit<'_>,
    id: &str,
) -> apg::backlog::BacklogItem {
    let path = format!("apg/backlog/{id}.md");
    let entry = commit
        .tree()
        .unwrap()
        .get_path(Path::new(&path))
        .unwrap_or_else(|e| panic!("{path} absent from commit {}: {e}", commit.id()));
    let blob = repo.find_blob(entry.id()).unwrap();
    apg::backlog::BacklogItem::parse(
        Path::new(&path),
        std::str::from_utf8(blob.content()).unwrap(),
    )
    .unwrap()
}

/// Every commit reachable from `tip` but not from `base` — the delta a single
/// operation added to the default branch.
fn commits_between(repo: &git2::Repository, tip: git2::Oid, base: git2::Oid) -> Vec<git2::Oid> {
    let mut walk = repo.revwalk().unwrap();
    walk.push(tip).unwrap();
    walk.hide(base).unwrap();
    walk.map(|id| id.unwrap()).collect()
}

/// Every node and relationship row of the checkout's `db.lbug`, opened
/// **read-only**, as canonical `table`-qualified strings — the database-side
/// record set (code nodes/edges and the authored/transient rows) a full scan,
/// the warm-assembled branch database and an untouched main database must
/// agree on. The `Scan` control node (the export's former `scan_meta` lead)
/// and the database's `PendingRemoval` ledger are not graph records and are
/// skipped.
fn graph_records(dir: &Path) -> std::collections::BTreeSet<String> {
    let path = dir.join(specs::LAYOUT).join(specs::TRANS).join("db.lbug");
    let db = lbug::Database::new(&path, testutil::fixture_db_config().read_only(true))
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let conn = lbug::Connection::new(&db).unwrap();
    let rows = |query: &str| -> Vec<Vec<String>> {
        conn.query(query)
            .unwrap_or_else(|e| panic!("query `{query}` on {}: {e}", path.display()))
            .map(|row| row.iter().map(|v| v.to_string()).collect())
            .collect()
    };
    let mut records = std::collections::BTreeSet::new();
    for table in rows("CALL show_tables() RETURN name, type") {
        let (name, kind) = (&table[0], &table[1]);
        if name == "PendingRemoval" {
            continue;
        }
        match kind.as_str() {
            "NODE" if name == "Scan" => {}
            "NODE" => {
                for row in rows(&format!("MATCH (n:{name}) RETURN n.*")) {
                    records.insert(format!("node {name} {}", row.join("\u{1f}")));
                }
            }
            "REL" => {
                for row in rows(&format!(
                    "MATCH (a)-[r:{name}]->(b) RETURN a.fqn, b.fqn, r.*"
                )) {
                    records.insert(format!("rel {name} {}", row.join("\u{1f}")));
                }
            }
            _ => {}
        }
    }
    records
}

// ------------------------------------------------------------------
// project-start toolchain-cache seeder (phase 2) fixtures.
// ------------------------------------------------------------------

/// Seeds the main checkout's toolchain cache at `<apg_root>/.trans/cache` with
/// a Go build-cache shard and a Java class-cache surface of known bytes. The
/// `.trans` tree is gitignored, so writing it never dirties the checkout.
fn seed_main_cache(apg_root: &Path) {
    let cache = apg_root.join(specs::TRANS).join("cache");
    let shard = cache.join("go").join("0123456789ab-d");
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join("marker"), b"go build cache shard").unwrap();
    std::fs::create_dir_all(cache.join("java")).unwrap();
    std::fs::write(cache.join("java").join("surface.tsv"), b"Store\tstruct\n").unwrap();
}

/// Every regular file under `dir` as (relative path, bytes) — a byte-exact
/// tree view for the clone-versus-copy equivalence.
fn tree_contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Counts the directories named `name` anywhere under `root`.
fn count_dirs_named(root: &Path, name: &str) -> usize {
    fn walk(dir: &Path, name: &str, n: &mut usize) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name().as_os_str() == std::ffi::OsStr::new(name) {
                    *n += 1;
                }
                walk(&entry.path(), name, n);
            }
        }
    }
    let mut n = 0;
    walk(root, name, &mut n);
    n
}

/// e2e tier -- real I/O: every test here creates/merges/deletes real git
/// worktrees and branches, or drives the candidate `apg` binary. Each is
/// `#[ignore]`d, so a plain `cargo test` never runs one; the only entry
/// point is the named guard `cargo test-e2e`
/// (= `cargo test tests::e2e:: -- --ignored`).
mod e2e {
    use super::*;

    /// A freshly-scanned main checkout records every present stream's record
    /// and fact set in the repo-shared store (`<git-common-dir>/apg/facts.db`);
    /// `apg project start` seeds the branch `db.lbug` from main's scan without
    /// spawning a frontend, and the new worktree's first scan compares its
    /// snapshot against those repo-shared per-stream records: every stream's
    /// file map matches, so zero frontends spawn and the graph is re-assembled
    /// from the stored fact sets — equal to the full scan of the commit, with
    /// none of the retired warm-cache/incremental log lines.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn warm_cache_project_start_spawns_no_frontend_and_equals_a_full_scan() {
        let (base, repo_dir, home) = warm_scratch("warm");
        // Heal the layout before the scan so `project start`'s self-heal
        // commits nothing and the branch tree matches the scanned tree.
        std::fs::write(repo_dir.join(".gitattributes"), MERGE_DRIVER_ATTRIBUTES).unwrap();
        apg::install::scaffold_backlog_layout(&repo_dir).unwrap();
        warm_commit_all(&repo_dir, "heal layout");
        // Start claims the positional backlog item, so seed it before the scan.
        seed_start_item_ignored_at(&repo_dir, "foo");

        // Full scan on the main checkout: populates main's `.trans` and records
        // every present stream's record and fact set in the repo-shared store.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        // The baseline genuinely spawned the go frontend.
        let main_trans = repo_dir.join(specs::LAYOUT).join(specs::TRANS);
        let main_log = std::fs::read_to_string(main_trans.join("apg-frontend.log")).unwrap();
        assert!(
            main_log.contains("running go frontend"),
            "the baseline full scan must spawn the go frontend: {main_log}"
        );
        assert!(
            !main_log.contains("[scan] warm cache:") && !main_log.contains("[scan] incremental:"),
            "the full scan must not log the retired warm-cache/incremental lines: {main_log}"
        );
        // The repo-shared per-stream records hold the go stream's file map.
        let store = apg::cache::FactStore::resolve(&repo_dir.join(specs::LAYOUT))
            .expect("resolve the repo-shared fact store");
        let records = store
            .language_record_metas()
            .expect("read the stored per-stream records");
        let go = records
            .iter()
            .find_map(|(lang, record)| (lang == "go").then_some(record))
            .expect("the go stream's record must be stored in the repo-shared store");
        for path in ["a/a.go", "b/b.go", "c/c.go"] {
            assert!(
                go.file_map.contains_key(path),
                "the stored go file map must cover {path}: {:?}",
                go.file_map.keys().collect::<Vec<_>>()
            );
        }
        let full_scan_records = graph_records(&repo_dir);
        assert!(
            !full_scan_records.is_empty(),
            "the full scan must emit a graph"
        );

        // Project start: worktree + branch + branch DB copied from main —
        // no frontend scan, no new frontend process.
        let start = warm_run(&repo_dir, &home, &["project", "start", "foo"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );

        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("foo");
        let wt_trans = wt.join(specs::LAYOUT).join(specs::TRANS);
        assert!(
            wt_trans.join("db.lbug").exists(),
            "the branch db.lbug must be seeded"
        );
        // The copied log is unchanged — start appended nothing, so no new
        // frontend ran.
        assert_eq!(
            std::fs::read_to_string(wt_trans.join("apg-frontend.log")).unwrap(),
            main_log,
            "the copied frontend log must be byte-identical — no new frontend ran during start"
        );

        // Discard the seeded derived index so the worktree's first scan runs
        // the write-through assembly: its snapshot is compared against the
        // repo-shared per-stream records (all matching), zero frontends spawn
        // and the graph is re-assembled from the stored fact sets.
        for name in ["db.lbug", "db.lbug.wal", "db.lbug.shm"] {
            let _ = std::fs::remove_file(wt_trans.join(name));
        }
        let wt_scan = warm_run(&wt, &home, &["scan", "."]);
        let wt_stderr = String::from_utf8_lossy(&wt_scan.stderr);
        assert!(wt_scan.status.success(), "worktree scan: {wt_stderr}");
        assert!(
            !wt_stderr.contains("[scan] running ") && !wt_stderr.contains("[scan] fast-path:"),
            "the worktree's first scan must re-assemble the shared store with zero frontends: {wt_stderr}"
        );
        assert!(
            !wt_stderr.contains("[scan] warm cache:") && !wt_stderr.contains("[scan] incremental:"),
            "the worktree scan must not log the retired warm-cache/incremental lines: {wt_stderr}"
        );
        assert!(
            wt_stderr.contains("graph (full load):") && wt_stderr.contains("[load] Database::new"),
            "the worktree's first scan must assemble the full store and run the in-process full load: {wt_stderr}"
        );

        // Same database rows — code nodes/edges and authored/transient records
        // — as the full scan of the commit.
        assert_eq!(
            graph_records(&wt),
            full_scan_records,
            "the worktree's store-assembled database rows must equal a full scan of the commit"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg project start` refuses when
    /// the main checkout has no scan OR a stale one, or when its database is
    /// present but unreadable. Every refusal sits before the gitignore
    /// self-heal, so it leaves main (and its `.gitignore`) untouched and
    /// creates no branch/worktree. The staleness verdicts and refusal lines
    /// are pinned purely by `src/git/tests.rs`'s
    /// `project_start_gate_verdict_and_refusal_over_probes` and
    /// `freshness_snapshot_with_probes_classifies_terminal_retried_and_presence_contention`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn start_refuses_when_main_scan_is_stale_or_missing() {
        // (a) No main scan at all (no `.trans/db.lbug`). The worktrees
        // ignore entry is dropped too, so a refusal that reached the
        // self-heal would visibly mutate main's `.gitignore`.
        let repo = Repo::new("start-scan-missing");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.write(".gitignore", "apg/.trans/\n");
        repo.commit_all("seed code, drop worktrees ignore");

        project_start_at(&repo.apg_root(), "foo")
            .expect_err("a missing main scan must refuse `apg project start`");
        // The refusal precedes the self-heal: `.gitignore` is untouched and
        // main is still clean.
        let ignore = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap();
        assert!(
            !ignore.contains("apg/.worktrees/"),
            "a freshness refusal must not run the gitignore self-heal: {ignore}"
        );
        assert!(repo.is_clean(), "the refusal must leave main untouched");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);

        // (b) A stale recorded scan: a fresh scan, then a later commit on
        // main makes the recorded sha/key no longer match HEAD.
        let repo = Repo::new("start-scan-stale");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the fixture scan must be fresh"
        );
        repo.write(
            "code/more.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Later"]),
        );
        repo.commit_all("later change");
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "the recorded scan is now stale for HEAD"
        );

        project_start_at(&repo.apg_root(), "foo")
            .expect_err("a stale main scan must refuse `apg project start`");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);

        // (c) A present-but-unreadable scan: main's `db.lbug` exists (so this
        // is neither "missing" — (a)'s NotApplicable path — nor "stale"), but
        // its bytes no engine parses. That read fails terminally on the first
        // attempt (no retry), so the snapshot carries zero waited and the
        // underlying cause. The worktrees ignore entry is dropped, as in (a),
        // so a refusal that reached the self-heal would visibly mutate
        // `.gitignore`.
        let repo = Repo::new("start-scan-contended");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.write(".gitignore", "apg/.trans/\n");
        repo.commit_all("seed code, drop worktrees ignore");
        start_scan(&repo.root).unwrap();
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the fixture scan must be fresh"
        );
        // Close the live session the fixture scan's freshness checks started:
        // an open handle would keep serving the old `Scan` row from its buffer
        // pool after the overwrite, so the corrupt bytes would never be
        // rejected at open. The next freshness read lazily starts a fresh
        // session over the garbage and gets that engine rejection.
        let overwrite_guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
        // Present but unreadable: overwrite the database with bytes no engine
        // parses and drop any sidecars — never remove it (absence is (a)).
        let db_path = repo.apg_root().join(specs::TRANS).join("db.lbug");
        std::fs::write(&db_path, b"not a database").unwrap();
        for sidecar in ["db.lbug.wal", "db.lbug.shm"] {
            let _ = std::fs::remove_file(repo.apg_root().join(specs::TRANS).join(sidecar));
        }
        drop(overwrite_guard);

        // The corrupt file fails terminally on the first read (no retry).
        match git::freshness_snapshot(&repo.apg_root()) {
            git::FreshnessSnapshot::Contended {
                database,
                waited,
                cause,
                ..
            } => {
                assert_eq!(
                    database, db_path,
                    "the snapshot must name the database it could not read"
                );
                assert!(
                    waited.is_zero(),
                    "a corrupt database fails on the first read (no retry)"
                );
                assert!(
                    !cause.is_empty(),
                    "the read failure must carry an underlying cause"
                );
            }
            other => panic!("an unreadable database must read Contended, got {other:?}"),
        }

        project_start_at(&repo.apg_root(), "foo")
            .expect_err("an unreadable main database must refuse `apg project start`");
        let ignore = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap();
        assert!(
            !ignore.contains("apg/.worktrees/"),
            "a contention refusal must not run the gitignore self-heal: {ignore}"
        );
        assert!(repo.is_clean(), "the refusal must leave main untouched");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    /// `apg project start`'s stale refusal presumes a scan of the checkout can
    /// succeed: its authored-ingest probe (`tree_authored_identity`) fails on a
    /// committed malformed `apg/layers` node file in a clean main checkout and
    /// succeeds on a merely stale one. The real wiring is that the main
    /// snapshot's differing labels carry `authored ingest` vs not, and both
    /// refusals leave main untouched and create no branch/worktree. The
    /// staleness verdicts and refusal lines are pinned purely by
    /// `src/git/tests.rs`'s `gate_refusal_cases`,
    /// `project_start_gate_verdict_and_refusal_over_probes` and
    /// `freshness_label_matrix_over_probes`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn start_stale_refusal_names_apg_scan_only_where_a_scan_succeeds() {
        // ---- probe errors: the stale refusal names every differing input and
        // omits the scan remedy.
        let repo = Repo::new("start-scan-remedy-ingest");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the fixture scan must be fresh"
        );
        repo.write(
            "apg/layers/requirements/requirement/malformed.json",
            "{ not json\n",
        );
        repo.commit_all("commit malformed layers node");
        assert!(
            repo.is_clean(),
            "the malformed layers node file is committed — main is clean"
        );
        assert!(
            apg::artifacts::probe::tree_authored_identity(&repo.apg_root()).is_err(),
            "a malformed layers node file must fail the authored-ingest probe"
        );
        let git::FreshnessSnapshot::Stale { differing, .. } =
            git::freshness_differences(&repo.apg_root(), &git::git_state(&repo.apg_root()))
        else {
            panic!("a malformed layers node file must make the main snapshot stale");
        };
        assert!(
            differing.contains(&"authored ingest"),
            "the failed probe must be named `authored ingest`: {differing:?}"
        );
        project_start_at(&repo.apg_root(), "foo")
            .expect_err("a failed authored-ingest probe must refuse `apg project start`");
        assert!(repo.is_clean(), "the refusal must leave main untouched");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);

        // ---- probe succeeds: a stale main scan keeps the scan guidance.
        let repo = Repo::new("start-scan-remedy-ok");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the fixture scan must be fresh"
        );
        repo.write(
            "code/more.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Later"]),
        );
        repo.commit_all("later change");
        assert!(
            apg::artifacts::probe::tree_authored_identity(&repo.apg_root()).is_ok(),
            "the authored-ingest probe must succeed for the remedy arm"
        );
        let git::FreshnessSnapshot::Stale { differing, .. } =
            git::freshness_differences(&repo.apg_root(), &git::git_state(&repo.apg_root()))
        else {
            panic!("the recorded scan is now stale for HEAD");
        };
        assert!(
            !differing.contains(&"authored ingest"),
            "a succeeding probe must not leave the `authored ingest` label: {differing:?}"
        );
        project_start_at(&repo.apg_root(), "foo")
            .expect_err("a stale main scan must refuse `apg project start`");
        assert!(repo.is_clean(), "the refusal must leave main untouched");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // task-4 AC (int): one command yields worktree + branch + branch DB off
    // the DEFAULT branch; in-context re-run no-ops and prints the path;
    // identity correct in worktree vs main.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_creates_worktree_branch_and_branch_db() {
        let repo = Repo::new("start-ac");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        // start seeds the branch from main's scan, so main must be scanned.
        seed_start_item(&repo, "foo");
        start_scan(&repo.root).unwrap();

        // Start claims the positional backlog item, so seed it.
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        assert_eq!(wt, repo.project_worktree_dir("foo").canonicalize().unwrap());
        assert!(wt.is_dir());

        // The branch exists, off the default branch (main), at main's
        // post-self-heal tip: start commits the `.gitattributes` merge-driver
        // binding on main before creating the branch.
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let branch = main_repo
            .find_branch("foo", git2::BranchType::Local)
            .unwrap();
        assert!(!branch.is_head());
        let branch_commit = branch.get().peel_to_commit().unwrap();
        assert_eq!(branch_commit.id().to_string(), repo.head_sha());

        // The worktree's HEAD is the project branch.
        let wt_repo = git2::Repository::open(&wt).unwrap();
        assert_eq!(wt_repo.head().unwrap().shorthand(), Some("foo"));

        // The branch DB exists after start (AC-1).
        assert!(wt.join("apg").join(specs::TRANS).join("db.lbug").exists());
        // ... and the worktree carries its own scratch dir beside the seeded .trans.
        assert!(
            wt.join(specs::LAYOUT).join(specs::SCRATCH).is_dir(),
            "expected start to create {}",
            wt.join(specs::LAYOUT).join(specs::SCRATCH).display()
        );

        // Identity correct in worktree vs main (R7).
        let id_wt = git::repo_identity(&wt.join(specs::LAYOUT)).unwrap();
        assert!(id_wt.is_worktree);
        assert_eq!(id_wt.branch.as_deref(), Some("foo"));
        assert_eq!(id_wt.default_branch.as_deref(), Some("main"));
        let id_main = git::repo_identity(&repo.apg_root()).unwrap();
        assert!(!id_main.is_worktree);
        assert_eq!(id_main.branch.as_deref(), Some("main"));

        // In-context re-run: no-op, prints the path, still Ok.
        let again = project_start_at(&wt.join(specs::LAYOUT), "foo").unwrap();
        assert_eq!(again, wt);

        // From the main checkout the same name is a hard collision.
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        assert!(format!("{err:#}").contains("already exists"), "{err:#}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_branches_off_the_repo_default_not_literal_main() {
        // The default branch is the main checkout's symbolic HEAD (fallback:
        // main). The project branch must sit exactly on it.
        let repo = Repo::new("start-default");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        // Rename the default to `trunk` (like a repo whose default is trunk).
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let mut branch = main_repo
            .find_branch("main", git2::BranchType::Local)
            .unwrap();
        branch.rename("trunk", true).unwrap();
        main_repo.set_head("refs/heads/trunk").unwrap();
        // start copies main's scan, so scan after the rename (the sha is
        // unchanged, but scan on the checkout's current HEAD).
        seed_start_item(&repo, "foo");
        start_scan(&repo.root).unwrap();

        let _wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        let branch = main_repo
            .find_branch("foo", git2::BranchType::Local)
            .unwrap();
        assert_eq!(
            branch.get().peel_to_commit().unwrap().id(),
            head.id(),
            "project branch must sit on the default branch tip"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // task-6 AC (unit): every refusal exits 1 naming the actual state and
    // one actionable fix command; run-from-worktree hard-fails.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_non_git_with_apg_init_suggestion() {
        let dir = std::env::temp_dir().join(format!("apg-start-nongit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("apg").join(specs::TRANS)).unwrap();
        let err = project_start_at(&dir.join("apg"), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("git repository"), "{msg}");
        assert!(msg.contains("apg init"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_unborn_head() {
        let root = std::env::temp_dir().join(format!("apg-start-unborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut opts = git2::RepositoryInitOptions::new();
        opts.initial_head("refs/heads/main");
        git2::Repository::init_opts(&root, &opts).unwrap();
        std::fs::create_dir_all(root.join("apg").join(specs::TRANS)).unwrap();
        let err = project_start_at(&root.join("apg"), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unborn HEAD"), "{msg}");
        assert!(msg.contains("commit an initial state"), "{msg}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_inside_a_worktree() {
        let repo = Repo::new("start-wt-escape");
        repo.start_project("foo");
        let wt_apg = repo.project_apg_root("foo");
        let err = project_start_at(&wt_apg, "bar").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("one project at a time"), "{msg}");
        assert!(msg.contains("main checkout"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_dirty_main() {
        let repo = Repo::new("start-dirty");
        repo.write("junk.txt", "untracked junk");
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("dirty"), "{msg}");
        assert!(msg.contains("git status"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_invalid_names_never_sanitized() {
        let repo = Repo::new("start-names");
        for bad in ["", "a/b", "bad name", "bad~name", "..", "HEAD", ".lock"] {
            let err = project_start_at(&repo.apg_root(), bad).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("refused") && (msg.contains("not a valid") || msg.contains("empty")),
                "name `{bad}` must refuse with a validity message: {msg}"
            );
        }
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_branch_without_worktree_collision() {
        let repo = Repo::new("start-collision-branch");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        main_repo.branch("foo", &head, false).unwrap();
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("no worktree hosts it"), "{msg}");
        assert!(msg.contains("git branch -D foo"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_branch_checked_out_in_main_checkout() {
        // Bootstrap-style: the branch is the main checkout's HEAD.
        let repo = Repo::new("start-collision-head");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        main_repo.branch("foo", &head, false).unwrap();
        main_repo.set_head("refs/heads/foo").unwrap();
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("checked out in the main checkout"), "{msg}");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_branch_checked_out_in_another_worktree() {
        let repo = Repo::new("start-collision-wt");
        repo.start_project("foo");
        // From the main checkout, starting `foo` again: checked out in the
        // project's worktree.
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("checked out in worktree"), "{msg}");
        assert!(
            msg.contains(
                repo.project_worktree_dir("foo")
                    .display()
                    .to_string()
                    .as_str()
            ),
            "{msg}"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_refuses_dir_that_is_not_a_worktree() {
        let repo = Repo::new("start-collision-dir");
        // A plain directory at the worktree location (no branch, no worktree).
        std::fs::create_dir_all(repo.project_worktree_dir("foo")).unwrap();
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a project worktree"), "{msg}");
        testutil::remove(&repo);
    }

    /// `apg project start <id>` requires the backlog item whose id is the
    /// project name: with no such item it refuses at the claim site (after the
    /// freshness gate and layout self-heals, before the worktree cut), naming
    /// the `apg/backlog/` queue and the `now` bucket, and creates no
    /// branch/worktree.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_requires_and_refuses_a_missing_backlog_item() {
        let repo = Repo::new("start-missing-item");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();

        // No item `foo` exists in the queue, so the claim refuses.
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("apg/backlog/"), "must name the queue: {msg}");
        assert!(msg.contains("`now`"), "must name the now bucket: {msg}");
        assert!(msg.contains("apg project start foo"), "{msg}");

        // The refusal is before the cut: no branch, no worktree.
        assert!(!repo.project_worktree_dir("foo").exists());
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "a missing backlog item must create no branch"
        );
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "a missing backlog item must create no worktree"
        );
        testutil::remove(&repo);
    }

    /// A `done` backlog item is terminal: `apg project start <done-id>` refuses
    /// at the claim site naming the item, terminal `done`, and the two paths
    /// (keep it finished or add a new item) — leaving the item `done` with its
    /// recorded reason and creating no branch, worktree or registry row.
    #[test]
    #[ignore = "e2e tier: real git/worktree/scan + spawned apg; run via cargo test-e2e"]
    fn start_refuses_a_done_item() {
        let (base, repo_dir, home) = durable_scratch("start-done", "finished", "now");

        // Complete the item through the CLI so it lands `done` with its reason
        // recorded (durable mode writes the tracked item without a commit), then
        // commit it so the main checkout is clean.
        let complete = warm_run(
            &repo_dir,
            &home,
            &["backlog", "complete", "finished", "--merged"],
        );
        assert!(
            complete.status.success(),
            "backlog complete: {}{}",
            String::from_utf8_lossy(&complete.stdout),
            String::from_utf8_lossy(&complete.stderr)
        );
        warm_commit_all(&repo_dir, "complete the item");

        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let item_path = repo_dir
            .join(specs::LAYOUT)
            .join("backlog")
            .join("finished.md");
        let before = std::fs::read_to_string(&item_path).unwrap();
        let item = apg::backlog::BacklogItem::parse(&item_path, &before).unwrap();
        assert_eq!(item.state, apg::backlog::BacklogState::Done);
        assert_eq!(item.reason, Some(apg::backlog::BacklogReason::Merged));

        let main_tip = git2::Repository::open(&repo_dir)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();

        // A done item is terminal: start refuses at the claim, naming the item,
        // terminal done and both paths.
        let start = warm_run(&repo_dir, &home, &["project", "start", "finished"]);
        assert!(!start.status.success(), "starting a done item is refused");
        let err = String::from_utf8_lossy(&start.stderr);
        assert!(err.contains("`finished`"), "refusal names the item: {err}");
        assert!(
            err.contains("`done` is terminal"),
            "refusal names terminal done: {err}"
        );
        assert!(
            err.contains("keep it finished") && err.contains("add a new item"),
            "refusal names the keep-finished and add-new paths: {err}"
        );

        // The item is still done with its reason, main is untouched, and no
        // project context was created.
        let after = std::fs::read_to_string(&item_path).unwrap();
        assert_eq!(
            after, before,
            "the refused start leaves the item byte-identical"
        );
        let unchanged = apg::backlog::BacklogItem::parse(&item_path, &after).unwrap();
        assert_eq!(unchanged.state, apg::backlog::BacklogState::Done);
        assert_eq!(unchanged.reason, Some(apg::backlog::BacklogReason::Merged));
        let repo = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().id(),
            main_tip,
            "a refused start makes no commit on the default branch"
        );
        assert!(
            repo.find_branch("finished", git2::BranchType::Local)
                .is_err(),
            "a refused start creates no project branch"
        );
        let wt = repo_dir
            .join(specs::LAYOUT)
            .join(".worktrees")
            .join("finished");
        assert!(
            !wt.exists(),
            "a refused start creates no worktree: {}",
            wt.display()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_self_heals_missing_worktrees_gitignore_entry() {
        // Case A — both apg layout entries dropped (or the repo cloned before
        // they existed): start must scaffold them + commit the scaffold (the
        // main checkout stays clean), then proceed.
        let repo = Repo::new("start-selfheal");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.write(".gitignore", "apg/.trans/\n");
        repo.commit_all("drop worktrees ignore");
        // start seeds from main's scan, so main needs a fresh scan.
        seed_start_item(&repo, "foo");
        start_scan(&repo.root).unwrap();
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        assert!(wt.is_dir());
        // The entries are back in the main checkout's .gitignore — committed,
        // so the main checkout is clean again (a later start would refuse a
        // dirty main).
        let ignore = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap();
        assert!(ignore.contains("apg/.worktrees/"), "{ignore}");
        assert!(ignore.contains("apg/.scratch/"), "{ignore}");
        assert!(repo.is_clean(), "self-heal must commit the scaffold");
        // The worktree (checked out from the scaffolded HEAD) carries them too,
        // plus its own scratch dir.
        let wt_ignore = std::fs::read_to_string(wt.join(".gitignore")).unwrap();
        assert!(wt_ignore.contains("apg/.worktrees/"), "{wt_ignore}");
        assert!(wt_ignore.contains("apg/.scratch/"), "{wt_ignore}");
        assert!(wt.join(specs::LAYOUT).join(specs::SCRATCH).is_dir());
        testutil::remove(&repo);

        // Case B — only the scratch entry dropped while `apg/.worktrees/`
        // stays: the dir-only entry (`apg/.scratch/`) matches the probe path
        // only because that dir exists, so start re-heals it — and commits the
        // scaffold ONCE, not once per missing entry.
        let repo2 = Repo::new("start-selfheal-scratch");
        repo2.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo2.write(".gitignore", "apg/.trans/\napg/.worktrees/\n");
        repo2.commit_all("drop scratch ignore");
        seed_start_item(&repo2, "foo");
        start_scan(&repo2.root).unwrap();
        let before = testutil::commit_count(&repo2.root);
        let wt2 = project_start_at(&repo2.apg_root(), "foo").unwrap();
        assert!(wt2.is_dir());
        let ignore2 = std::fs::read_to_string(repo2.root.join(".gitignore")).unwrap();
        assert!(ignore2.contains("apg/.scratch/"), "{ignore2}");
        assert_eq!(
            testutil::commit_count(&repo2.root),
            before + 3,
            "self-heal must commit the .gitignore scaffold, the .gitattributes merge-driver binding, and the backlog layout scaffold"
        );
        assert!(repo2.is_clean(), "self-heal must commit the scaffold");
        assert!(wt2.join(specs::LAYOUT).join(specs::SCRATCH).is_dir());
        let wt2_ignore = std::fs::read_to_string(wt2.join(".gitignore")).unwrap();
        assert!(wt2_ignore.contains("apg/.scratch/"), "{wt2_ignore}");
        testutil::remove(&repo2);
    }

    /// A gitignored directory is never cloned, so a fresh clone carries the
    /// committed `apg/.scratch/` entry but no directory — start heals the dir
    /// before probing, so all three states converge.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_proceeds_when_the_scratch_dir_is_absent() {
        // Case A — fresh-clone shape: the committed `apg/.scratch/` entry is
        // present, the directory is not. start heals the dir if needed, the
        // committed entry satisfies the probe, and no scaffold commit lands.
        let repo = Repo::new("start-scratch-clone");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let main_scratch = repo.root.join(specs::LAYOUT).join(specs::SCRATCH);
        std::fs::remove_dir_all(&main_scratch).unwrap();
        // start seeds from main's scan, so main needs a fresh scan.
        seed_start_item(&repo, "foo");
        start_scan(&repo.root).unwrap();
        let before = testutil::commit_count(&repo.root);
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        assert!(wt.is_dir());
        assert!(
            wt.join(specs::LAYOUT).join(specs::SCRATCH).is_dir(),
            "expected start to provision the worktree scratch dir"
        );
        assert_eq!(
            testutil::commit_count(&repo.root),
            before + 2,
            "the entry was already committed — start commits the .gitattributes merge-driver binding and the backlog layout scaffold"
        );
        assert!(
            repo.is_clean(),
            "healing the (ignored) dir must leave the main checkout clean"
        );
        let ignore = std::fs::read_to_string(repo.root.join(".gitignore")).unwrap();
        assert!(ignore.contains("apg/.scratch/"), "{ignore}");
        assert!(
            main_scratch.is_dir(),
            "start must heal the main scratch dir"
        );
        testutil::remove(&repo);

        // Case B — neither state: entry and dir both absent, so the scaffold
        // writes the entries and commits the scaffold ONCE, then start proceeds.
        let repo2 = Repo::new("start-scratch-missing");
        repo2.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo2.write(".gitignore", "apg/.trans/\napg/.worktrees/\n");
        std::fs::remove_dir_all(repo2.root.join(specs::LAYOUT).join(specs::SCRATCH)).unwrap();
        repo2.commit_all("drop scratch ignore");
        seed_start_item(&repo2, "foo");
        start_scan(&repo2.root).unwrap();
        let before2 = testutil::commit_count(&repo2.root);
        let wt2 = project_start_at(&repo2.apg_root(), "foo").unwrap();
        assert!(wt2.is_dir());
        let ignore2 = std::fs::read_to_string(repo2.root.join(".gitignore")).unwrap();
        assert!(ignore2.contains("apg/.scratch/"), "{ignore2}");
        assert_eq!(
            testutil::commit_count(&repo2.root),
            before2 + 3,
            "the scaffold must commit the .gitignore scaffold, the .gitattributes merge-driver binding, and the backlog layout scaffold"
        );
        assert!(
            repo2.is_clean(),
            "the scaffold commit must clean the main checkout"
        );
        assert!(
            wt2.join(specs::LAYOUT).join(specs::SCRATCH).is_dir(),
            "expected start to provision the worktree scratch dir"
        );
        testutil::remove(&repo2);
    }

    // ------------------------------------------------------------------
    // R10 version gate on start (task-3/task-5): blocks — never warns —
    // on missing version and on major/minor mismatch in either direction,
    // with upgrade guidance; a patch diff proceeds.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_blocks_unversioned_layout_with_init_guidance() {
        let repo = Repo::new("start-gate-unversioned");
        set_layout_version(&repo, None);
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        for needle in [
            "no layout version",
            "apg init",
            "re-run `apg project start foo`",
            "apg-upgrade.md",
        ] {
            assert!(msg.contains(needle), "{msg}");
        }
        // Nothing was created.
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_blocks_older_layout_with_upgrade_guidance() {
        let repo = Repo::new("start-gate-older");
        set_layout_version(&repo, Some(&older_minor_version()));
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("predates"), "{msg}");
        assert!(msg.contains("apg upgrade"), "{msg}");
        assert!(msg.contains("apg-upgrade.md"), "{msg}");
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_blocks_newer_layout_with_upgrade_guidance() {
        let repo = Repo::new("start-gate-newer");
        set_layout_version(&repo, Some(&newer_minor_version()));
        let err = project_start_at(&repo.apg_root(), "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("NEWER apg"), "{msg}");
        assert!(msg.contains("upgrade apg"), "{msg}");
        assert!(msg.contains("matching the layout's major.minor"), "{msg}");
        assert!(msg.contains("apg-upgrade.md"), "{msg}");
        assert!(!repo.project_worktree_dir("foo").exists());
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn start_proceeds_on_patch_diff_layout() {
        let repo = Repo::new("start-gate-patch");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        set_layout_version(&repo, Some(&patch_shifted_version()));
        seed_start_item(&repo, "foo");
        start_scan(&repo.root).unwrap();
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        assert!(wt.is_dir(), "same major.minor must proceed");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_round_trip_start_mutate_verify_merge_rebuild() {
        // Fold every scan (main pre-scan + the realize scan + the merge
        // rebuild) into ONE CWD_LOCK hold. Each scan would otherwise
        // re-queue on the process-wide lock behind every other scanning e2e
        // test, and that re-queueing — not the scan itself — is what pushed
        // this test past libtest's 60s warning.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-e2e");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // Main must carry a fresh scan: start seeds the branch from it.
        seed_start_item(&repo, "foo");
        start_scan_locked(&repo.root).unwrap();

        // start -> worktree + branch + branch DB (payload has only Store).
        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // mutate: author the durable spec in ONE per-invocation write — with
        // `--durable` the invocation returns only after the write's durable
        // step completes: the live session applies the change to its held
        // database at once, then writes the node file, makes exactly one
        // commit and refreshes the Scan row (a bare `apg node add` applies to
        // the held database and defers node-file serialisation + commit)
        // — and author the transient plan directly (`.trans` never commits).
        // This pins that a completed write leaves the branch settled for a
        // legitimate merge, with no save step and nothing pending behind.
        let home = repo.root.join("home");
        let commits_before = testutil::commit_count(&wt);
        let add = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "timer",
            "--body",
            "A workitem can be started",
            "--property",
            "id=R1",
            "--durable",
        ])
        .cwd(&wt)
        .env("HOME", home.to_str().unwrap())
        .output();
        assert!(
            add.status.success(),
            "node add: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        // Under --durable the write is WHOLE on return: its node file is on
        // disk and exactly one commit landed — the durable step completed
        // before the invocation replied.
        assert!(
            layers::node_file_path(&wt_apg, layers::Layer::Global, "constraint", "timer").exists(),
            "the write invocation must land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            commits_before + 1,
            "the write invocation must land exactly one commit"
        );

        write_plan(&wt_apg, "foo", &plan_records(true)).unwrap();
        // The write invocation's commit holds the spec node file; the plan
        // mutation committed nothing (R8 — .trans never commits).
        let wt_repo = git2::Repository::open(&wt).unwrap();
        let foo_tip = wt_repo.head().unwrap().peel_to_commit().unwrap();
        assert!(
            foo_tip
                .tree()
                .unwrap()
                .get_path(Path::new("apg/layers/global/constraint/timer.json"))
                .is_ok(),
            "spec node file must be committed on the project branch"
        );
        assert!(
            foo_tip
                .tree()
                .unwrap()
                .get_path(Path::new("apg/.trans/plan"))
                .is_err(),
            "the plan store must never be committed (.trans is transient)"
        );

        // verify rejects: unrealized planned node (dangling — no code at its
        // FQN yet) AND unresolved feedback, in one refusal listing both.
        let err = plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Widget"), "unrealized planned node: {msg}");
        assert!(msg.contains("unresolved review feedback"), "{msg}");

        // resolve the feedback (writer action + reviewer resolve, via the
        // funnel on the transient plan).
        let mut recs = plan_records(false);
        recs.push(Record::Feedback {
            fqn: "foo/feedback-1".into(),
            body: "unresolved".into(),
            status: "resolved".into(),
            disposition: "fixed".into(),
        });
        recs.push(Record::Reviews {
            from: "foo/feedback-1".into(),
            to: "foo/plan.phase-01.task-1".into(),
        });
        write_plan(&wt_apg, "foo", &recs).unwrap();

        // realize the planned node: the implementer's code lands on the
        // branch (payload gains Widget), is committed, and the branch DB is
        // rebuilt with a scan.
        let payload = testutil::code_payload(MOD, FILE, &["Store", "Widget"]);
        std::fs::write(wt.join("code/seed.scan.jsonl"), payload).unwrap();
        wt_commit(&wt, &["code/seed.scan.jsonl"], "implement Widget");
        start_scan_locked(&wt).unwrap();
        let wt_head = git2::Repository::open(&wt).unwrap();
        let foo_commit = wt_head.head().unwrap().peel_to_commit().unwrap();
        let foo_tip = foo_commit.id();
        let foo_tree = foo_commit.tree_id();

        // verify passes: planned node realized, all feedback resolved.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // Merge from the main checkout: verify gate -> one squashed commit on
        // main (single parent = main's pre-merge tip, tree = the branch tree)
        // -> main rebuild (the rebuild is a plain unguarded scan on main).
        let pre_merge = repo.head_sha();
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();

        // The default branch advanced by exactly one squashed commit: a new
        // commit (never the branch tip) with a single parent — main's pre-merge
        // tip — carrying the merged (branch) tree.
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_merge,
            "main must advance one commit beyond its pre-merge tip"
        );
        assert_ne!(
            main_tip.id(),
            foo_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_merge,
            "the single parent must be main's pre-merge tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(foo_tree).unwrap(),
            "foo",
        );
        // The main checkout carries the merged content (the spec node file).
        assert!(
            repo.root
                .join("apg/layers/global/constraint/timer.json")
                .exists()
        );
        assert!(repo.is_clean(), "merged main must be clean");

        // Main rebuild: the main DB has the code (Store + Widget) and the
        // merged spec; the transient plan did not cross the merge.
        let main_apg = repo.apg_root();
        // Read-only: the merge's post-rebuild validation span leaves a live
        // main session holding main's db.lbug read-write (read-only opens
        // take no lock).
        let db = artifacts::ArtifactDb::open_read_only(&main_apg).unwrap();
        assert!(db.has_node("global.constraint.timer"));
        assert!(db.has_node(format!("{MOD_FQN}.Store").as_str()));
        assert!(db.has_node(format!("{MOD_FQN}.Widget").as_str()));
        assert!(
            !db.has_node("foo/plan.phase-01"),
            "transient plans never reach main"
        );
        drop(db);
        // The main DB is fresh (scan_meta re-anchored by the rebuild scan).
        assert!(!git::is_stale(&main_apg));
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-5 task-4 (e2e): the FULL dogfood round trip — suite-tool
    // lookups and mutations with cwd inside the worktree (SPEC §6: walk-up
    // discovery finds the worktree's own apg/ + branch DB, even though the
    // worktree lives INSIDE the main checkout's apg/), verify, merge, main
    // rebuilds unguarded. The main checkout's apg/ is untouched by every
    // in-worktree operation.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn full_dogfood_round_trip_suite_tool_ops_inside_the_worktree() {
        // Fold the scans (main pre-scan, merge rebuild) into ONE CWD_LOCK
        // hold. Each scan would otherwise
        // re-queue on the process-wide lock behind every other scanning e2e
        // test, and that re-queueing — not the scan itself — is what pushed
        // this test past libtest's 60s warning.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        // A main checkout whose scanned code carries the structs the solution
        // tier's implemented-by edges claim (resolves -> real), plus one
        // function so the branch-DB lookups assert the
        // module/struct/function triple from the scanned payload.
        let repo = Repo::new("dogfood-full-e2e");
        let mut payload = testutil::code_payload(
            MOD,
            FILE,
            &[
                "Store",
                "ProjectStart",
                "MutationGuard",
                "LayersSerializer",
                "PlanBridge",
                "InitVersionGate",
            ],
        );
        payload.push_str(&testutil::function_line("n7", MOD, "Lookup", FILE));
        repo.write("code/seed.scan.jsonl", &payload);
        repo.commit_all("seed code");

        // A main-checkout scan first: the "untouched" assertions compare
        // against a real main DB (its database rows must not move during
        // in-worktree operation).
        seed_start_item(&repo, "round-trip");
        start_scan_locked(&repo.root).unwrap();
        let main_apg = repo.apg_root();
        // Close the live session the scan started under session.lock before
        // opening the database exclusively in-process.
        let _guard = apg::session::RebuildGuard::acquire(&main_apg).unwrap();
        let main_db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        assert!(main_db.has_node(format!("{MOD_FQN}.Store").as_str()));
        assert!(main_db.has_node(format!("{MOD_FQN}.Lookup").as_str()));
        drop(main_db);
        drop(_guard);
        let main_db_bytes = std::fs::read(main_apg.join(specs::TRANS).join("db.lbug")).unwrap();
        let main_rows = graph_records(&repo.root);

        // 1. start from main: one command yields worktree + branch + branch
        // DB. The worktree lives INSIDE main's apg/ (at
        // <main>/apg/.worktrees/round-trip), so walk-up discovery has a real
        // choice to make — the worktree's own apg/ vs main's apg/ above it.
        let wt = project_start_at(&repo.apg_root(), "round-trip").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        assert!(wt.is_dir());
        assert!(wt_apg.join(specs::TRANS).join("db.lbug").exists());
        // Start's merge-driver self-heal commits `.gitattributes` on main, so
        // the baseline for "in-worktree operations never move main" is the
        // post-start tip.
        let main_tip = repo.head_sha();
        let id_wt = git::repo_identity(&wt_apg).unwrap();
        assert!(id_wt.is_worktree);
        assert_eq!(id_wt.branch.as_deref(), Some("round-trip"));
        let id_main = git::repo_identity(&main_apg).unwrap();
        assert!(!id_main.is_worktree);
        assert_eq!(id_main.branch.as_deref(), Some("main"));

        // 2. operate in-worktree: the suite tools shell out to `apg` with cwd
        // inside the worktree, and the binary resolves the layout root by
        // walking up from current_dir. Simulated here by passing a deep
        // in-worktree cwd to the same walk-up (tests never mutate the
        // process-global cwd outside the scan lock).
        let deep_cwd = wt.join("code").join("deep");
        std::fs::create_dir_all(&deep_cwd).unwrap();
        let resolved = specs::find_apg_root(&deep_cwd)
            .expect("walk-up from an in-worktree cwd must find a layout root");
        assert_eq!(
            resolved, wt_apg,
            "walk-up must find the worktree's OWN apg/, not the main checkout's (its parent)"
        );
        assert_ne!(resolved, main_apg);
        // Negative control: from a cwd deep inside MAIN, the same walk-up
        // finds main's apg/ — the discovery is checkout-local, not global.
        let main_deep = repo.root.join("code").join("deep");
        std::fs::create_dir_all(&main_deep).unwrap();
        assert_eq!(specs::find_apg_root(&main_deep), Some(main_apg.clone()));

        // 2a. lookups — the `apg query`-equivalent: open the branch DB found
        // by walk-up and query it; the module/struct/function triple from the
        // scanned payload is there, and no authored tiers yet (the branch DB
        // is the fresh start-scan).
        // Close the worktree's live session under session.lock before the
        // exclusive in-process open.
        let _guard = apg::session::RebuildGuard::acquire(&resolved).unwrap();
        let db = artifacts::ArtifactDb::open(&resolved).unwrap();
        assert!(db.has_node(MOD_FQN), "module from the scanned payload");
        assert!(
            db.has_node(format!("{MOD_FQN}.Store").as_str()),
            "struct from the scanned payload"
        );
        assert!(
            db.has_node(format!("{MOD_FQN}.Lookup").as_str()),
            "function from the scanned payload"
        );
        assert!(!db.has_node("requirements.requirement.r1"));
        let count = |q: &str| -> i64 {
            db.q(q)
                .unwrap()
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .parse()
                .unwrap_or(0)
        };
        assert_eq!(count("MATCH (n:Function) RETURN count(*)"), 1);
        drop(db);
        drop(_guard);

        // 2b. mutations — the `apg node add`-equivalent (the exact node_cmd
        // shape through layers::write_project) against the walk-up root:
        // membership guard -> validate -> atomic write -> auto-commit -> DB
        // re-merge, and a fresh query sees the new node. The note lives in the
        // implementation layer (`global.constraint.note-implementation-only`)
        // and names exactly one scanned CODE FQN via `details`
        // (`global.constraint.note-details-shape`) — a code endpoint has no
        // node file, so only the note's out-half exists.
        let mut dogfood_note = nf(
            "implementation",
            "note",
            "dogfood-log",
            "The task-4 dogfood node: authored through the apg node add-equivalent surface with cwd inside the worktree.",
            &[("kind", "background")],
        );
        dogfood_note
            .out
            .push(out_e("details", "go.fixture.mod.Store"));
        layers::write_project(&resolved, &[dogfood_note], &[]).unwrap();
        let node_file = wt_apg
            .join(layers::LAYERS_DIR)
            .join("implementation")
            .join("note")
            .join("dogfood-log.json");
        assert!(node_file.exists(), "{} must exist", node_file.display());
        let _guard = apg::session::RebuildGuard::acquire(&resolved).unwrap();
        let db = artifacts::ArtifactDb::open(&resolved).unwrap();
        assert!(
            db.has_node("implementation.note.dogfood-log"),
            "the mutation's DB re-merge must make the new node visible to a fresh query"
        );
        drop(db);
        drop(_guard);
        // The node file auto-committed on the project branch (R8).
        let wt_repo = git2::Repository::open(&wt).unwrap();
        assert!(
            wt_repo
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .tree()
                .unwrap()
                .get_path(Path::new("apg/layers/implementation/note/dogfood-log.json"))
                .is_ok(),
            "the node file must be committed on the project branch"
        );

        // 2c. author the re-materialized dogfood tiers (task-1 builder reused)
        // + the transient plan (task-1 builder, project name parametrized).
        // The phase-2 write gate: the tier union needs its predecessors current
        // over the node files the 2b implementation note committed.
        testutil::issue_plan_stamps(&resolved, "round-trip").unwrap();
        layers::write_project(&resolved, &apg_projects_tier_nodes(), &[]).unwrap();
        let tip_before_plan = wt_repo.head().unwrap().peel_to_commit().unwrap().id();
        write_plan(
            &resolved,
            "round-trip",
            &apg_projects_plan_records("round-trip"),
        )
        .unwrap();
        // The plan mutation commits nothing (.trans is transient — R8): the
        // branch tip is unchanged and the plan store never enters a commit.
        assert!(
            specs::plan_store_dir(&resolved)
                .join("phase-1.jsonl")
                .exists(),
            "the plan store lands under .trans"
        );
        let wt_tip = wt_repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            wt_tip.id(),
            tip_before_plan,
            "plan mutations never commit on the project branch"
        );
        assert!(
            wt_tip
                .tree()
                .unwrap()
                .get_path(Path::new("apg/.trans/plan"))
                .is_err(),
            "the plan store must never be committed"
        );

        // 2d. the MAIN checkout's apg/ is untouched by all of it: its db.lbug
        // is byte-identical, its database rows are unchanged, no apg/layers
        // was created there, and main's branch never moved.
        assert_eq!(
            std::fs::read(main_apg.join(specs::TRANS).join("db.lbug")).unwrap(),
            main_db_bytes,
            "main's db.lbug must be unchanged by the in-worktree operations"
        );
        assert_eq!(
            graph_records(&repo.root),
            main_rows,
            "main's database rows must be unchanged by the in-worktree operations"
        );
        assert!(
            !main_apg.join("layers").exists(),
            "no apg/layers may be created under the main checkout"
        );
        assert_eq!(repo.head_sha(), main_tip, "main's branch must not move");

        // 3. the branch DB already holds code + tiers + plan together: the
        // copied main scan supplied the code, and the step 2b/2c mutations
        // merged the durable tiers and the transient plan into the live DB
        // (`write_project`'s `ingest_tree` and `write_jsonl_and_reingest`'s
        // `merge_records`). Asserting here — without a redundant full
        // worktree rebuild — is the speedup; the merge rebuild below still
        // exercises a full scan of code + tiers.
        let _guard = apg::session::RebuildGuard::acquire(&wt_apg).unwrap();
        let db = artifacts::ArtifactDb::open(&wt_apg).unwrap();
        for f in expected_tier_fqns() {
            assert!(db.has_node(&f), "branch DB must hold tier node `{f}`");
        }
        assert!(db.has_node("implementation.note.dogfood-log"));
        for f in [
            "round-trip/plan.phase-01",
            "round-trip/plan.phase-01.task-1",
            "round-trip/plan.phase-01.task-5",
        ] {
            assert!(
                db.has_node(f),
                "branch DB must hold transient plan node `{f}`"
            );
        }
        // The spine is real in the branch DB: 20 driven-by edges, the
        // Component→Service realises hop, the 5 implemented-by claims onto
        // scanned structs, the User→Requirement requires tree, and the four
        // implementation-layer notes each detailing one scanned struct.
        let count = |q: &str| -> i64 {
            db.q(q)
                .unwrap()
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .parse()
                .unwrap_or(0)
        };
        assert_eq!(
            count("MATCH (:Service)-[:DrivenBy]->(:Requirement) RETURN count(*)"),
            20
        );
        assert_eq!(
            count("MATCH (:Component)-[:Realises]->(:Service) RETURN count(*)"),
            5
        );
        assert_eq!(
            count("MATCH (:Component)-[:SpecImplementedBy]->(:Struct) RETURN count(*)"),
            5
        );
        assert_eq!(
            count("MATCH (:User)-[:Requires]->(:Requirement) RETURN count(*)"),
            20
        );
        assert_eq!(
            count("MATCH (:Note)-[:Details]->(:Struct) RETURN count(*)"),
            4
        );
        drop(db);
        drop(_guard);
        assert_eq!(
            std::fs::read(main_apg.join(specs::TRANS).join("db.lbug")).unwrap(),
            main_db_bytes,
            "in-worktree operations must not touch main's DB"
        );

        // 4. verify: the coherence gate passes green — no planned nodes, no
        // feedback, and derived solution coverage holds.
        testutil::issue_plan_stamps(&wt_apg, "round-trip").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "round-trip").unwrap();

        // 5. merge from the main checkout: verify gate -> one squashed commit
        // on main (single parent = main's pre-merge tip, tree = the branch
        // tree) -> main rebuilds unguarded (a plain scan of the main
        // checkout).
        let pre_merge = repo.head_sha();
        project_merge_at(&repo.apg_root(), "round-trip", Some(&start_scan_locked)).unwrap();

        // The default branch advanced by exactly one squashed commit — a new
        // commit (never the branch tip) with a single parent (main's pre-merge
        // tip) carrying the merged (branch) tree; the merged main checkout
        // carries the node files (the tiers + the dogfood node).
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let landed = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            landed.id().to_string(),
            pre_merge,
            "main must advance one commit beyond its pre-merge tip"
        );
        assert_ne!(
            landed.id(),
            wt_tip.id(),
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            landed.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            landed.parent(0).unwrap().id().to_string(),
            pre_merge,
            "the single parent must be main's pre-merge tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &landed.tree().unwrap(),
            &main_repo.find_tree(wt_tip.tree_id()).unwrap(),
            "round-trip",
        );
        assert!(
            repo.root
                .join("apg/layers/solution/container/project-commands.json")
                .exists(),
            "the merged main checkout carries the tier node files"
        );
        assert!(
            repo.root
                .join("apg/layers/implementation/note/dogfood-log.json")
                .exists(),
            "the merged main checkout carries the dogfood node"
        );
        assert!(repo.is_clean(), "merged main must be clean");

        // Main rebuild: the main DB has the code + the merged tiers, does NOT
        // hold the transient plan, and its scan_meta is fresh (not stale).
        // Close the live main session the merge left holding the DB under
        // session.lock before the exclusive in-process open.
        let _guard = apg::session::RebuildGuard::acquire(&main_apg).unwrap();
        let db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        for f in [
            "requirements.requirement.r1",
            "requirements.requirement.r20",
            "implementation.note.dogfood-log",
            "domain.group.change-sets",
            "solution.system.apg-cli",
            "solution.container.project-commands",
            format!("{MOD_FQN}.Store").as_str(),
            format!("{MOD_FQN}.Lookup").as_str(),
            format!("{MOD_FQN}.ProjectStart").as_str(),
        ] {
            assert!(db.has_node(f), "main DB must hold `{f}` after the rebuild");
        }
        assert!(
            !db.has_node("round-trip/plan.phase-01"),
            "transient plans never reach main"
        );
        drop(db);
        drop(_guard);
        assert!(!git::is_stale(&main_apg), "main's scan_meta must be fresh");
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-3 task-5 (e2e): the whole-model gate now runs as the stamp gate. The
    // cardinality gap seeded below is still the subject, but verify reaches it
    // only through its `lint:<tier>`/`review:<tier>` evidence: the base is
    // `testutil::valid_model()` and the seeded violation is the ONE difference —
    // `refund`'s only Service `driven-by` half-pair is dropped (both halves), so
    // the Requirement is driven by no Service. With no stamp issued the merge
    // refuses naming the missing `lint:domain` evidence; after every required
    // stamp is issued and the domain tier is then reworded, the same merge
    // refuses naming the now-stale domain-tier evidence (`lint:domain` and
    // `review:domain`, plus the cumulative tiers and plan names that fold the
    // domain layer). No live `apg spec lint` run is involved, so the seeded
    // violation text never appears in either refusal.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_refuses_a_seeded_spec_lint_violation() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-lint-refusal");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "spec-lint");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "spec-lint").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // The cardinality-valid base model, committed and projected through the
        // real durable-write funnel (its own seam issues the tier predecessors
        // over this fixture's `spec-lint` row).
        testutil::seed_valid_model(&wt_apg, "spec-lint");

        // The one seeded whole-model violation: drop `refund`'s only Service
        // `driven-by` half-pair (out half on the Service, matching in half on
        // the Requirement), so the Requirement is driven by no Service. Written
        // through the same funnel, so the branch commits and its graph is
        // projected fresh — the rest of the model is byte-identical to the
        // valid base.
        let mut changed: Vec<NodeFile> = Vec::new();
        for mut node in testutil::valid_model() {
            let before = node.clone();
            if node.node_type == "service" {
                node.out.retain(|e| {
                    !(e.kind == "driven-by" && e.target == "requirements.requirement.refund")
                });
            }
            if node.layer == "requirements"
                && node.node_type == "requirement"
                && node.name == "refund"
            {
                node.in_edges.retain(|e| {
                    !(e.kind == "driven-by" && e.source == "domain.service.place-order")
                });
            }
            if node != before {
                changed.push(node);
            }
        }
        assert_eq!(
            changed.len(),
            2,
            "the seeded violation must touch exactly the driven-by half-pair"
        );
        // The seed's seam issued its tier predecessors over the base model, so
        // the seeded write re-issues them over the content on disk (a tier sha
        // covers the content it reviews).
        testutil::issue_plan_stamps(&wt_apg, "spec-lint").unwrap();
        layers::write_project(&wt_apg, &changed, &[]).unwrap();

        // A minimal plan whose single phase carries an issued
        // implementation-phase review stamp, so the stamp stage is the first
        // blocker.
        write_plan(
            &wt_apg,
            "spec-lint",
            &[Record::PlanPhase {
                fqn: "spec-lint/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "the seeded model".into(),
                status: "pending".into(),
                completion: None,
            }],
        )
        .unwrap();

        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        let item_path = repo.apg_root().join("backlog").join("spec-lint.md");
        let item_state = || {
            apg::backlog::BacklogItem::parse(
                &item_path,
                &std::fs::read_to_string(&item_path).unwrap(),
            )
            .unwrap()
            .state
        };
        assert_eq!(
            item_state(),
            apg::backlog::BacklogState::Doing,
            "project start claims the linked item into `doing`"
        );

        // (1) No CURRENT stamp covers the seeded model: the fixture's seam
        // issued the tier set over the base model and the seeded-violation write
        // staled it, while the plan-boundary names (required once the phase
        // exists) were never recorded — so the merge refuses at the verify
        // gate's stamp arm, naming `lint:domain` among the missing-or-stale
        // evidence. The seeded whole-model gap is never reported — there is no
        // live spec-lint run.
        let err =
            project_merge_at(&repo.apg_root(), "spec-lint", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert_eq!(
            msg.matches("required stamp evidence is incomplete").count(),
            1,
            "one refusal header: {msg}"
        );
        assert!(msg.contains("missing: "), "{msg}");
        assert!(
            msg.contains("lint:domain"),
            "the refusal names the domain-tier evidence: {msg}"
        );
        assert!(
            !msg.contains("apg spec lint") && !msg.contains("is `driven-by` no Service"),
            "the refusal is the stamp gate, not a live spec-lint run: {msg}"
        );

        // (2) Every required stamp is issued over the seeded model (the gate's
        // own derivation: the plan store plus the global-layer delta).
        testutil::issue_plan_stamps(&wt_apg, "spec-lint").unwrap();

        // (3) A model edit after stamping: reword the seeded domain Service, so
        // the domain tier's content sha moves under the stamps just issued.
        let mut edited = changed
            .iter()
            .find(|n| n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            .cloned()
            .expect("the seeding loop must have touched the domain service");
        edited.body = "Place an order, reworded after the stamps were issued.".to_string();
        layers::write_project(&wt_apg, &[edited], &[]).unwrap();

        // (4) The same merge now refuses on the stale domain evidence: a model
        // edit after stamping is reached only through the tier evidence that
        // folds it — `lint:domain` and `review:domain`, plus the cumulative
        // solution tier and plan names that fold the domain layer too.
        let err =
            project_merge_at(&repo.apg_root(), "spec-lint", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert_eq!(
            msg.matches("required stamp evidence is incomplete").count(),
            1,
            "one refusal header: {msg}"
        );
        assert!(
            msg.contains("stale (the content changed since the stamp was issued): lint:domain"),
            "the refusal opens its stale list with the domain-tier evidence: {msg}"
        );
        assert!(
            msg.contains("review:domain"),
            "the review half of the domain-tier evidence is stale too: {msg}"
        );
        assert!(
            !msg.contains("missing: "),
            "every required stamp is present after the issuance: {msg}"
        );
        assert!(
            !msg.contains("apg spec lint") && !msg.contains("is `driven-by` no Service"),
            "the refusal is the stamp gate, not a live spec-lint run: {msg}"
        );

        // (5) Neither refusal moved the default branch or landed the item.
        assert_eq!(
            main_repo.head().unwrap().peel_to_commit().unwrap().id(),
            main_tip_before,
            "a stamp-gate refusal must not move the default branch"
        );
        assert_eq!(
            item_state(),
            apg::backlog::BacklogState::Doing,
            "a stamp-gate refusal must leave the linked item in `doing`"
        );

        // The project stays retryable: worktree, registration and branch intact.
        assert!(wt.is_dir(), "the refusal leaves the worktree in place");
        assert!(main_repo.find_worktree("spec-lint").is_ok());
        assert!(
            main_repo
                .find_branch("spec-lint", git2::BranchType::Local)
                .is_ok()
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-3 task-5 (e2e): the refusal's dedupe/order contract, now over the
    // stamp gate's name list. The seeded whole-model gaps remain the subject
    // (and stay unreported by any live lint), but the ONE refusal is the stamp
    // gate's: with no stamp issued, its `missing:` list names every required
    // name exactly once, in the gate's deterministic sorted order, under one
    // header and one `apg plan stamp <project> <name>` hint. The expected name set is
    // the gate's own derivation — `required_stamp_names` over the plan store
    // plus `global_delta_touched` — never a restated list. Dedupe is by
    // construction: `required_stamp_names` is a `BTreeMap` and `gate_refusal`
    // pushes each name into at most one of its two lists.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_refusal_names_each_violation_once() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-lint-names-once");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "lint-once");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "lint-once").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // The cardinality-valid base model, committed and projected through the
        // real durable-write funnel (its own seam issues the tier predecessors
        // over this fixture's `lint-once` row).
        testutil::seed_valid_model(&wt_apg, "lint-once");

        // Four seeded whole-model gaps, each written through the same funnel so
        // the branch commits and its graph is projected fresh — the rest of the
        // model stays byte-identical to the valid base:
        //   1. `refund` loses both `driven-by` halves → the Requirement is
        //      driven by no Service;
        //   2. the Role's `applies-to` narrows to `container` while the
        //      Component still carries it → applies-to mismatch;
        //   3. `buyer` loses both `calls` halves → the Actor calls no Service,
        //      so the Person representing it uses a Component whose realised
        //      Service that Actor no longer reaches;
        //   4. `commerce` loses both `contains order-api` halves → the System
        //      contains no Container.
        let mut changed: Vec<NodeFile> = Vec::new();
        for mut node in testutil::valid_model() {
            let before = node.clone();
            match (
                node.layer.as_str(),
                node.node_type.as_str(),
                node.name.as_str(),
            ) {
                ("requirements", "requirement", "refund") => node.in_edges.retain(|e| {
                    !(e.kind == "driven-by" && e.source == "domain.service.place-order")
                }),
                ("domain", "service", "place-order") => {
                    node.out.retain(|e| {
                        !(e.kind == "driven-by" && e.target == "requirements.requirement.refund")
                    });
                    node.in_edges
                        .retain(|e| !(e.kind == "calls" && e.source == "domain.actor.buyer"));
                }
                ("domain", "actor", "buyer") => node.out.retain(|e| e.kind != "calls"),
                ("solution", "system", "commerce") => node.out.retain(|e| {
                    !(e.kind == "contains" && e.target == "solution.container.order-api")
                }),
                ("solution", "container", "order-api") => node
                    .in_edges
                    .retain(|e| !(e.kind == "contains" && e.source == "solution.system.commerce")),
                ("solution", "role", "application-service") => {
                    node.properties
                        .insert("applies-to".to_string(), "container".to_string());
                }
                _ => {}
            }
            if node != before {
                changed.push(node);
            }
        }
        assert_eq!(
            changed.len(),
            6,
            "the seeds must touch exactly the six endpoint files of the four gaps"
        );
        // The seed's seam issued the tier predecessors over the base model, so
        // the seeded write re-issues them over the content on disk.
        testutil::issue_plan_stamps(&wt_apg, "lint-once").unwrap();
        layers::write_project(&wt_apg, &changed, &[]).unwrap();

        // The phase-2 write gate forced that seam, but this scenario's subject
        // is the gate's required-name list over a log that recorded NONE of it:
        // discard the tier stamps the fixture's writes left, so the plan below
        // records only its phase's implementation-phase review and the whole
        // required set reads missing.
        std::fs::remove_file(artifacts::stamp::store::store_path(&wt_apg)).unwrap();

        // A minimal plan whose single phase carries an issued
        // implementation-phase review stamp, so the stamp stage is the first
        // blocker.
        write_plan(
            &wt_apg,
            "lint-once",
            &[Record::PlanPhase {
                fqn: "lint-once/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "the seeded model".into(),
                status: "pending".into(),
                completion: None,
            }],
        )
        .unwrap();

        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        let item_path = repo.apg_root().join("backlog").join("lint-once.md");
        let item_state = || {
            apg::backlog::BacklogItem::parse(
                &item_path,
                &std::fs::read_to_string(&item_path).unwrap(),
            )
            .unwrap()
            .state
        };
        assert_eq!(
            item_state(),
            apg::backlog::BacklogState::Doing,
            "project start claims the linked item into `doing`"
        );

        // (1) The merge act refuses through the verify gate's stamp arm.
        let err =
            project_merge_at(&repo.apg_root(), "lint-once", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");

        // (2) The gate's own required set — the plan store's phase state plus
        // the merge-base global-layer delta — in the deterministic sorted order
        // the refusal must reproduce.
        let records = plan_cmd::store::load_store(&wt_apg, "lint-once").unwrap();
        let required = artifacts::stamp::gate::required_stamp_names(
            &records,
            artifacts::stamp::gate::global_delta_touched(&wt_apg).unwrap(),
        );
        let names: Vec<String> = required.into_keys().collect();
        assert!(
            names.windows(2).all(|pair| pair[0] < pair[1]),
            "the gate's required set is sorted and deduplicated: {names:?}"
        );

        // (3) ONE `missing:` list, naming every required name in that order,
        // the whole list exactly once.
        let missing_line = format!("missing: {}", names.join(", "));
        assert_eq!(
            msg.matches(&missing_line).count(),
            1,
            "one missing list, in the gate's sorted order: {msg}"
        );

        // (4) Each required name appears exactly once anywhere in the refusal —
        // the multiplicity-one pin, never weakened to "at least once".
        let mut last = 0usize;
        for name in &names {
            assert_eq!(
                msg.matches(name.as_str()).count(),
                1,
                "each required stamp is named exactly once: `{name}`: {msg}"
            );
            let at = msg
                .find(name.as_str())
                .unwrap_or_else(|| panic!("refusal does not name `{name}`: {msg}"));
            assert!(
                at > last,
                "the names are listed in sorted order (`{name}` at {at}, previous at {last}): {msg}"
            );
            last = at;
        }

        // (5) The single `apg plan stamp <project> <name>` hint is named exactly once.
        assert_eq!(
            msg.matches("apg plan stamp lint-once <name>").count(),
            1,
            "the re-issue hint is named exactly once: {msg}"
        );

        // (6) Exactly one refusal header, and the seeded model gaps are never
        // reported by a live lint — the stamp evidence is the whole refusal.
        assert_eq!(
            msg.matches("required stamp evidence is incomplete").count(),
            1,
            "one refusal header: {msg}"
        );
        assert!(
            !msg.contains("apg spec lint") && !msg.contains("is `driven-by` no Service"),
            "the model gap is reached only through its stamp evidence: {msg}"
        );

        // (7) The default branch's HEAD is unchanged and the linked backlog item
        // stays `doing` — merge completion never lands.
        assert_eq!(
            main_repo.head().unwrap().peel_to_commit().unwrap().id(),
            main_tip_before,
            "a stamp-gate refusal must not move the default branch"
        );
        assert_eq!(
            item_state(),
            apg::backlog::BacklogState::Doing,
            "a stamp-gate refusal must leave the linked item in `doing`"
        );

        // (8) The refusal is deterministic: a retried merge renders the
        // byte-identical message (same set, same sorted order, same header).
        let err_again =
            project_merge_at(&repo.apg_root(), "lint-once", Some(&start_scan_locked)).unwrap_err();
        assert_eq!(
            format!("{err_again:#}"),
            msg,
            "a re-run renders the byte-identical refusal"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // SPEC §8.2/§9.2: the sole deferred obligation ends at the merge act.
    // This pins the two `Context::MergeStrength`-only rules over the branch
    // model, both of which plan verify tolerates: (1) a Component with no
    // `implemented-by` claim (presence); (2) a claim naming a planned-only
    // FQN — drift against the branch DB, because merge strength resolves
    // claims against real scanned code and discards the plan's planned
    // universe. Merge-strength validation refuses both BEFORE the branch is
    // merged and the main graph rebuilt, while a claim naming real
    // branch-database code passes. The cardinality arms (an undriven
    // Requirement, an unrealised Service) moved to the lint-stage tests
    // `merge_refuses_a_seeded_spec_lint_violation` and
    // `merge_refusal_names_each_violation_once`: the whole-model lint stage
    // inside plan verify now refuses both gaps before merge strength is
    // reachable. Every refusal leaves main's tip, the worktree and the project
    // branch untouched; the passing case runs LAST, because a successful merge
    // moves main and self-cleans the worktree and branch.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_strength_refuses_a_component_without_an_implemented_by_claim() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-strength");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "strength");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "strength").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A whole-model-consistent solution tier EXCEPT the Component's code
        // claim — the one obligation plan verify defers: owner → requirement →
        // service ← component, with System ⊃ Container ⊃ Component and the
        // Container/Component `is-role` classification.
        let mut nodes: Vec<NodeFile> = Vec::new();
        let mut idx: BTreeMap<String, usize> = BTreeMap::new();
        for n in [
            nf(
                "requirements",
                "stakeholder",
                "owner",
                "The stakeholder that owns the requirement.",
                &[],
            ),
            nf(
                "requirements",
                "requirement",
                "r1",
                "A workitem can be started.",
                &[],
            ),
            nf(
                "domain",
                "group",
                "g",
                "The domain boundary for workitems.",
                &[("attribute", "core")],
            ),
            nf("domain", "service", "s", "The workitem service.", &[]),
            nf(
                "solution",
                "system",
                "sys",
                "The system that hosts the workitem service.",
                &[],
            ),
            nf(
                "solution",
                "container",
                "c",
                "The application container.",
                &[("kind", "app")],
            ),
            nf(
                "solution",
                "component",
                "comp",
                "The component behind the container.",
                &[],
            ),
            nf(
                "solution",
                "role",
                "app",
                "The application role.",
                &[("applies-to", "both")],
            ),
        ] {
            tier_push(&mut nodes, &mut idx, n);
        }
        for (kind, from, to) in [
            (
                "requires",
                "requirements.stakeholder.owner",
                "requirements.requirement.r1",
            ),
            ("contains", "domain.group.g", "domain.service.s"),
            (
                "driven-by",
                "domain.service.s",
                "requirements.requirement.r1",
            ),
            ("contains", "solution.system.sys", "solution.container.c"),
            (
                "contains",
                "solution.container.c",
                "solution.component.comp",
            ),
            ("realises", "solution.component.comp", "domain.service.s"),
            ("is-role", "solution.container.c", "solution.role.app"),
            ("is-role", "solution.component.comp", "solution.role.app"),
        ] {
            tier_edge(&mut nodes, &idx, kind, from, to);
        }
        // The phase-2 write gate: the requirements/domain/solution union needs
        // its tier predecessors current (`review:global` fail-safe true here).
        testutil::issue_plan_stamps(&wt_apg, "strength").unwrap();
        layers::write_project(&wt_apg, &nodes, &[]).unwrap();

        // The planned-only FQN: the same code identity as the scanned
        // `go.fixture.mod.Store`, rooted under a different language. Plan
        // verification's realization gate is language-root tolerant, so the
        // planned node below is treated as realized by the scanned `go.`
        // sibling; merge strength requires real branch-DB code at the claimed
        // FQN and discards the planned universe, so a claim on it is drift.
        let planned_fqn = "rust.fixture.mod.Store";
        let real_fqn = format!("{MOD_FQN}.Store");

        // The plan store touches both possible claims — a `creates` of the
        // planned-only FQN and a `modifies` of the real scanned code — so
        // derived coverage holds in every variant (coverage is verb- and
        // status-agnostic).
        write_plan(
            &wt_apg,
            "strength",
            &[
                Record::PlanPhase {
                    fqn: "strength/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the merged model".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "strength/plan.phase-01.task-1".into(),
                    title: "Create the planned node".into(),
                    status: "pending".into(),
                },
                Record::Contains {
                    from: "strength/plan.phase-01".into(),
                    to: "strength/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
                Record::StructCreate {
                    from: "strength/plan.phase-01.task-1".into(),
                    to: planned_fqn.into(),
                },
                Record::Task {
                    fqn: "strength/plan.phase-01.task-2".into(),
                    title: "Touch the real scanned code".into(),
                    status: "pending".into(),
                },
                Record::Contains {
                    from: "strength/plan.phase-01".into(),
                    to: "strength/plan.phase-01.task-2".into(),
                    properties: layers::NodeProperties::default(),
                },
                Record::StructModify {
                    from: "strength/plan.phase-01.task-2".into(),
                    to: real_fqn.clone(),
                },
                Record::PlannedNode {
                    fqn: planned_fqn.into(),
                    kind: "struct".into(),
                    name: "Store".into(),
                    parent: MOD_FQN.into(),
                },
            ],
        )
        .unwrap();

        // Variants of the SAME base node set: set the Component's claim, then
        // write only the files that differ from the current on-disk model so
        // pairing stays intact.
        let variant = |claim: Option<&str>| -> Vec<NodeFile> {
            let mut v = nodes.clone();
            if let Some(target) = claim {
                v[idx["solution.component.comp"]]
                    .out
                    .push(out_e("implemented-by", target));
            }
            v
        };
        let mut current = nodes.clone();
        let mut write_variant = |next: Vec<NodeFile>| {
            let writes: Vec<NodeFile> = next
                .iter()
                .zip(current.iter())
                .filter(|(a, b)| a != b)
                .map(|(a, _)| a.clone())
                .collect();
            layers::write_project(&wt_apg, &writes, &[]).unwrap();
            current = next;
        };

        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        let assert_refused = |err: anyhow::Error, needles: &[&str]| {
            let msg = format!("{err:#}");
            for needle in needles {
                assert!(msg.contains(needle), "expected `{needle}` in: {msg}");
            }
            assert_eq!(
                main_repo.head().unwrap().peel_to_commit().unwrap().id(),
                main_tip_before,
                "a merge-strength refusal must not move the main checkout"
            );
            assert!(
                wt.is_dir(),
                "a merge-strength refusal must leave the worktree in place"
            );
            assert!(
                main_repo.find_worktree("strength").is_ok(),
                "a merge-strength refusal must leave the worktree registered"
            );
            assert!(
                main_repo
                    .find_branch("strength", git2::BranchType::Local)
                    .is_ok(),
                "a merge-strength refusal must leave the project branch in place"
            );
        };

        // 1. The deferred obligation: a Component with no `implemented-by`
        // claim. Plan verify is green (a claim-less solution node is only its
        // `no_claims` warning); the merge act refuses at merge strength.
        testutil::issue_plan_stamps(&wt_apg, "strength").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "strength").unwrap();
        let err =
            project_merge_at(&repo.apg_root(), "strength", Some(&start_scan_locked)).unwrap_err();
        assert_refused(
            err,
            &[
                "merge-strength",
                "solution.component.comp",
                "no `implemented-by` claim",
            ],
        );

        // 2. A claim naming the planned-only FQN is drift against the branch
        // database: plan verify tolerates the planned node (root-tolerant
        // realization), but merge strength resolves claims against the branch
        // DB's real code and discards the planned universe.
        write_variant(variant(Some(planned_fqn)));
        testutil::issue_plan_stamps(&wt_apg, "strength").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "strength").unwrap();
        let err =
            project_merge_at(&repo.apg_root(), "strength", Some(&start_scan_locked)).unwrap_err();
        assert_refused(
            err,
            &[
                "merge-strength",
                planned_fqn,
                "spec drift: code FQN",
                "is gone from the scanned graph",
            ],
        );

        // 3. A claim naming a real branch-database FQN passes — LAST, because a
        // successful merge moves main and self-cleans the worktree + branch.
        write_variant(variant(Some(&real_fqn)));
        testutil::issue_plan_stamps(&wt_apg, "strength").unwrap();
        project_merge_at(&repo.apg_root(), "strength", Some(&start_scan_locked)).unwrap();
        assert_ne!(
            repo.head_sha(),
            main_tip_before.to_string(),
            "the passing merge moves the main tip"
        );
        assert!(!wt.is_dir(), "the passing merge removes the worktree");
        assert!(
            main_repo.find_worktree("strength").is_err(),
            "the passing merge removes the worktree registration"
        );
        assert!(
            main_repo
                .find_branch("strength", git2::BranchType::Local)
                .is_err(),
            "the passing merge deletes the project branch"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_keeps_worktree_and_branch_cleanup_deletes_no_branch() {
        // merge-self-cleanup: `apg project merge <name>` cleans up after
        // itself. AC (a): a full verify → merge → main rebuild round-trip
        // removes the merged project's worktree at
        // `<main>/apg/.worktrees/<name>` and deletes its branch
        // `refs/heads/<name>`; AC (b): a refused/failed merge leaves both
        // untouched; AC (c): the default branch and the main checkout are
        // preserved (never-touch-default-branch).
        //
        // Fold the scans (main pre-scan + the merge rebuild) into
        // ONE CWD_LOCK hold. Each scan would otherwise re-queue on the
        // process-wide lock behind every other scanning e2e test, and that
        // re-queueing — not the scan itself — is what pushed this test past
        // libtest's 60s warning.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("self-cleanup");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // Main must carry a fresh scan: each start seeds from it. The first
        // start's merge-driver self-heal commits `.gitattributes` on main, so
        // main is re-scanned between the two starts.
        seed_start_item(&repo, "fail");
        start_scan_locked(&repo.root).unwrap();

        // Refusal path first (AC-b): a merge of a project whose verify gate
        // fails — a planned node that the branch scan never realized — must
        // refuse before anything is merged, leaving the worktree, the branch,
        // and the main checkout untouched.
        let wt = project_start_at(&repo.apg_root(), "fail").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        // A transient plan carrying an unrealized planned node makes the
        // verify gate refuse (`fixture.mod.Widget` never becomes real code —
        // the fixture payload only has `Store`).
        write_plan(
            &wt_apg,
            "fail",
            &[
                Record::PlanPhase {
                    fqn: "fail/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::PlannedNode {
                    fqn: format!("{MOD_FQN}.Widget"),
                    kind: "struct".into(),
                    name: "Widget".into(),
                    parent: MOD.into(),
                },
            ],
        )
        .unwrap();
        // No rebuild: `write_jsonl_and_reingest` already projected the plan
        // (including the planned node) into the live branch DB, so it is
        // fresh and complete.
        let err = plan_cmd::plan_verify_at(&wt_apg, "fail").unwrap_err();
        assert!(
            format!("{err:#}").contains("not realized"),
            "verify must report the unrealized planned node: {err:#}"
        );
        let main_tip_before_refusal = repo.head_sha();
        let err = project_merge_at(&repo.apg_root(), "fail", Some(&start_scan_locked)).unwrap_err();
        assert!(format!("{err:#}").contains("not realized"), "{err:#}");
        assert_eq!(
            repo.head_sha(),
            main_tip_before_refusal,
            "a refused merge must not move the main checkout"
        );
        assert!(
            wt.is_dir(),
            "a refused merge must leave the worktree at apg/.worktrees/fail in place"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("fail").is_ok(),
            "a refused merge must leave the worktree registered"
        );
        assert!(
            main_repo
                .find_branch("fail", git2::BranchType::Local)
                .is_ok(),
            "a refused merge must leave the project branch in place"
        );

        // Free the single-active `doing` slot before starting the next
        // project: the refused merge left item `fail` `doing.active`, and
        // `apg project start` refuses while another item holds the slot.
        // Deleting the failed project abandons `fail` — its item lands `done`
        // with reason `dropped` (local mode: a gitignored write, no commit) —
        // and drops its worktree and branch.
        project_delete_at(&repo.apg_root(), "fail").unwrap();

        // Success path (AC-a): a project with durable content + a minimal
        // plan (no planned nodes, no feedback) passes the verify gate, merges,
        // rebuilds main, and then cleans up after itself. Re-scan main first:
        // the start above committed the `.gitattributes` self-heal on main,
        // advancing it past the recorded scan.
        seed_start_item(&repo, "test");
        start_scan_locked(&repo.root).unwrap();
        let wt = project_start_at(&repo.apg_root(), "test").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        write_spec_node(&wt_apg, "test", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "test",
            &[
                Record::PlanPhase {
                    fqn: "test/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: "test/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "test/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "test/plan.phase-01".to_string(),
                    to: "test/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        // No rebuild: `write_spec_node` (durable tier) and
        // `write_jsonl_and_reingest` (plan) already projected their records
        // into the live branch DB and re-anchored scan_meta, so it is fresh
        // and complete.
        testutil::issue_plan_stamps(&wt_apg, "test").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "test").unwrap();

        let pre_merge = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        // Capture the branch tip/tree before the merge: the landing must be a
        // NEW squashed commit, never the branch tip itself, carrying the merged
        // (branch) tree. The worktree is gone after self-cleanup, so read it now.
        let branch_repo = git2::Repository::open(&wt).unwrap();
        let branch_tip = branch_repo.head().unwrap().peel_to_commit().unwrap();
        let branch_tip_id = branch_tip.id();
        let branch_tree = branch_tip.tree_id();
        project_merge_at(&repo.apg_root(), "test", Some(&start_scan_locked)).unwrap();

        // The merge landed main as exactly ONE squashed commit — a new commit
        // (never the branch tip) with a single parent, main's pre-merge tip,
        // carrying the merged (branch) tree — the main rebuild is fresh, and
        // the merged project cleaned up after itself.
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id(),
            pre_merge,
            "the merge must advance the default branch one commit beyond its pre-merge tip"
        );
        assert_ne!(
            main_tip.id(),
            branch_tip_id,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id(),
            pre_merge,
            "the single parent must be the default branch's pre-merge tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(branch_tree).unwrap(),
            "test",
        );
        assert!(
            !wt.exists(),
            "the merged project's worktree apg/.worktrees/test must be removed (AC-a)"
        );
        assert!(
            main_repo.find_worktree("test").is_err(),
            "the merged project's worktree must be unregistered (AC-a)"
        );
        assert!(
            main_repo
                .find_branch("test", git2::BranchType::Local)
                .is_err(),
            "the merged project's branch refs/heads/test must be deleted (AC-a)"
        );
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh"
        );
        assert!(
            repo.is_clean(),
            "after merge self-cleanup the main checkout must be clean"
        );

        // AC (c): the default branch and the main checkout are preserved.
        assert!(
            main_repo
                .find_branch("main", git2::BranchType::Local)
                .is_ok(),
            "the default branch must survive merge self-cleanup"
        );
        assert!(repo.root.is_dir(), "the main checkout must survive");
        assert!(
            main_repo.head().unwrap().shorthand() == Some("main"),
            "the main checkout must stay on the default branch"
        );
        assert!(
            repo.root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged main checkout carries the merged tier node file"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-04 task-2 (e2e): a post-merge rebuild that WRITES then fails
    // leaves the merge unlanded — main is back at its pre-merge HEAD, the
    // merged authored content is gone from the tree, and the derived index
    // the failed rebuild wrote (now recording the abandoned merge HEAD) is
    // discarded so nothing stale survives; the worktree and branch remain and
    // a retried merge lands and self-cleans.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_failed_rebuild_leaves_the_merge_unlanded_and_the_project_retryable() {
        // Fold every scan (main pre-scan + the write-then-fail rebuild + the
        // retried merge's rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-failed-rebuild");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");

        // Main must carry a fresh scan: start seeds the branch from it. The
        // baseline for the rollback is main's tip after start (start may commit
        // the `.gitattributes` merge-driver self-heal past the scan).
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let pre_merge = repo.head_sha();

        // A merge-strength-valid durable spec + a verify-passing plan (no
        // planned node, no feedback) so the merge reaches the rebuild.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The write-then-fail rebuild: a FULL scan at the merged HEAD writes the
        // derived index (its Scan row records the abandoned merge HEAD), then the
        // rebuild reports failure — the "scan ran, then the merge could not
        // finish" shape.
        let fail_after_scan = |dir: &Path| -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)?;
            anyhow::bail!("injected post-scan rebuild failure")
        };
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&fail_after_scan)).unwrap_err();
        assert!(format!("{err:#}").contains("merge is unlanded"), "{err:#}");

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The derived index the failed rebuild wrote now records the abandoned
        // merge HEAD, so it is discarded rather than left fresh-but-wrong.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            !main_trans.join("db.lbug").exists(),
            "main's derived index must be discarded when it no longer matches the restored HEAD"
        );
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "with no derived index main cannot serve as fresh"
        );
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a succeeding rebuild, lands the change-set as
        // exactly one squashed commit and self-cleans: a new commit (never the
        // branch tip) whose single parent is main's pre-retry tip and whose tree
        // is the merged (branch) tree.
        let pre_retry = repo.head_sha();
        let (branch_tip, branch_tree) = {
            let br = git2::Repository::open(&wt).unwrap();
            let tip = br.head().unwrap().peel_to_commit().unwrap();
            (tip.id(), tip.tree_id())
        };
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_retry,
            "the retried merge must advance the default branch one commit"
        );
        assert_ne!(
            main_tip.id(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_retry,
            "the single parent must be main's pre-retry tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(branch_tree).unwrap(),
            "foo",
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("requirements.requirement.timer"),
                "the retried rebuild must land the merged spec"
            );
            assert!(
                db.has_node(format!("{MOD_FQN}.Store").as_str()),
                "the retried rebuild must land the code"
            );
            drop(db);
        }
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-02 task-2 (e2e): a post-merge rebuild that PANICS *after* writing
    // its Scan row is caught and takes the SAME rollback as a returned error:
    // main is back at its pre-merge HEAD, the stale derived index is discarded,
    // the worktree and branch remain, and a retried merge lands and self-cleans.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_panicking_rebuild_leaves_the_merge_unlanded_and_the_project_retryable() {
        // Fold every scan (main pre-scan + the write-then-panic rebuild + the
        // retried merge's rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-panicking-rebuild");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");

        // Main must carry a fresh scan: start seeds the branch from it. The
        // baseline for the rollback is main's tip after start (start may commit
        // the `.gitattributes` merge-driver self-heal past the scan).
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let pre_merge = repo.head_sha();

        // A merge-strength-valid durable spec + a verify-passing plan (no
        // planned node, no feedback) so the merge reaches the rebuild.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The write-then-panic rebuild: a FULL scan at the merged HEAD writes
        // the derived index (its Scan row records the abandoned merge HEAD),
        // THEN unwinds — the "scan ran, then the merge process panicked" shape.
        let panic_after_scan = |dir: &Path| -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)?;
            panic!("injected main rebuild panic");
        };
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&panic_after_scan)).unwrap_err();
        let err = format!("{err:#}");
        // The panic was caught and routed onto the same rollback as an error.
        assert!(err.contains("merge is unlanded"), "{err}");
        assert!(
            err.contains("main rebuild panicked: injected main rebuild panic"),
            "the panic must surface as the rebuild failure: {err}"
        );

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The derived index the panicking rebuild wrote now records the
        // abandoned merge HEAD, so it is discarded rather than left
        // fresh-but-wrong.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            !main_trans.join("db.lbug").exists(),
            "main's derived index must be discarded when it no longer matches the restored HEAD"
        );
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "with no derived index main cannot serve as fresh"
        );
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a succeeding rebuild, lands the change-set as
        // exactly one squashed commit and self-cleans: a new commit (never the
        // branch tip) whose single parent is main's pre-retry tip and whose tree
        // is the merged (branch) tree.
        let pre_retry = repo.head_sha();
        let (branch_tip, branch_tree) = {
            let br = git2::Repository::open(&wt).unwrap();
            let tip = br.head().unwrap().peel_to_commit().unwrap();
            (tip.id(), tip.tree_id())
        };
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_retry,
            "the retried merge must advance the default branch one commit"
        );
        assert_ne!(
            main_tip.id(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_retry,
            "the single parent must be main's pre-retry tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(branch_tree).unwrap(),
            "foo",
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("requirements.requirement.timer"),
                "the retried rebuild must land the merged spec"
            );
            assert!(
                db.has_node(format!("{MOD_FQN}.Store").as_str()),
                "the retried rebuild must land the code"
            );
            drop(db);
        }
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-04 task-3 (e2e): a post-merge rebuild that fails BEFORE writing a
    // Scan row leaves main's pre-merge derived index intact — the rollback
    // restores the pre-merge HEAD, against which that DB is still fresh, so it
    // is KEPT rather than needlessly discarded; the worktree and branch remain
    // and a retried merge lands and self-cleans.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_failed_rebuild_before_writing_keeps_the_pre_merge_graph() {
        // Fold every scan (main pre-scan + the retried merge's rebuild) into ONE
        // CWD_LOCK hold; the failed rebuild writes nothing, so it takes none.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-failed-rebuild-before-writing");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        // The fixture already carries the merge-driver binding and the backlog
        // layout (`scaffold_backlog_layout`'s additive `durable` mode key, the
        // `.gitignore` entry and the switched tracked set — it adds no
        // scan-exclusion config), so start's self-heal commits nothing and the
        // scan stays fresh for main's HEAD — the pre-merge index this test
        // expects to be KEPT.
        repo.write(".gitattributes", MERGE_DRIVER_ATTRIBUTES);
        apg::install::scaffold_backlog_layout(&repo.root).unwrap();
        repo.commit_all("seed code");
        // The layout is healed above, so seed the item ignored: start commits
        // nothing and its scan stays fresh for main's HEAD (the index this
        // test expects to keep).
        seed_start_item_ignored(&repo, "foo");

        // Main must carry a fresh scan: start seeds the branch from it. The
        // baseline for the rollback is main's tip after start (start may commit
        // the `.gitattributes` merge-driver self-heal past the scan).
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let pre_merge = repo.head_sha();

        // A merge-strength-valid durable spec + a verify-passing plan (no
        // planned node, no feedback) so the merge reaches the rebuild.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The fail-before-writing rebuild: no scan runs, so main's derived index
        // is never rewritten and still records the pre-merge HEAD.
        let fail_before_writing = |_dir: &Path| -> anyhow::Result<()> {
            anyhow::bail!("injected rebuild failure before writing a Scan row")
        };
        let err =
            project_merge_at(&repo.apg_root(), "foo", Some(&fail_before_writing)).unwrap_err();
        assert!(format!("{err:#}").contains("merge is unlanded"), "{err:#}");

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The rebuild never wrote, so the pre-merge index still matches the
        // restored HEAD and is KEPT — not discarded as a stale index.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            main_trans.join("db.lbug").exists(),
            "main's pre-merge derived index must be kept when it still matches the restored HEAD"
        );
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the kept pre-merge index must be fresh against the restored HEAD"
        );
        assert!(
            !git::is_stale(&repo.apg_root()),
            "the kept pre-merge index must not be stale"
        );
        // Kept means the pre-merge graph: the scanned code is there, and the
        // abandoned merge's authored rows never entered it.
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("go.fixture.mod.Store"),
                "the kept index is the pre-merge scanned graph"
            );
            assert!(
                !db.has_node("requirements.requirement.timer"),
                "the abandoned merge's spec must not appear in the kept pre-merge graph"
            );
            drop(db);
        }
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a succeeding rebuild, lands the change-set as
        // exactly one squashed commit and self-cleans: a new commit (never the
        // branch tip) whose single parent is main's pre-retry tip and whose tree
        // is the merged (branch) tree.
        let pre_retry = repo.head_sha();
        let (branch_tip, branch_tree) = {
            let br = git2::Repository::open(&wt).unwrap();
            let tip = br.head().unwrap().peel_to_commit().unwrap();
            (tip.id(), tip.tree_id())
        };
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_retry,
            "the retried merge must advance the default branch one commit"
        );
        assert_ne!(
            main_tip.id(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_retry,
            "the single parent must be main's pre-retry tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(branch_tree).unwrap(),
            "foo",
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("requirements.requirement.timer"),
                "the retried rebuild must land the merged spec"
            );
            assert!(
                db.has_node(format!("{MOD_FQN}.Store").as_str()),
                "the retried rebuild must land the code"
            );
            drop(db);
        }
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-01 task-2 (e2e): a post-merge rebuild that SUCCEEDS but lands an
    // index omitting a code FQN the merged spec claims `implemented-by` (the
    // lossy delta/splice assembly shape the guard exists for) is caught by the
    // post-rebuild spec validation and unlanded exactly like a rebuild
    // failure: main is back at its pre-merge HEAD, the merged authored node
    // file is gone, the stale derived index is discarded, the worktree, branch
    // and branch DB remain, and a retried merge with a real scan lands and
    // self-cleans.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_spec_violating_rebuild_leaves_the_merge_unlanded_and_the_project_retryable() {
        // Fold every scan (main pre-scan + the spec-violating rebuild + the
        // retried merge's rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-spec-violating-rebuild");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");

        // Main must carry a fresh scan: start seeds the branch from it. The
        // baseline for the rollback is main's tip after start (start may commit
        // the `.gitattributes` merge-driver self-heal past the scan).
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let pre_merge = repo.head_sha();

        // A merge-strength-valid durable spec claiming the fixture's scanned
        // code + a verify-passing plan (no planned node, no feedback) so the
        // merge reaches the rebuild.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The rebuild SUCCEEDS (a full scan of the merged tree) but lands an
        // index that omits the claimed code: simulate the delta/splice assembly
        // path, which applies records without re-running the scan-time spec
        // validation, by dropping the claimed Struct from the rebuilt index.
        // The guard's post-rebuild validation — against main's rebuilt code
        // universe with an empty planned set — must catch the drift.
        let spec_violating_rebuild = |dir: &Path| -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)?;
            let db_path = dir.join(specs::LAYOUT).join(specs::TRANS).join("db.lbug");
            let db = lbug::Database::new(&db_path, testutil::fixture_db_config())
                .map_err(|e| anyhow::anyhow!("open {}: {e}", db_path.display()))?;
            let conn = lbug::Connection::new(&db)
                .map_err(|e| anyhow::anyhow!("connect {}: {e}", db_path.display()))?;
            conn.query("MATCH (n:Struct) WHERE n.fqn = 'go.fixture.mod.Store' DETACH DELETE n")
                .map_err(|e| {
                    anyhow::anyhow!("drop the claimed code from the rebuilt index: {e}")
                })?;
            Ok(())
        };
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&spec_violating_rebuild))
            .expect_err("the spec-violating rebuild must unland the merge, not land it");
        let err = format!("{err:#}");
        // The merge is unlanded by the *guard* — main's rebuilt index no
        // longer holds the merged spec's claimed code FQN.
        assert!(err.contains("merge is unlanded"), "{err}");
        assert!(
            err.contains(
                "spec drift: code FQN `go.fixture.mod.Store` is gone from the scanned graph"
            ),
            "the post-rebuild spec validation must name the omitted claimed FQN: {err}"
        );

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The rebuild recorded the abandoned merge HEAD in the derived index,
        // so it no longer matches the restored HEAD and is discarded.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            !main_trans.join("db.lbug").exists(),
            "main's stale derived index must be discarded when it no longer matches the restored HEAD"
        );
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "with no derived index main cannot serve as fresh"
        );
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a real full scan, lands the change-set as
        // exactly one squashed commit and self-cleans: a new commit (never the
        // branch tip) whose single parent is main's pre-retry tip and whose tree
        // is the merged (branch) tree.
        let pre_retry = repo.head_sha();
        let (branch_tip, branch_tree) = {
            let br = git2::Repository::open(&wt).unwrap();
            let tip = br.head().unwrap().peel_to_commit().unwrap();
            (tip.id(), tip.tree_id())
        };
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_retry,
            "the retried merge must advance the default branch one commit"
        );
        assert_ne!(
            main_tip.id(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_retry,
            "the single parent must be main's pre-retry tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(branch_tree).unwrap(),
            "foo",
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("requirements.requirement.timer"),
                "the retried rebuild must land the merged spec"
            );
            assert!(
                db.has_node(format!("{MOD_FQN}.Store").as_str()),
                "the retried rebuild must land the claimed code"
            );
            drop(db);
        }
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-02 task-2 (e2e): a post-merge main rebuild that SUCCEEDS but
    // assembles a Language-incomplete index — a full-store assembly over the
    // merged tree that leaves a whole language out, its Language root, module
    // and symbols missing — is caught by the post-rebuild spec validation and
    // unlanded exactly like a rebuild failure: main is back at its pre-merge
    // HEAD, the stale derived index is discarded, the worktree, branch and
    // branch DB remain, and a retried merge with a real full scan lands and
    // self-cleans. The test binds the guarantee: a Language-incomplete main
    // index cannot land.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_guard_refuses_a_language_incomplete_main_graph() {
        // Fold every scan (main pre-scan + the Language-incomplete rebuild +
        // the retried merge's rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-language-incomplete-rebuild");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");

        // Main must carry a fresh scan: start seeds the branch from it. The
        // baseline for the rollback is main's tip after start (start may commit
        // the `.gitattributes` merge-driver self-heal past the scan).
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let pre_merge = repo.head_sha();

        // A merge-strength-valid durable spec claiming the fixture's scanned
        // code + a verify-passing plan (no planned node, no feedback) so the
        // merge reaches the rebuild.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The rebuild SUCCEEDS but assembles a Language-incomplete index: the
        // merged-tree full-store assembly left the whole `go` language stream
        // out, so its Language-rooted subtree — the Language root, its module
        // and the claimed Struct — is missing. The guard's post-rebuild
        // code-universe validation must catch the claimed FQN the dropped
        // Language took with it.
        let language_incomplete_rebuild = |dir: &Path| -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)?;
            let trans = dir.join(specs::LAYOUT).join(specs::TRANS);
            let log = std::fs::read_to_string(trans.join("apg-frontend.log")).unwrap();
            assert!(
                log.contains("graph (full load):")
                    && log.contains("[load] writing parquet load files..."),
                "the merged-tree rebuild must run the one full-store assembly and the one full bulk load: {log}"
            );
            let db_path = trans.join("db.lbug");
            let db = lbug::Database::new(&db_path, testutil::fixture_db_config())
                .map_err(|e| anyhow::anyhow!("open {}: {e}", db_path.display()))?;
            let conn = lbug::Connection::new(&db)
                .map_err(|e| anyhow::anyhow!("connect {}: {e}", db_path.display()))?;
            for cypher in [
                "MATCH (n:Struct) WHERE n.fqn = 'go.fixture.mod.Store' DETACH DELETE n",
                "MATCH (n:Module) WHERE n.fqn = 'go.fixture.mod' DETACH DELETE n",
                "MATCH (n:Language) WHERE n.fqn = 'go' DETACH DELETE n",
            ] {
                conn.query(cypher).map_err(|e| {
                    anyhow::anyhow!("make the rebuilt index Language-incomplete: {e}")
                })?;
            }
            Ok(())
        };
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&language_incomplete_rebuild))
            .expect_err("a Language-incomplete main index must not land");
        let err = format!("{err:#}");
        // The merge is unlanded by the *guard* — main's rebuilt index no longer
        // holds the merged spec's claimed code FQN.
        assert!(err.contains("merge is unlanded"), "{err}");
        assert!(
            err.contains(
                "spec drift: code FQN `go.fixture.mod.Store` is gone from the scanned graph"
            ),
            "the post-rebuild spec validation must name the claimed FQN the dropped Language took with it: {err}"
        );

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The rebuild recorded the abandoned merge HEAD in the derived index,
        // so it no longer matches the restored HEAD and is discarded.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            !main_trans.join("db.lbug").exists(),
            "main's stale Language-incomplete derived index must be discarded when it no longer matches the restored HEAD"
        );
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "with no derived index main cannot serve as fresh"
        );
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The DEFAULT rebuild seam, exercised for real: the CLI drives
        // `project_merge_at(..., None)`, i.e. production `real_scan`. It must
        // run a FORCED full-store assembly — the marker below is what a
        // reverted `--force` cannot produce (it would log the warm-cache or
        // incremental path, or a different full-scan reason, instead) — and
        // publish it through the one full bulk load. The fixture's real scan
        // cannot re-derive the synthetic `go.fixture.mod.Store`, so the same
        // post-rebuild guard unlands this merge too; the scan output it prints
        // is the proof the default seam forced the rebuild.
        let real_merge = testutil::ApgCommand::new(&["project", "merge", "foo"])
            .cwd(&repo.root)
            .output();
        let real_err = String::from_utf8_lossy(&real_merge.stderr);
        assert!(
            !real_merge.status.success(),
            "the default rebuild cannot reproduce the synthetic go code, so the merge must be unlanded: {real_err}"
        );
        assert!(
            real_err.contains("[scan] forced rebuild (--force) — full scan"),
            "the DEFAULT rebuild seam must run a forced full-store assembly, not a reuse path: {real_err}"
        );
        assert!(
            real_err.contains("graph (full load):")
                && real_err.contains("[load] writing parquet load files..."),
            "the DEFAULT rebuild seam must run the one full-store assembly and the one full bulk load: {real_err}"
        );
        assert!(
            real_err.contains("merge is unlanded"),
            "the default rebuild's guard must unland the merge: {real_err}"
        );

        // The retried merge, with a real full scan, lands the change-set as
        // exactly one squashed commit and self-cleans: a new commit (never the
        // branch tip) whose single parent is main's pre-retry tip and whose tree
        // is the merged (branch) tree.
        let pre_retry = repo.head_sha();
        let (branch_tip, branch_tree) = {
            let br = git2::Repository::open(&wt).unwrap();
            let tip = br.head().unwrap().peel_to_commit().unwrap();
            (tip.id(), tip.tree_id())
        };
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_retry,
            "the retried merge must advance the default branch one commit"
        );
        assert_ne!(
            main_tip.id(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_retry,
            "the single parent must be main's pre-retry tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(branch_tree).unwrap(),
            "foo",
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("requirements.requirement.timer"),
                "the retried rebuild must land the merged spec"
            );
            assert!(
                db.has_node(format!("{MOD_FQN}.Store").as_str()),
                "the retried rebuild must land the claimed code"
            );
            drop(db);
        }
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-02 task-3 (e2e): a post-merge main rebuild that SUCCEEDS and keeps
    // every code node the merged spec claims, yet drops one whole `Language`
    // root, is caught by the post-rebuild guard's branch-Language-subset arm.
    // This is the arm no spec claim pins: the implemented-by validation passes
    // (the claimed `go.fixture.mod.Store` and its module are intact) and
    // freshness holds (the `Scan` row is untouched), so ONLY the dropped-root
    // comparison can unland the merge — and its error names the dropped `go`
    // root. Main is back at its pre-merge HEAD, the stale derived index is
    // discarded, the worktree, branch and branch DB remain, and a retried merge
    // with a real full scan lands and self-cleans.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_unlands_a_rebuild_that_drops_an_unclaimed_language_root() {
        // Fold every scan (main pre-scan + the Language-dropping rebuild + the
        // retried merge's rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-language-root-dropped-rebuild");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");

        // Main must carry a fresh scan: start seeds the branch from it. The
        // baseline for the rollback is main's tip after start (start may commit
        // the `.gitattributes` merge-driver self-heal past the scan).
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let pre_merge = repo.head_sha();

        // A merge-strength-valid durable spec claiming the fixture's scanned
        // code + a verify-passing plan (no planned node, no feedback) so the
        // merge reaches the rebuild.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The rebuild SUCCEEDS (a full scan of the merged tree) but assembles an
        // index that dropped one whole frontend stream: ONLY the unclaimed
        // `Language go` root is removed, leaving the claimed
        // `go.fixture.mod.Store`, its module and the `Scan` row that records
        // freshness intact. The implemented-by validation therefore passes, and
        // only the guard's branch-Language-subset arm can unland the merge.
        let language_root_dropped_rebuild = |dir: &Path| -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)?;
            let db_path = dir.join(specs::LAYOUT).join(specs::TRANS).join("db.lbug");
            let db = lbug::Database::new(&db_path, testutil::fixture_db_config())
                .map_err(|e| anyhow::anyhow!("open {}: {e}", db_path.display()))?;
            let conn = lbug::Connection::new(&db)
                .map_err(|e| anyhow::anyhow!("connect {}: {e}", db_path.display()))?;
            conn.query("MATCH (n:Language) WHERE n.fqn = 'go' DETACH DELETE n")
                .map_err(|e| anyhow::anyhow!("drop the unclaimed Language root: {e}"))?;
            Ok(())
        };
        let err = project_merge_at(
            &repo.apg_root(),
            "foo",
            Some(&language_root_dropped_rebuild),
        )
        .expect_err("a rebuild that drops a Language root the branch carried must not land");
        let err = format!("{err:#}");
        assert!(err.contains("merge is unlanded"), "{err}");
        // The unland is the branch-Language-subset arm, naming the dropped root
        // — NOT the implemented-by drift arm (nothing claimed was dropped) and
        // NOT the freshness arm (the `Scan` row is untouched).
        assert!(
            err.contains(
                "the post-merge rebuild dropped Language root(s) the merged branch's graph carried: go"
            ),
            "the guard must name the dropped `go` Language root: {err}"
        );
        assert!(
            !err.contains("spec drift: code FQN"),
            "the claimed code survived, so the implemented-by validation must pass: {err}"
        );
        assert!(
            !err.contains("is not fresh"),
            "the Scan row is untouched, so the freshness arm must not fire: {err}"
        );

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The rebuild recorded the abandoned merge HEAD in the derived index,
        // so it no longer matches the restored HEAD and is discarded.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            !main_trans.join("db.lbug").exists(),
            "main's stale derived index must be discarded when it no longer matches the restored HEAD"
        );
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "with no derived index main cannot serve as fresh"
        );
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a real full scan, lands the change-set as
        // exactly one squashed commit and self-cleans: a new commit (never the
        // branch tip) whose single parent is main's pre-retry tip and whose tree
        // is the merged (branch) tree.
        let pre_retry = repo.head_sha();
        let (branch_tip, branch_tree) = {
            let br = git2::Repository::open(&wt).unwrap();
            let tip = br.head().unwrap().peel_to_commit().unwrap();
            (tip.id(), tip.tree_id())
        };
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_retry,
            "the retried merge must advance the default branch one commit"
        );
        assert_ne!(
            main_tip.id(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_retry,
            "the single parent must be main's pre-retry tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(branch_tree).unwrap(),
            "foo",
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("requirements.requirement.timer"),
                "the retried rebuild must land the merged spec"
            );
            assert!(
                db.has_node(format!("{MOD_FQN}.Store").as_str()),
                "the retried rebuild must land the claimed code"
            );
            drop(db);
        }
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-02 task-4 (e2e): a post-merge rebuild that returns `Ok` WITHOUT
    // writing leaves main's index recorded against the pre-merge HEAD, so the
    // guard's freshness arm unlands the merge — the implemented-by validation
    // passes (the claimed code is in main's pre-merge graph), and neither the
    // dropped-Language-root arm nor spec drift fires.
    // ------------------------------------------------------------------
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_unlands_a_rebuild_that_writes_nothing() {
        // Fold every scan (main pre-scan + the retried merge's rebuild) into ONE
        // CWD_LOCK hold; the no-write rebuild takes none.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-rebuild-writes-nothing");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        // The fixture already carries the merge-driver binding and the backlog
        // layout (`scaffold_backlog_layout`'s additive `durable` mode key, the
        // `.gitignore` entry and the switched tracked set — it adds no
        // scan-exclusion config), so start's self-heal commits nothing and the
        // scan stays fresh for main's HEAD — the pre-merge index this test
        // expects to be KEPT.
        repo.write(".gitattributes", MERGE_DRIVER_ATTRIBUTES);
        apg::install::scaffold_backlog_layout(&repo.root).unwrap();
        repo.commit_all("seed code");
        // The layout is healed above, so seed the item ignored: start commits
        // nothing and its scan stays fresh for main's HEAD (the index this
        // test expects to keep).
        seed_start_item_ignored(&repo, "foo");

        // Main must carry a fresh scan: start seeds the branch from it. The
        // baseline for the rollback is main's tip after start (start may commit
        // the `.gitattributes` merge-driver self-heal past the scan).
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let pre_merge = repo.head_sha();

        // A merge-strength-valid durable spec claiming the fixture's scanned
        // code + a verify-passing plan (no planned node, no feedback) so the
        // merge reaches the rebuild.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".to_string(),
                    number: 1,
                    title: "P1".to_string(),
                    deliverable: "D".to_string(),
                    status: "pending".to_string(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".to_string(),
                    title: "touch go.fixture.mod.Store".to_string(),
                    status: "pending".to_string(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".to_string(),
                    to: "go.fixture.mod.Store".to_string(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".to_string(),
                    to: "foo/plan.phase-01.task-1".to_string(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The rebuild SUCCEEDS but writes nothing: main's derived index is never
        // rewritten, so it still records the pre-merge HEAD while the merged
        // tree is at the project tip. The implemented-by validation reads that
        // still-present pre-merge graph — the claimed `go.fixture.mod.Store` is
        // there, so it passes — and only the guard's freshness arm can unland
        // the merge.
        let writes_nothing = |_dir: &Path| -> anyhow::Result<()> { Ok(()) };
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&writes_nothing)).expect_err(
            "a rebuild that reports Ok without writing a fresh main graph must not land",
        );
        let err = format!("{err:#}");
        assert!(err.contains("merge is unlanded"), "{err}");
        // The unland is the guard's freshness arm: main's index is stale against
        // the merged HEAD, and the message names the graph plus its differing
        // inputs — NOT the dropped-Language-root arm and NOT spec drift (nothing
        // claimed was dropped, so the implemented-by validation passed).
        assert!(
            err.contains(
                "the post-merge rebuild reported success but main's derived graph is not fresh for the merged HEAD"
            ),
            "the unland must be the guard's freshness arm: {err}"
        );
        assert!(
            err.contains("graph is stale (recorded ") && err.contains("; differing: "),
            "the freshness arm must name the stale graph and its differing inputs: {err}"
        );
        // The stale-graph line names the recorded and current HEADs, while the
        // backlog-blind verdict names the content/authorship inputs among the
        // differing inputs — the raw HEAD sha is never a differing label.
        assert!(
            err.contains("recorded ") && err.contains(", current "),
            "the stale-graph line must name the recorded and current HEADs: {err}"
        );
        assert!(
            err.contains("content key") || err.contains("authored digest"),
            "the differing inputs must name the non-backlog content change: {err}"
        );
        assert!(
            !err.contains("dropped Language root(s)"),
            "the edge/root set is intact, so the Language-subset arm must not fire: {err}"
        );
        assert!(
            !err.contains("spec drift: code FQN"),
            "the claimed code survived, so the implemented-by validation must pass: {err}"
        );

        // Main is back at its pre-merge HEAD: the merge did not land.
        assert_eq!(
            repo.head_sha(),
            pre_merge,
            "main must be reset to the pre-merge commit"
        );
        assert!(repo.is_clean(), "the restored main checkout must be clean");
        assert!(
            !repo
                .root
                .join("apg/layers/requirements/requirement/timer.json")
                .exists(),
            "the merged authored node file must not survive the rollback"
        );
        // The rebuild never wrote, so the pre-merge index still matches the
        // restored HEAD and is KEPT — not discarded as a stale index.
        let main_trans = repo.apg_root().join(specs::TRANS);
        assert!(
            main_trans.join("db.lbug").exists(),
            "main's pre-merge derived index must be kept when it still matches the restored HEAD"
        );
        assert!(
            git::is_fresh(&repo.apg_root()),
            "the kept pre-merge index must be fresh against the restored HEAD"
        );
        assert!(
            !git::is_stale(&repo.apg_root()),
            "the kept pre-merge index must not be stale"
        );
        // Kept means the pre-merge graph: the scanned code is there, and the
        // abandoned merge's authored rows never entered it.
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("go.fixture.mod.Store"),
                "the kept index is the pre-merge scanned graph"
            );
            assert!(
                !db.has_node("requirements.requirement.timer"),
                "the abandoned merge's spec must not appear in the kept pre-merge graph"
            );
            drop(db);
        }
        // The project stays retryable: worktree + branch + branch DB remain.
        assert!(wt.is_dir(), "the worktree must remain for the retry");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo.find_worktree("foo").is_ok(),
            "the worktree must stay registered for the retry"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_ok(),
            "the project branch must stay for the retry"
        );

        // The retried merge, with a real full scan, lands the change-set as
        // exactly one squashed commit and self-cleans: a new commit (never the
        // branch tip) whose single parent is main's pre-retry tip and whose tree
        // is the merged (branch) tree.
        let pre_retry = repo.head_sha();
        let (branch_tip, branch_tree) = {
            let br = git2::Repository::open(&wt).unwrap();
            let tip = br.head().unwrap().peel_to_commit().unwrap();
            (tip.id(), tip.tree_id())
        };
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_retry,
            "the retried merge must advance the default branch one commit"
        );
        assert_ne!(
            main_tip.id(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_retry,
            "the single parent must be main's pre-retry tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(branch_tree).unwrap(),
            "foo",
        );
        assert!(!wt.exists(), "the merged worktree must be removed");
        assert!(
            main_repo.find_worktree("foo").is_err(),
            "the merged worktree must be unregistered"
        );
        assert!(
            main_repo
                .find_branch("foo", git2::BranchType::Local)
                .is_err(),
            "the merged branch must be deleted"
        );
        {
            let _guard = apg::session::RebuildGuard::acquire(&repo.apg_root()).unwrap();
            let db = artifacts::ArtifactDb::open(&repo.apg_root()).unwrap();
            assert!(
                db.has_node("requirements.requirement.timer"),
                "the retried rebuild must land the merged spec"
            );
            assert!(
                db.has_node(format!("{MOD_FQN}.Store").as_str()),
                "the retried rebuild must land the claimed code"
            );
            drop(db);
        }
        assert!(
            !git::is_stale(&repo.apg_root()),
            "main's scan_meta must be fresh after the retried rebuild"
        );
        assert!(
            repo.is_clean(),
            "main must be clean after the retried merge"
        );
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-01 task-9 (e2e): a change-set whose merged tree equals the
    // default branch's tree is refused by TREE equality — the branch tip is a
    // different commit from main's tip, so the commit-id early bail cannot
    // fire, yet the squashed landing would be an empty duplicate commit. The
    // refusal names the "nothing to merge"/already-landed condition, main is
    // untouched, and the project stays retryable: a real branch change then
    // lands as exactly one squashed single-parent commit.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_refuses_a_redundant_landing_by_tree_equality() {
        // Fold every scan (main pre-scan + the branch re-scans + the retried
        // merge's main rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-redundant-landing");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");

        // Main must carry a fresh scan: start seeds the branch from it.
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // Two branch commits that net to nothing: the branch tip differs from
        // main's tip (so the landing's commit-id early bail does NOT fire)
        // while the branch tree equals main's — the redundant-landing shape.
        let seed = testutil::code_payload(MOD, FILE, &["Store"]);
        wt_append_commit(&wt, "code/seed.scan.jsonl", "// churn\n", "branch churn");
        wt_append_commit(&wt, "code/seed.scan.jsonl", &seed, "revert churn");
        let main_tip_before = repo.head_sha();
        let main_tree = {
            let mr = git2::Repository::open(&repo.root).unwrap();
            mr.head().unwrap().peel_to_commit().unwrap().tree_id()
        };
        let (branch_tip_id, branch_tree) = {
            let br = git2::Repository::open(&wt).unwrap();
            let tip = br.head().unwrap().peel_to_commit().unwrap();
            (tip.id(), tip.tree_id())
        };
        assert_ne!(
            branch_tip_id.to_string(),
            main_tip_before,
            "the branch tip must differ from main's tip so the commit-id bail cannot fire"
        );
        assert_eq!(
            branch_tree, main_tree,
            "the branch tip's tree must equal main's tree — the merged tree is main's, nothing to land"
        );

        // Re-scan the branch so its graph is fresh for the churned HEAD, then
        // author the verify-passing plan (a no-op plan: an empty change-set
        // delta has nothing to cover).
        start_scan_locked(&wt).unwrap();
        write_plan(
            &wt_apg,
            "foo",
            &[Record::PlanPhase {
                fqn: "foo/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "D".to_string(),
                status: "pending".to_string(),
                completion: None,
            }],
        )
        .unwrap();
        // The verify gate passes (fresh branch graph, no planned nodes, no
        // feedback, an empty change-set delta), so the refusal below is the
        // landing's tree-equality guard, not an upstream gate.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The merge refuses by tree equality, naming the already-landed
        // condition rather than creating an empty duplicate commit.
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("nothing to merge"), "{msg}");
        assert!(msg.contains("merged tree equals"), "{msg}");
        assert!(msg.contains("already landed"), "{msg}");
        assert!(msg.contains("empty duplicate"), "{msg}");

        // Main is untouched, and the project stays retryable: worktree,
        // branch, registry row and branch DB all survive the refusal.
        assert_eq!(
            repo.head_sha(),
            main_tip_before,
            "a refused redundant merge must not move the default branch"
        );
        assert!(repo.is_clean(), "the main checkout must stay clean");
        assert_project_present(&repo, "foo");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain for the retry"
        );

        // Retryability end to end: a real branch change lands as exactly ONE
        // squashed commit — a new commit (never the branch tip) whose single
        // parent is main's pre-merge tip and whose tree is the merged tree.
        let pre_retry = repo.head_sha();
        wt_append_commit(
            &wt,
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store", "Widget"]),
            "implement Widget",
        );
        start_scan_locked(&wt).unwrap();
        let retry_tree = {
            let br = git2::Repository::open(&wt).unwrap();
            br.head().unwrap().peel_to_commit().unwrap().tree_id()
        };
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();

        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id().to_string(),
            pre_retry,
            "the retried merge must advance the default branch one commit"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id().to_string(),
            pre_retry,
            "the single parent must be main's pre-merge tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &main_tip.tree().unwrap(),
            &main_repo.find_tree(retry_tree).unwrap(),
            "foo",
        );
        assert_project_gone(&repo, "foo");
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-02: `apg project delete <name>` — the abandon path. Every
    // refusal names the actual state + one fix command; success removes the
    // worktree + deletes the branch (commits discarded); never the default
    // branch or the main checkout.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_refuses_invalid_name_and_default_branch() {
        // delete-refuses-unsafe AC-(a) + never-touch-default-branch: an
        // invalid project name and `<name>` equal to the default branch are
        // hard refusals naming the actual state + one fix command.
        let repo = Repo::new("del-invalid");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        let err = project_delete_at(&repo.apg_root(), "bad/name").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a valid project name"), "{msg}");
        assert!(msg.contains("apg project start"), "{msg}");

        let err = project_delete_at(&repo.apg_root(), "main").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("default branch"), "{msg}");
        assert!(msg.contains("never deleted"), "{msg}");

        // Nothing was removed.
        assert!(repo.is_clean(), "refusals must not dirty the main checkout");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_refuses_missing_and_mismatched_projects() {
        // delete-refuses-unsafe AC-(c) and AC-(d): a project that does not
        // exist (no branch), and a leftover branch / mismatched-worktree
        // state, are refused with a manual fix — never guessed.
        let repo = Repo::new("del-missing");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // AC-(c): no branch, no worktree at the fixed location.
        let err = project_delete_at(&repo.apg_root(), "ghost").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("branch `ghost` does not exist"), "{msg}");
        assert!(msg.contains("apg project start ghost"), "{msg}");

        // AC-(d): branch exists but no worktree dir at the fixed location
        // (leftover branch — the state refuse_start already reports).
        let main_repo = git2_repo_test(&repo);
        main_repo
            .branch(
                "leftover",
                &main_repo.head().unwrap().peel_to_commit().unwrap(),
                false,
            )
            .unwrap();
        let err = project_delete_at(&repo.apg_root(), "leftover").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("expected worktree"), "{msg}");
        assert!(msg.contains("apg project start leftover"), "{msg}");
        assert!(
            main_repo
                .find_branch("leftover", git2::BranchType::Local)
                .is_ok(),
            "a refused delete must leave the leftover branch in place"
        );

        // AC-(d): worktree dir exists but hosts a DIFFERENT branch (a
        // mismatched-worktree state). Start project `first`, then check out a
        // different branch inside its worktree so the worktree at the fixed
        // location for `first` holds `injected` instead.
        let wt_first = repo.start_project("first");
        let wt_repo = git2::Repository::open(&wt_first).unwrap();
        wt_repo
            .branch(
                "injected",
                &wt_repo.head().unwrap().peel_to_commit().unwrap(),
                false,
            )
            .unwrap();
        wt_repo.set_head("refs/heads/injected").unwrap();
        wt_repo
            .checkout_head(Some(&mut git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        let err = project_delete_at(&repo.apg_root(), "first").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("not branch `first`'s worktree"),
            "the mismatched-worktree refusal must name the actual state: {msg}"
        );
        assert!(msg.contains("never guessed"), "{msg}");
        assert_project_present(&repo, "first");
        assert!(
            repo.is_clean(),
            "the refusal must leave the main checkout clean"
        );
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_refuses_dirty_worktree_naming_commit_or_stash() {
        // delete-refuses-unsafe AC-(e): a project worktree with tracked
        // uncommitted changes is refused (commit/stash first).
        let repo = Repo::new("del-dirty");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let wt = repo.start_project("dirty");
        // A tracked uncommitted change: modify a committed file, do not commit.
        let p = wt.join("code/seed.scan.jsonl");
        let cur = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, format!("{cur}\n// dirty\n")).unwrap();

        let err = project_delete_at(&repo.apg_root(), "dirty").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("tracked uncommitted changes"), "{msg}");
        assert!(msg.contains("commit or stash"), "{msg}");
        assert_project_present(&repo, "dirty");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_abandons_an_unmerged_project() {
        // delete-subcommand AC-(b)/(c): delete is the abandon path — it
        // removes the worktree at <main>/apg/.worktrees/<name> and deletes
        // the branch, discarding the branch's unmerged commits; the default
        // branch and the main checkout are untouched.
        let repo = Repo::new("del-success");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let wt = repo.start_project("abandon");
        // Seed the worktree's branch graph (a started project has a DB).
        testutil::scan_checkout(&wt).unwrap();
        // Make the project's branch DIVERGE from default (unmerged by design):
        // a committed project change that delete will discard.
        wt_append_commit(&wt, "code/extra.txt", "unmerged work\n", "project work");
        let main_tip_before = repo.head_sha();
        let main_repo = git2_repo_test(&repo);

        project_delete_at(&repo.apg_root(), "abandon").unwrap();

        // The project is gone: worktree unregistered + dir removed, branch
        // deleted (its unmerged commits discarded).
        assert_project_gone(&repo, "abandon");
        assert!(!wt.exists(), "the abandoned worktree dir must be removed");
        // The default branch and the main checkout survive untouched.
        assert_eq!(repo.head_sha(), main_tip_before, "main must not move");
        assert!(
            main_repo
                .find_branch("main", git2::BranchType::Local)
                .is_ok(),
            "the default branch must survive delete"
        );
        assert!(
            main_repo.head().unwrap().shorthand() == Some("main"),
            "the main checkout must stay on the default branch"
        );
        assert!(repo.is_clean(), "the main checkout must stay clean");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn delete_refuses_when_branch_is_main_checkouts_current() {
        // delete-refuses-unsafe AC-(b): a branch that is the main checkout's
        // current branch is refused (nothing to delete from here) — the
        // branch-without-worktree bootstrap state. origin/HEAD pins the
        // default to `main` while the main checkout holds `current` (like a
        // real remote-backed repo), so the refusal is the current-branch
        // refusal, not the default-branch one.
        let repo = Repo::new("del-current");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let main_repo = git2_repo_test(&repo);
        let head = main_repo.head().unwrap().peel_to_commit().unwrap();
        main_repo
            .reference("refs/remotes/origin/main", head.id(), true, "origin main")
            .unwrap();
        main_repo
            .reference_symbolic(
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
                true,
                "origin head",
            )
            .unwrap();
        main_repo.branch("current", &head, false).unwrap();
        main_repo.set_head("refs/heads/current").unwrap();
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        main_repo.checkout_head(Some(&mut checkout)).unwrap();

        let err = project_delete_at(&repo.apg_root(), "current").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("main checkout's current branch"), "{msg}");
        assert!(msg.contains("git checkout main"), "{msg}");
        assert!(
            main_repo
                .find_branch("current", git2::BranchType::Local)
                .is_ok(),
            "a refused delete must leave the current branch in place"
        );
        testutil::remove(&repo);
    }

    /// A durable write holds the branch worktree's blocking lock for its whole
    /// critical section (the node-file write, the one commit and the
    /// projection), and `project delete` takes the same lock before it removes
    /// anything: delete queues behind an in-flight write instead of racing it,
    /// then removes the settled project.
    ///
    /// Deterministic inverse hold: this process holds the cross-process
    /// `specs.lock` flock (the one a durable write holds) while a separate
    /// `apg project delete` child is spawned from the main checkout. A delete
    /// that did not take the lock would exit immediately; blocking on the flock
    /// is what proves it queues behind a write. Once released, the delete
    /// completes and leaves nothing behind.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/spec flock/spawned apg); run via cargo test-e2e"]
    fn delete_waits_for_a_write_under_the_blocking_lock() {
        let repo = Repo::new("del-lock-wait");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let wt = repo.start_project("live");
        // The started project's branch DB — the state a durable write mutates.
        testutil::scan_checkout(&wt).unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let home = repo.root.join("home");

        let hold = artifacts::acquire_spec_lock(&wt_apg).unwrap();
        let started = std::time::Instant::now();
        let mut child = testutil::ApgCommand::new(&["project", "delete", "live"])
            .cwd(&repo.root)
            .env("HOME", home.to_str().unwrap())
            .spawn();
        let mut exited_while_held = false;
        loop {
            if child.try_wait().unwrap().is_some() {
                exited_while_held = true;
                break;
            }
            if started.elapsed() >= std::time::Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let held_for = started.elapsed();
        // Nothing was removed while the write's critical section ran.
        assert_project_present(&repo, "live");
        drop(hold);
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !exited_while_held,
            "the delete must queue on the held write lock, not exit while it is held \
             (observed after {held_for:?}): {stderr}"
        );
        assert!(
            out.status.success(),
            "the released delete must succeed: {stderr}"
        );
        // Delete removed the settled project: worktree, branch and directory.
        assert_project_gone(&repo, "live");
        assert!(!wt.exists(), "the deleted worktree dir must be removed");

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-04 (e2e): `apg project delete <name> --dump-log` prints the
    // worktree's in-flight change-set events (one JSON object per line,
    // ascending seq) to stdout BEFORE the `Deleted project` summary and before
    // the worktree/branch are removed; the flag is opt-in, and a missing or
    // empty store prints nothing (and never errors).
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/spawned apg); run via cargo test-e2e"]
    fn delete_dumps_the_change_set_log_before_the_summary() {
        let repo = Repo::new("del-dump-log");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let wt = repo.start_project("dumped");
        let wt_apg = wt.join(specs::LAYOUT);

        // Seed the branch worktree's in-flight log with two events, then drop
        // the write handle before the spawned delete opens it read-only.
        let expected = {
            let store = StampStore::create(&wt_apg).unwrap();
            record_event(
                &store,
                &StampEvent::StampIssued {
                    sha: repo.head_sha(),
                    name: "sign-off".into(),
                    signer: "alice".into(),
                },
            )
            .unwrap();
            record_event(
                &store,
                &StampEvent::FeedbackOpened {
                    sha: repo.head_sha(),
                    feedback: "dumped/feedback-1".into(),
                },
            )
            .unwrap();
            serialise_log(&store.events().unwrap())
        };

        let out = spawn_project_delete(&repo, "dumped", true);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "delete --dump-log must succeed: {stderr}"
        );

        // The event lines precede the `Deleted project` summary.
        let lines: Vec<&str> = stdout.lines().collect();
        let summary = lines
            .iter()
            .position(|l| l.starts_with("Deleted project `dumped`"))
            .unwrap_or_else(|| panic!("the Deleted project summary is missing: {stdout}"));
        let event_lines = &lines[..summary];
        // Exactly the seeded events, one JSON object per line, before the
        // summary.
        let rendered: String = event_lines.iter().map(|l| format!("{l}\n")).collect();
        assert_eq!(
            rendered, expected,
            "stdout event lines are the seeded log, before the summary: {stdout}"
        );
        // Ascending seq, each line one JSON object, fields preserved.
        let seqs: Vec<u64> = event_lines
            .iter()
            .map(|l| {
                let v: serde_json::Value = serde_json::from_str(l)
                    .unwrap_or_else(|e| panic!("event line is one JSON object `{l}`: {e}"));
                v["seq"]
                    .as_u64()
                    .unwrap_or_else(|| panic!("event line carries a seq: `{l}`"))
            })
            .collect();
        assert_eq!(
            seqs,
            vec![1, 2],
            "events are in ascending seq order: {stdout}"
        );
        assert!(
            event_lines[0].contains("\"kind\":\"stamp-issued\"")
                && event_lines[0].contains("\"name\":\"sign-off\"")
                && event_lines[0].contains("\"signer\":\"alice\""),
            "the stamp-issued event is preserved: {stdout}"
        );
        assert!(
            event_lines[1].contains("\"kind\":\"feedback-opened\"")
                && event_lines[1].contains("\"feedback\":\"dumped/feedback-1\""),
            "the feedback-opened event is preserved: {stdout}"
        );

        // The worktree and branch are removed afterwards.
        assert_project_gone(&repo, "dumped");
        assert!(!wt.exists(), "the deleted worktree dir must be removed");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/spawned apg); run via cargo test-e2e"]
    fn delete_without_the_dump_flag_prints_no_event_lines() {
        let repo = Repo::new("del-no-dump");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        let wt = repo.start_project("quiet");
        // A store WITH events that must stay silent without the flag.
        {
            let store = StampStore::create(&wt.join(specs::LAYOUT)).unwrap();
            record_event(
                &store,
                &StampEvent::StampIssued {
                    sha: repo.head_sha(),
                    name: "sign-off".into(),
                    signer: "alice".into(),
                },
            )
            .unwrap();
        }

        let out = spawn_project_delete(&repo, "quiet", false);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "plain delete must succeed: {stderr}");
        assert!(
            stdout.contains("Deleted project `quiet`"),
            "the summary is still printed: {stdout}"
        );
        assert!(
            !stdout.contains("\"kind\":\"stamp-issued\"")
                && !stdout.lines().any(|l| l.trim_start().starts_with('{')),
            "no event lines appear without --dump-log: {stdout}"
        );
        assert_project_gone(&repo, "quiet");
        assert!(!wt.exists(), "the deleted worktree dir must be removed");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/spawned apg); run via cargo test-e2e"]
    fn delete_dump_log_with_a_missing_or_empty_store_prints_nothing() {
        let repo = Repo::new("del-dump-empty");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");

        // A project whose worktree never created a stamp store: `--dump-log`
        // finds nothing to open and prints no events (and no error).
        let wt_missing = repo.start_project("missing");
        let out = spawn_project_delete(&repo, "missing", true);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "a missing store must not error: {stderr}"
        );
        assert!(stdout.contains("Deleted project `missing`"), "{stdout}");
        assert!(
            !stdout.lines().any(|l| l.trim_start().starts_with('{')),
            "a missing store prints no event lines: {stdout}"
        );
        assert_project_gone(&repo, "missing");
        assert!(
            !wt_missing.exists(),
            "the deleted worktree dir must be removed"
        );

        // A project with an empty store (created, no events appended): the same
        // no-output, no-error outcome.
        let wt_empty = repo.start_project("empty");
        let _ = StampStore::create(&wt_empty.join(specs::LAYOUT)).unwrap();
        let out = spawn_project_delete(&repo, "empty", true);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "an empty store must not error: {stderr}"
        );
        assert!(stdout.contains("Deleted project `empty`"), "{stdout}");
        assert_eq!(
            stdout.lines().count(),
            1,
            "an empty store prints only the summary: {stdout}"
        );
        assert_project_gone(&repo, "empty");
        assert!(
            !wt_empty.exists(),
            "the deleted worktree dir must be removed"
        );

        testutil::remove(&repo);
    }

    /// A SPEC-ONLY `apg project
    /// merge` — no code change at all — must land the merged authored
    /// node/edge rows in main's `db.lbug`: the rebuild's one landing artifact,
    /// and the query index every later read resolves against.
    ///
    /// `project start` seeds the branch DB from main's scan; the branch then
    /// authors a durable requirement + service + `driven-by`
    /// edge with write-then-durable writes — each `apg node`/`apg edge`
    /// invocation applies the change to the live session's held DB at once and
    /// queues its durable step (node files under `apg/layers/**`, one git
    /// commit, Scan-row refresh); `--durable` makes it return only after that
    /// step completes — a SPEC-ONLY change,
    /// with NO worktree scan, so the branch DB still matches main's seed
    /// content identity. Merging lands the change-set as exactly one squashed
    /// commit on main (single parent = main's pre-merge tip, tree = the merged
    /// tree); its rebuild is the one full-store assembly over the merged tree,
    /// assembling every row of the branch's `apg/layers/**` model into main's
    /// database. (The retired splice path applied only the code delta, wrote no
    /// authored/transient row, and stamped the merged HEAD.)
    ///
    /// The assertions below compare that database against the branch's own
    /// durable snapshot — database-side equality, with nothing compared against
    /// an export.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/node files/db.lbug); run via cargo test-e2e"]
    fn merge_spec_only_lands_authored_rows_in_main_db() {
        let req_fqn = "requirements.requirement.timer";
        let svc_fqn = "domain.service.tick-svc";

        // A real scratch git repo with Go sources + a versioned `apg/` layout,
        // driven by the REAL candidate binary (the frontends resolve relative
        // to the spawned binary, so the whole pipeline is genuinely exercised).
        let (base, repo_dir, home) = warm_scratch("spec-only-merge");
        seed_start_item_at(&repo_dir, "spec-only");

        // Main must carry a fresh scan: `project start` seeds the branch DB
        // from it, AND the full scan records the SHARED content-addressed store
        // that the merge rebuild's full-store assembly reads its recorded facts
        // from.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        // start -> worktree + branch + branch DB copied from main's scan.
        let start = warm_run(&repo_dir, &home, &["project", "start", "spec-only"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir
            .join(specs::LAYOUT)
            .join(".worktrees")
            .join("spec-only");
        let wt_apg = wt.join(specs::LAYOUT);
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "start must seed the branch db.lbug"
        );

        // Author the durable authored nodes + edges with write-then-durable
        // writes: each `apg node`/`apg edge` invocation sends its validated
        // change to the live session, which applies it to its held DB at once
        // and queues its durable step (node files, one git commit, Scan-row
        // refresh); `--durable` makes the invocation return only after that
        // step completes, so the next write's gate sees the landed node files.
        // SPEC-ONLY: no code edit and NO worktree scan follows, so the branch
        // DB stays at main's seed content identity.
        //
        // The phase-2 write gate: every invocation needs the predecessor the
        // preceding write staled (a requirements write stales the
        // `review:requirements` the next domain write needs, a domain write the
        // `review:domain` a solution write needs), so the seam runs over the
        // branch's own `spec-only` row immediately before each one. It appends
        // to the transient `.trans/stamp.redb` alone — no commit and no scan —
        // so the seed content identity and the commit count below are untouched.
        let stamp = || testutil::issue_plan_stamps(&wt_apg, "spec-only").unwrap();
        stamp();
        let add_req = warm_run(
            &wt,
            &home,
            &[
                "node",
                "add",
                "requirements",
                "requirement",
                "timer",
                "--body",
                "A workitem can be started",
                "--property",
                "id=R1",
                "--durable",
            ],
        );
        assert!(
            add_req.status.success(),
            "node add requirement: {}",
            String::from_utf8_lossy(&add_req.stderr)
        );
        stamp();
        let add_svc = warm_run(
            &wt,
            &home,
            &[
                "node",
                "add",
                "domain",
                "service",
                "tick-svc",
                "--body",
                "One tick",
                "--durable",
            ],
        );
        assert!(
            add_svc.status.success(),
            "node add service: {}",
            String::from_utf8_lossy(&add_svc.stderr)
        );
        stamp();
        let add_edge = warm_run(
            &wt,
            &home,
            &["edge", "add", "driven-by", svc_fqn, req_fqn, "--durable"],
        );
        assert!(
            add_edge.status.success(),
            "edge add: {}",
            String::from_utf8_lossy(&add_edge.stderr)
        );
        // Keep the model whole-model-valid (SPEC §8.1): the new Requirement is
        // rooted by a Stakeholder, and the new Service is owned by a leaf Group.
        for args in [
            vec![
                "node",
                "add",
                "requirements",
                "stakeholder",
                "owner",
                "--body",
                "the owner",
                "--durable",
            ],
            vec![
                "node",
                "add",
                "domain",
                "group",
                "billing",
                "--body",
                "the billing group",
                "--durable",
            ],
            vec![
                "edge",
                "add",
                "requires",
                "requirements.stakeholder.owner",
                req_fqn,
                "--durable",
            ],
            vec![
                "edge",
                "add",
                "contains",
                "domain.group.billing",
                svc_fqn,
                "--durable",
            ],
            vec![
                "node",
                "add",
                "solution",
                "component",
                "tick-cmp",
                "--body",
                "tick component",
                "--durable",
            ],
            vec![
                "node",
                "add",
                "solution",
                "role",
                "tick-role",
                "--property",
                "applies-to=component",
                "--durable",
            ],
            vec![
                "edge",
                "add",
                "realises",
                "solution.component.tick-cmp",
                svc_fqn,
                "--durable",
            ],
            vec![
                "edge",
                "add",
                "is-role",
                "solution.component.tick-cmp",
                "solution.role.tick-role",
                "--durable",
            ],
            vec![
                "edge",
                "add",
                "implemented-by",
                "solution.component.tick-cmp",
                "go.scratch/a.A",
                "--durable",
            ],
        ] {
            stamp();
            let argv: Vec<&str> = args.clone();
            let out = warm_run(&wt, &home, &argv);
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // Every `--durable` write above returned only after its own durable step
        // completed: the node files are on disk, its single commit landed, and
        // the branch DB projects them, with no session to save or end.

        // A minimal transient plan that passes `apg plan verify` with NO
        // planned node: one phase plus a `modifies` task that touches the
        // component's `implemented-by` code FQN — the coverage obligation the
        // spec-only delta creates — so the verify gate has nothing to block
        // on.
        let plan_records = vec![
            Record::PlanPhase {
                fqn: "spec-only/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "the merged spec".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "spec-only/plan.phase-01.task-1".into(),
                title: "touch go.scratch/a.A".into(),
                status: "pending".into(),
            },
            Record::StructModify {
                from: "spec-only/plan.phase-01.task-1".into(),
                to: "go.scratch/a.A".into(),
            },
            Record::Contains {
                from: "spec-only/plan.phase-01".into(),
                to: "spec-only/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
        ];
        write_plan(&wt_apg, "spec-only", &plan_records).unwrap();
        testutil::issue_plan_stamps(&wt_apg, "spec-only").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "spec-only").unwrap();

        // Snapshot the branch's durable authored model BEFORE the merge — the
        // merge self-cleans the worktree, so `apg/layers/**` must be read now.
        // These are exactly the rows the unconditional full-load rebuild must
        // assemble into main's database; every one is asserted after the merge.
        let authored = layers::read_existing_nodes(&wt_apg).unwrap();
        assert!(
            !authored.is_empty(),
            "the branch must carry the authored model to merge"
        );

        // Merge from the main checkout through the candidate binary's CLI: the
        // child runs the main rebuild in-process (`real_scan` -> `cmd_scan
        // --force`), where RebuildGuard::acquire is reentrant for the same
        // canonical root and the child resolves the staged frontends. The
        // rebuild is the one full-store assembly over the merged tree, so it
        // must include the merged authored rows. (An in-process
        // `project_merge_at` rebuild seam that spawns a child `apg scan .`
        // cannot run: the parent holds main's session.lock and specs.lock
        // across the rebuild closure.)
        let merge = warm_run(&repo_dir, &home, &["project", "merge", "spec-only"]);
        assert!(
            merge.status.success(),
            "project merge: {}{}",
            String::from_utf8_lossy(&merge.stdout),
            String::from_utf8_lossy(&merge.stderr)
        );

        // THE ASSERTION THAT ISOLATES THE DEFECT: main's `db.lbug` ITSELF (the
        // query index the rebuild assembles) must carry every merged authored
        // node and edge row exactly as the full-store assembly renders it from
        // `apg/layers/**`. (The retired splice path applied only the code delta
        // and left the database without them.)
        let main_apg = repo_dir.join(specs::LAYOUT);
        // Read-only: the merge's post-rebuild validation span leaves a live
        // main session holding main's db.lbug read-write (read-only opens take
        // no lock).
        let db = artifacts::ArtifactDb::open_read_only(&main_apg).unwrap();
        assert!(
            db.has_node(req_fqn),
            "main's db.lbug must carry the merged authored requirement"
        );
        assert!(
            db.has_node(svc_fqn),
            "main's db.lbug must carry the merged authored service"
        );
        let count = |q: &str| -> i64 {
            db.q(q)
                .unwrap()
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .parse()
                .unwrap_or(0)
        };
        // The authored edge kind's DB rel table (`apg/layers/**` kind → the
        // table the rebuild loads it into); an unexpected kind fails loudly
        // rather than silently skipping a row.
        let rel_table = |kind: &str| -> &'static str {
            match kind {
                "contains" => "Contains",
                "requires" => "Requires",
                "driven-by" => "DrivenBy",
                "realises" => "Realises",
                "is-role" => "IsRole",
                "implemented-by" => "SpecImplementedBy",
                "applies-to" => "AppliesTo",
                "calls" => "Calls",
                "publishes" => "Publishes",
                "subscribes" => "Subscribes",
                "reads" => "Reads",
                "writes" => "Writes",
                "uses" => "Uses",
                "represents" => "Represents",
                "details" => "Details",
                other => panic!("unknown authored edge kind `{other}`"),
            }
        };
        assert_eq!(
            count(&format!(
                "MATCH (:Service {{fqn: '{svc_fqn}'}})-[:DrivenBy]->(:Requirement {{fqn: '{req_fqn}'}}) RETURN count(*)"
            )),
            1,
            "main's db.lbug must carry the merged authored driven-by edge"
        );
        // DATABASE-SIDE EQUALITY: every node in the branch's durable snapshot
        // resolves in main's database, and every authored out edge exists there
        // exactly once — the merged rows exactly as the full-load rebuild
        // assembles them.
        for node in &authored {
            let fqn = format!("{}.{}.{}", node.layer, node.node_type, node.name);
            assert!(
                db.has_node(&fqn),
                "main's db.lbug must carry every merged authored node; `{fqn}` is missing"
            );
            for edge in &node.out {
                let table = rel_table(&edge.kind);
                assert_eq!(
                    count(&format!(
                        "MATCH (a)-[r:{table}]->(b) WHERE a.fqn = {} AND b.fqn = {} RETURN count(*)",
                        artifacts::lit(&fqn),
                        artifacts::lit(&edge.target)
                    )),
                    1,
                    "main's db.lbug must carry the merged `{}` edge `{fqn}` -> `{}` exactly once",
                    edge.kind,
                    edge.target
                );
            }
        }
        drop(db);

        // A subsequent scan must not MASK the loss: the rebuilt graph is
        // stamped for the merged HEAD, so an `apg scan` fast-paths as fresh.
        // The database must still carry the merged authored rows after the
        // re-scan.
        let rescan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            rescan.status.success(),
            "post-merge re-scan: {}",
            String::from_utf8_lossy(&rescan.stderr)
        );
        let db = artifacts::ArtifactDb::open_read_only(&main_apg).unwrap();
        assert!(
            db.has_node(req_fqn),
            "a subsequent scan must not mask the authored-row loss"
        );
        assert!(
            db.has_node(svc_fqn),
            "a subsequent scan must not mask the authored service loss"
        );
        let count = |q: &str| -> i64 {
            db.q(q)
                .unwrap()
                .lines()
                .last()
                .unwrap_or_default()
                .trim()
                .parse()
                .unwrap_or(0)
        };
        assert_eq!(
            count(&format!(
                "MATCH (:Service {{fqn: '{svc_fqn}'}})-[:DrivenBy]->(:Requirement {{fqn: '{req_fqn}'}}) RETURN count(*)"
            )),
            1,
            "a subsequent scan must not mask the merged authored driven-by edge"
        );
        drop(db);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The MINIMAL success run of the project lifecycle
    /// SPAWNED from the main checkout's CLI — `apg project start` exits 0 and
    /// creates the worktree, branch and branch DB; after exactly one branch
    /// commit (a whole-model-valid spec plus a verify-passing plan: one phase
    /// with one task over the implemented-by target),
    /// `apg project merge` exits 0 and lands the change-set as exactly one
    /// squashed commit on the default branch (single parent = the pre-merge
    /// tip, tree = the branch tree). No session/mutate/realize/resolve
    /// lifecycle; the verify
    /// gate's refusal halves are pinned separately from the merge round trip.
    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/db.lbug/git/spawned apg); run via cargo test-e2e"]
    fn project_start_and_merge_from_the_main_cli_succeed() {
        let (base, repo_dir, home) = warm_scratch("merge-cli");
        seed_start_item_at(&repo_dir, "mini");

        // Main must carry a fresh scan: `project start` seeds the branch DB
        // from it, and the merge rebuild re-scans main.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        // `apg project start` from the MAIN checkout's CLI.
        let start = warm_run(&repo_dir, &home, &["project", "start", "mini"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("mini");
        let wt_apg = wt.join(specs::LAYOUT);
        let main_repo = git2::Repository::open(&repo_dir).unwrap();
        assert!(
            main_repo
                .find_branch("mini", git2::BranchType::Local)
                .is_ok(),
            "start must create the project branch"
        );
        assert!(
            main_repo.find_worktree("mini").is_ok(),
            "start must register the worktree"
        );
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "start must seed the branch db.lbug"
        );

        // One branch commit: a whole-model-valid spec whose Component claims a
        // real scanned-code `implemented-by` target (`go.scratch/a.A`, the warm
        // fixture's `type A struct`), written through the node-file funnel.
        write_spec_node(&wt_apg, "mini", "go.scratch/a.A");

        // The verify-passing plan: one phase with one `modifies` task touching
        // the implemented-by target. The transient store never commits.
        write_plan(
            &wt_apg,
            "mini",
            &[
                Record::PlanPhase {
                    fqn: "mini/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the landed spec".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "mini/plan.phase-01.task-1".into(),
                    title: "touch go.scratch/a.A".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "mini/plan.phase-01.task-1".into(),
                    to: "go.scratch/a.A".into(),
                },
                Record::Contains {
                    from: "mini/plan.phase-01".into(),
                    to: "mini/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();

        // The branch is exactly one commit beyond the default branch.
        let main_tip = main_repo.head().unwrap().peel_to_commit().unwrap();
        let pre_merge = main_tip.id().to_string();
        let branch_tip = main_repo
            .find_branch("mini", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap();
        let branch_tree = branch_tip.tree_id();
        assert_eq!(
            main_repo
                .merge_base(main_tip.id(), branch_tip.id())
                .unwrap(),
            main_tip.id(),
            "the branch must sit directly on the default branch"
        );
        let mut walk = main_repo.revwalk().unwrap();
        walk.push(branch_tip.id()).unwrap();
        walk.hide(main_tip.id()).unwrap();
        assert_eq!(
            walk.count(),
            1,
            "the phase authors exactly one branch commit"
        );

        // `apg project merge` from the MAIN checkout's CLI: verify gate ->
        // one squashed commit on main -> main rebuild -> self-cleanup. It takes the branch
        // worktree's blocking lock before its verify read, so it queues behind
        // an in-flight durable write's critical section instead of reading a
        // half-written branch graph: hold that lock here and the merge must not
        // exit while it is held, then complete once it is released.
        testutil::issue_plan_stamps(&wt_apg, "mini").unwrap();
        let hold = artifacts::acquire_spec_lock(&wt_apg).unwrap();
        let started = std::time::Instant::now();
        let mut merge = testutil::ApgCommand::new(&["project", "merge", "mini"])
            .cwd(&repo_dir)
            .env("HOME", &home.to_string_lossy())
            .spawn();
        let mut exited_while_held = false;
        loop {
            if merge.try_wait().unwrap().is_some() {
                exited_while_held = true;
                break;
            }
            if started.elapsed() >= std::time::Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let held_for = started.elapsed();
        drop(hold);
        let merge = merge.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&merge.stderr);
        assert!(
            !exited_while_held,
            "the merge must queue on the held write lock, not exit while it is held \
             (observed after {held_for:?}): {stderr}"
        );
        assert!(merge.status.success(), "project merge: {stderr}");
        let after = git2::Repository::open(&repo_dir).unwrap();
        let landed = after.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            landed.id().to_string(),
            pre_merge,
            "main must advance one commit beyond its pre-merge tip"
        );
        assert_ne!(
            landed.id(),
            branch_tip.id(),
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            landed.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            landed.parent(0).unwrap().id().to_string(),
            pre_merge,
            "the single parent must be main's pre-merge tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &landed.tree().unwrap(),
            &after.find_tree(branch_tree).unwrap(),
            "mini",
        );
        assert!(
            !wt.exists(),
            "the merged project's worktree must be removed"
        );
        assert!(
            after.find_branch("mini", git2::BranchType::Local).is_err(),
            "the merged project's branch must be deleted"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg project sync <name>` brings a branch that is both behind and ahead
    /// of the default branch current: from the main checkout's CLI it rebases
    /// the branch onto the default tip inside its worktree, re-scans the branch
    /// graph, and re-verifies its plan — while the default branch is never
    /// moved. The branch ends up rebased onto main carrying both sides' files.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/rebase/scan/spawned apg); run via cargo test-e2e"]
    fn project_sync_rebases_a_behind_branch() {
        // The versioned `apg/` layout `apg init` scaffolds plus real Go
        // sources, driven by the REAL candidate binary — the same fixture the
        // CLI merge test above uses.
        let (base, repo_dir, home) = warm_scratch("sync");
        seed_start_item_at(&repo_dir, "mini");

        // Main must carry a fresh scan: `project start` seeds the branch graph
        // from it.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "mini"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("mini");
        let wt_apg = wt.join(specs::LAYOUT);

        let main_repo = git2::Repository::open(&repo_dir).unwrap();
        let start_tip = main_repo.head().unwrap().peel_to_commit().unwrap();

        // A durable spec delta on the branch: a whole-model-valid requirement
        // spine whose Component claims a real scanned-code `implemented-by`
        // target (`go.scratch/a.A`, the warm fixture's `type A struct`), written
        // through the node-file funnel. The sync's post-rebase re-verify then
        // exercises the real change-set coverage path against this branch delta.
        write_spec_node(&wt_apg, "mini", "go.scratch/a.A");

        // A minimal verify-passing plan, authored in the branch's transient
        // store (`.trans` never commits) — the same plan shape the merge e2e
        // fixtures write; the sync's re-verify runs this plan's gate.
        write_plan(
            &wt_apg,
            "mini",
            &[
                Record::PlanPhase {
                    fqn: "mini/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the synced change-set".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "mini/plan.phase-01.task-1".into(),
                    title: "touch go.scratch/a.A".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "mini/plan.phase-01.task-1".into(),
                    to: "go.scratch/a.A".into(),
                },
                Record::Contains {
                    from: "mini/plan.phase-01".into(),
                    to: "mini/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();

        // The sync re-verifies the rebased branch graph against this plan, so
        // stamp it here: the sha folds content the rebase replays unchanged.
        testutil::issue_plan_stamps(&wt_apg, "mini").unwrap();

        // A branch-only file commit on top of the spec delta: the branch is now
        // ahead of the default by both.
        std::fs::write(wt.join("branch-only.txt"), "branch change\n").unwrap();
        let branch_before = wt_commit(&wt, &["branch-only.txt"], "branch-only change");

        // One main-only commit on the default branch: the branch is now also
        // behind by one.
        std::fs::write(repo_dir.join("main-only.txt"), "main change\n").unwrap();
        wt_commit(&repo_dir, &["main-only.txt"], "main-only change");
        let main_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        assert_ne!(
            main_before.to_string(),
            start_tip.id().to_string(),
            "the main-only commit must advance the default branch"
        );

        // The branch graph is read through the candidate binary from inside the
        // worktree (walk-up discovery finds the worktree's own `db.lbug`).
        let branch_scan_sha = |wt: &Path| -> String {
            let out = warm_run(wt, &home, &["query", "MATCH (s:Scan) RETURN s.git_sha"]);
            assert!(
                out.status.success(),
                "read the branch Scan row: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .last()
                .map(|l| l.trim().to_string())
                .unwrap_or_default()
        };
        let seeded_sha = branch_scan_sha(&wt);

        // `apg project sync` from the MAIN checkout's CLI.
        let sync = warm_run(&repo_dir, &home, &["project", "sync", "mini"]);
        assert!(
            sync.status.success(),
            "project sync: {}",
            String::from_utf8_lossy(&sync.stderr)
        );
        assert!(
            String::from_utf8_lossy(&sync.stdout).contains("synced with the default branch"),
            "a rebased sync must print the rebased success line: {}",
            String::from_utf8_lossy(&sync.stdout)
        );

        // The default branch is untouched at its pre-sync tip.
        let after = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            after.head().unwrap().peel_to_commit().unwrap().id(),
            main_before,
            "sync must never move the default branch"
        );

        // The branch head is a NEW commit rebased onto (with its single parent
        // as) the default tip — the default tip is an ancestor — and the old
        // branch tip is no longer the head.
        let branch_after = after
            .find_branch("mini", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap();
        let branch_after_sha = branch_after.id().to_string();
        assert_ne!(
            branch_after_sha, branch_before,
            "the rebase must rewrite the branch history"
        );
        assert_eq!(
            branch_after.parent_count(),
            1,
            "the rebased branch head has a single parent"
        );
        // The rebased branch roots directly on the default tip: follow the
        // single-parent chain to the oldest rebased commit and check its
        // parent (the spec delta and the file change are both rebased commits).
        let mut oldest = branch_after.clone();
        while oldest.parent_count() != 0 && oldest.parent(0).unwrap().id() != main_before {
            oldest = oldest.parent(0).unwrap();
        }
        assert_eq!(
            oldest.parent(0).unwrap().id(),
            main_before,
            "the rebased branch sits directly on the default tip"
        );
        assert_eq!(
            after.merge_base(branch_after.id(), main_before).unwrap(),
            main_before,
            "the default tip must be an ancestor of the branch head"
        );

        // Both sides' files survive the rebase, in the head tree and worktree.
        let tree = branch_after.tree().unwrap();
        for rel in ["branch-only.txt", "main-only.txt"] {
            assert!(
                tree.get_path(Path::new(rel)).is_ok(),
                "the rebased head must carry `{rel}`"
            );
            assert!(wt.join(rel).exists(), "the worktree must carry `{rel}`");
        }

        // The branch graph was re-scanned: its Scan row is re-anchored to the
        // new branch head. The plan re-verifies against that fresh graph — which
        // the sync itself already ran, so a green explicit verify agrees.
        assert_ne!(
            seeded_sha, branch_after_sha,
            "the pre-sync branch graph must not already be on the rebased head"
        );
        assert_eq!(
            branch_scan_sha(&wt),
            branch_after_sha,
            "the sync must re-scan the branch graph onto the rebased head"
        );
        let verify = warm_run(&wt, &home, &["plan", "verify", "mini"]);
        assert!(
            verify.status.success(),
            "the synced branch's plan must verify: {}",
            String::from_utf8_lossy(&verify.stderr)
        );
        assert!(
            String::from_utf8_lossy(&verify.stdout).contains("Verify gate passed for mini"),
            "the synced branch's plan must pass the gate: {}",
            String::from_utf8_lossy(&verify.stdout)
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg project sync <name>` on a **current** branch (its merge-base
    /// already equals the default tip) is a true no-op: from the main
    /// checkout's CLI it succeeds but moves no ref, creates no commit, and does
    /// not re-scan the branch graph.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/rebase/scan/spawned apg); run via cargo test-e2e"]
    fn project_sync_no_ops_when_current() {
        // The same fixture task-7's behind-branch sync test uses: the
        // versioned `apg/` layout plus real Go sources, driven by the REAL
        // candidate binary.
        let (base, repo_dir, home) = warm_scratch("sync-current");
        seed_start_item_at(&repo_dir, "mini");

        // Main must carry a fresh scan: `project start` seeds the branch graph
        // from it.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "mini"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("mini");

        let main_repo = git2::Repository::open(&repo_dir).unwrap();
        let default_before = main_repo.head().unwrap().peel_to_commit().unwrap().id();

        // One branch-only commit on top of the default tip: the branch is ahead
        // but its merge-base is exactly the default tip, so it is current —
        // there is nothing to rebase.
        std::fs::write(wt.join("branch-only.txt"), "branch change\n").unwrap();
        let branch_before = wt_commit(&wt, &["branch-only.txt"], "branch-only change");
        let branch_before_oid = git2::Oid::from_str(&branch_before).unwrap();
        assert_eq!(
            main_repo
                .merge_base(branch_before_oid, default_before)
                .unwrap(),
            default_before,
            "the branch must sit directly on the default tip (current)"
        );

        // Scan the branch worktree **after** the branch-only commit, so the
        // branch graph's `Scan.git_sha` is the branch head itself — not the
        // seed sha copied from main's scan at `project start`.
        let branch_scan = warm_run(&wt, &home, &["scan", "."]);
        assert!(
            branch_scan.status.success(),
            "branch scan: {}",
            String::from_utf8_lossy(&branch_scan.stderr)
        );

        // The branch graph's `Scan.git_sha`, read through the candidate binary
        // from inside the worktree, captured before the sync.
        let branch_scan_sha = |wt: &Path| -> String {
            let out = warm_run(wt, &home, &["query", "MATCH (s:Scan) RETURN s.git_sha"]);
            assert!(
                out.status.success(),
                "read the branch Scan row: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .last()
                .map(|l| l.trim().to_string())
                .unwrap_or_default()
        };
        let seeded_sha = branch_scan_sha(&wt);
        assert_eq!(
            seeded_sha, branch_before,
            "the branch graph must start on the branch head, not the seed sha"
        );

        // `apg project sync` from the MAIN checkout's CLI: a current branch is
        // a no-op, so the command succeeds without touching anything.
        let sync = warm_run(&repo_dir, &home, &["project", "sync", "mini"]);
        assert!(
            sync.status.success(),
            "project sync: {}",
            String::from_utf8_lossy(&sync.stderr)
        );
        assert!(
            String::from_utf8_lossy(&sync.stdout)
                .contains("is already current with the default branch"),
            "a no-op sync must report the distinct already-current line: {}",
            String::from_utf8_lossy(&sync.stdout)
        );

        // No ref moved: the default branch and the branch head are unchanged.
        let after = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            after.head().unwrap().peel_to_commit().unwrap().id(),
            default_before,
            "sync must never move the default branch"
        );
        let branch_after = after
            .find_branch("mini", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap();
        assert_eq!(
            branch_after.id().to_string(),
            branch_before,
            "a current branch must not be rewritten by sync"
        );

        // No commit created: exactly the one branch-only commit beyond the
        // default tip remains the branch's only extra history.
        let mut walk = after.revwalk().unwrap();
        walk.push(branch_after.id()).unwrap();
        walk.hide(default_before).unwrap();
        assert_eq!(walk.count(), 1, "a no-op sync must create no commit");

        // No re-scan: the branch graph's `Scan.git_sha` stays on the branch
        // head — a no-op sync neither moves the ref nor rewrites the graph onto
        // another sha.
        assert_eq!(
            branch_scan_sha(&wt),
            branch_before,
            "a no-op sync must leave the branch graph on the branch head"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg project sync <name>` on a branch whose commit conflicts with a new
    /// default-branch commit aborts the rebase with a named refusal: the branch
    /// head, the default branch and the worktree are left exactly as they were
    /// (branch checked out, clean, no rebase in progress), and the project
    /// (worktree/branch/registry row) survives so it stays retryable.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/conflicted rebase/spawned apg); run via cargo test-e2e"]
    fn project_sync_refuses_a_conflicted_rebase() {
        // The same fixture task-7/8 use: the versioned `apg/` layout plus real
        // Go sources, driven by the REAL candidate binary.
        let (base, repo_dir, home) = warm_scratch("sync-conflict");
        seed_start_item_at(&repo_dir, "mini");

        // A file both sides will change on the SAME line — the genuine rebase
        // conflict. Seed it on the default before the branch is started, so its
        // worktree carries it too.
        std::fs::write(repo_dir.join("conflict.txt"), "base line\n").unwrap();
        wt_commit(&repo_dir, &["conflict.txt"], "seed conflict file");

        // Main must carry a fresh scan: `project start` seeds the branch graph
        // from it.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "mini"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("mini");

        // The branch changes the line...
        std::fs::write(wt.join("conflict.txt"), "branch line\n").unwrap();
        let branch_before = wt_commit(&wt, &["conflict.txt"], "branch change");

        // ...and the default changes the same line differently: replaying the
        // branch commit onto the default tip is a genuine rebase conflict.
        std::fs::write(repo_dir.join("conflict.txt"), "main line\n").unwrap();
        wt_commit(&repo_dir, &["conflict.txt"], "main change");
        let default_before = {
            let main_repo = git2::Repository::open(&repo_dir).unwrap();
            main_repo
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string()
        };
        assert_ne!(
            branch_before, default_before,
            "the branch and the default must have diverged"
        );

        // `apg project sync` from the MAIN checkout's CLI refuses: the rebase
        // conflicts and is aborted, and the refusal names that abort.
        let sync = warm_run(&repo_dir, &home, &["project", "sync", "mini"]);
        assert!(
            !sync.status.success(),
            "a conflicted sync must fail: {}",
            String::from_utf8_lossy(&sync.stdout)
        );
        let stderr = String::from_utf8_lossy(&sync.stderr);
        assert!(
            stderr.contains("refused:"),
            "the refusal must be named: {stderr}"
        );
        assert!(
            stderr.contains("rebasing project `mini` onto `main`"),
            "the refusal must name the project and the default branch: {stderr}"
        );
        assert!(
            stderr.contains("aborted"),
            "the refusal must state the rebase was aborted: {stderr}"
        );
        assert!(
            stderr.contains(
                "refused: rebasing project `mini` onto `main` could not apply cleanly; the rebase was aborted"
            ),
            "the refusal must name the deterministic conflict arm: {stderr}"
        );

        // The branch head and the default head are unchanged.
        let after = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            after
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string(),
            default_before,
            "a refused sync must not move the default branch"
        );
        let branch_after = after
            .find_branch("mini", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap()
            .id()
            .to_string();
        assert_eq!(
            branch_after, branch_before,
            "a refused sync must leave the branch head unchanged"
        );

        // The worktree is left exactly as it was: still on `mini`, clean, with
        // no rebase/merge in progress, still carrying the branch's own change.
        let wt_repo = git2::Repository::open(&wt).unwrap();
        assert_eq!(
            wt_repo.head().unwrap().shorthand(),
            Some("mini"),
            "the worktree must still have the project branch checked out"
        );
        assert_eq!(
            wt_repo.state(),
            git2::RepositoryState::Clean,
            "the aborted rebase must leave no rebase/merge in progress"
        );
        assert!(git::checkout_clean(&wt), "the worktree must be left clean");
        assert_eq!(
            std::fs::read_to_string(wt.join("conflict.txt")).unwrap(),
            "branch line\n",
            "the aborted rebase must restore the branch's own content"
        );

        // The project survives the refusal — branch, worktree and registry row
        // — so it stays retryable.
        assert!(
            after.find_branch("mini", git2::BranchType::Local).is_ok(),
            "the project branch must survive the refusal"
        );
        assert!(
            after.find_worktree("mini").is_ok(),
            "the project worktree must stay registered"
        );
        assert!(wt.is_dir(), "the project worktree dir must survive");
        let resolve = warm_run(&repo_dir, &home, &["project", "resolve", "mini"]);
        assert!(
            resolve.status.success(),
            "the project registry row must survive the refusal: {}",
            String::from_utf8_lossy(&resolve.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&resolve.stdout).trim(),
            wt.canonicalize().unwrap().display().to_string(),
            "the registry row must still resolve to the worktree"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A project branch that is **both behind and ahead** of the default branch
    /// is synced by `apg project merge` before it lands: the sync rebases the
    /// branch onto main's new tip, re-scans and re-verifies the rebased branch
    /// graph, and then the merge lands the change-set as exactly **one**
    /// squashed commit whose single parent is main's pre-merge tip and whose
    /// tree includes both the branch's file (rebased in) and main's new commit's
    /// file. The recording seam pins the sync's branch re-scan ahead of the
    /// post-merge main rebuild, and that the pre-landing verify read a graph
    /// fresh for the rebased head: freshness is measured when the seam runs for
    /// the post-merge main rebuild, once the sync's verify span has lazily
    /// started a fresh branch session (attaching to that live branch session for
    /// the probes, even while the main rebuild span holds main's guard).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/rebase/scan/merge); run via cargo test-e2e"]
    fn merge_syncs_a_behind_branch_then_squashes() {
        // Fold every scan (main pre-scan + the sync branch re-scan + the
        // post-merge main rebuild) into ONE CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let repo = Repo::new("merge-sync-squash");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "mini");

        // Main must carry a fresh scan: start seeds the branch from it.
        testutil::scan_checkout_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "mini").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // The minimal verify-passing plan (an empty change-set delta has
        // nothing to cover), authored in the branch's transient store — the
        // same plan shape the merge fixtures write.
        write_plan(
            &wt_apg,
            "mini",
            &[Record::PlanPhase {
                fqn: "mini/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "the synced change-set".to_string(),
                status: "pending".to_string(),
                completion: None,
            }],
        )
        .unwrap();

        // One branch-only commit: the branch is now ahead of the default.
        wt_append_commit(
            &wt,
            "branch-only.txt",
            "branch change\n",
            "branch-only change",
        );
        // One main-only commit on the default branch: the branch is now also
        // behind by one.
        repo.write("main-only.txt", "main change\n");
        repo.commit_all("main-only change");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let pre_merge = main_repo.head().unwrap().peel_to_commit().unwrap().id();

        // The merge seam records each scanned directory, and on the branch
        // re-scan the exact worktree state the pre-landing verify will read:
        // the rebased head, its single parent and its tree. The graph's
        // freshness is measured separately, when the seam runs for the
        // post-merge main rebuild: the branch scan happens inside the sync's
        // branch rebuild span, where the branch session is drained/closed and
        // its RebuildGuard holds session.lock, whereas by the main rebuild the
        // sync's verify span has lazily started a fresh branch session, so the
        // freshness probes attach to that live branch session.
        let scans = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
        let branch_seen = std::rc::Rc::new(std::cell::RefCell::new(
            None::<(git2::Oid, git2::Oid, bool, bool)>,
        ));
        let branch_fresh = std::rc::Rc::new(std::cell::RefCell::new(None::<bool>));
        let seam_wt = wt.clone();
        let seam_wt_apg = wt_apg.clone();
        let seam_main_root = repo.root.canonicalize().unwrap();
        let seam_scans = std::rc::Rc::clone(&scans);
        let seam_seen = std::rc::Rc::clone(&branch_seen);
        let seam_fresh = std::rc::Rc::clone(&branch_fresh);
        let seam = move |dir: &Path| -> anyhow::Result<()> {
            seam_scans.borrow_mut().push(dir.to_path_buf());
            testutil::scan_checkout_locked(dir)?;
            if dir == seam_wt {
                let branch_repo = git2::Repository::open(dir)?;
                let head = branch_repo.head()?.peel_to_commit()?;
                let parent = if head.parent_count() == 1 {
                    head.parent(0)?.id()
                } else {
                    head.id()
                };
                let tree = head.tree()?;
                *seam_seen.borrow_mut() = Some((
                    head.id(),
                    parent,
                    tree.get_path(Path::new("branch-only.txt")).is_ok(),
                    tree.get_path(Path::new("main-only.txt")).is_ok(),
                ));
            } else if dir == seam_main_root {
                *seam_fresh.borrow_mut() = Some(git::is_fresh(&seam_wt_apg));
            }
            Ok(())
        };

        testutil::issue_plan_stamps(&wt_apg, "mini").unwrap();
        project_merge_at(&repo.apg_root(), "mini", Some(&seam)).unwrap();

        // Main advanced by exactly ONE squashed commit: a new commit whose
        // single parent is main's pre-merge tip.
        let after = git2::Repository::open(&repo.root).unwrap();
        let main_tip = after.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id(),
            pre_merge,
            "the merge must advance main by one commit"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id(),
            pre_merge,
            "the single parent must be main's pre-merge tip"
        );

        // The merged tree includes BOTH sides: the branch's file (rebased in by
        // the sync before landing) and main's new commit's file.
        let landed = main_tip.tree().unwrap();
        assert!(
            landed.get_path(Path::new("branch-only.txt")).is_ok(),
            "the landed tree must include the branch's file (the sync rebased it in)"
        );
        assert!(
            landed.get_path(Path::new("main-only.txt")).is_ok(),
            "the landed tree must include main's new commit's file"
        );

        // The seam ran against the branch worktree BEFORE the main root: the
        // sync's branch re-scan ran ahead of the post-merge rebuild.
        let scans = scans.borrow().clone();
        assert_eq!(
            scans.len(),
            2,
            "exactly the sync re-scan and the post-merge rebuild must run: {scans:?}"
        );
        assert_eq!(
            scans[0], wt,
            "the sync's branch re-scan must run first, in the project worktree"
        );
        assert_eq!(
            scans[1],
            repo.root.canonicalize().unwrap(),
            "the post-merge main rebuild must run second, at the main root"
        );

        // The branch the pre-landing verify read was the REBASED branch: a
        // single-parent commit on main's pre-merge tip carrying both sides'
        // files, with a graph fresh for that head — measured during the
        // post-merge main rebuild against the live branch session, so the
        // verify that follows the scan in the sync ran on the rebased branch
        // graph.
        let (head, parent, has_branch, has_main) =
            (*branch_seen.borrow()).expect("the sync must re-scan the project worktree");
        assert_ne!(
            head, pre_merge,
            "the re-scanned branch head must be the rebased commit, not main's tip"
        );
        assert_eq!(
            parent, pre_merge,
            "the re-scanned branch head must be rebased onto main's pre-merge tip"
        );
        assert!(
            has_branch && has_main,
            "the rebased branch tree must carry both sides' files"
        );
        let fresh = (*branch_fresh.borrow())
            .expect("the post-merge main rebuild must measure the branch graph's freshness");
        assert!(
            fresh,
            "the branch graph must be fresh for the rebased head the pre-landing verify reads"
        );

        // Self-cleanup: worktree, branch and registry row all removed.
        assert_project_gone(&repo, "mini");
        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        assert!(
            reg.get("mini").unwrap().is_none(),
            "self-cleanup must remove the project's registry row"
        );

        testutil::remove(&repo);
    }

    /// A `apg project merge` whose branch rebase is **not textually trivial**:
    /// main deletes `src.txt` while the branch deletes and re-adds it with new
    /// content. Replaying the branch's two commits is clean — the delete is
    /// already upstream after main's deletion (so it drops as empty) and the
    /// re-add applies as a plain addition — so the sync rebases the branch tip
    /// onto main's new tip and the fresh tree carries both main's `main.txt`
    /// and the branch's re-added `src.txt`. A stale-tip 3-way merge (the tip
    /// read before the sync) would instead see the branch's *net* diff as a
    /// modification of `src.txt` against main's deletion — a modify/delete
    /// conflict that refuses to land — and would lack `main.txt`. The landed
    /// squashed commit must therefore equal the fresh rebased tip's tree (and
    /// differ from the stale tip's), proving the merge reads the tip after the
    /// sync.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/rebase/scan/merge); run via cargo test-e2e"]
    fn merge_lands_fresh_tip_despite_a_non_clean_rebase() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let repo = Repo::new("merge-fresh-tip");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        // `src.txt` is the file main deletes and the branch deletes-and-re-adds;
        // `keep.txt` is an untouched sibling. Both sit in the base commit each
        // side branches from.
        repo.write("src.txt", "payload\n");
        repo.write("keep.txt", "keep\n");
        repo.commit_all("seed code");
        seed_start_item(&repo, "mini");

        // Main must carry a fresh scan: start seeds the branch from it.
        testutil::scan_checkout_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "mini").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // The minimal verify-passing plan (an empty change-set delta has nothing
        // to cover) — the same plan shape the merge fixtures write.
        write_plan(
            &wt_apg,
            "mini",
            &[Record::PlanPhase {
                fqn: "mini/plan.phase-01".to_string(),
                number: 1,
                title: "P1".to_string(),
                deliverable: "the synced change-set".to_string(),
                status: "pending".to_string(),
                completion: None,
            }],
        )
        .unwrap();

        // Branch: delete `src.txt`, then re-add it with new content. Splitting
        // the net "modify" into delete + add is what lets the replay stay clean
        // against main's own deletion while the stale-tip net diff is not.
        std::fs::remove_file(wt.join("src.txt")).unwrap();
        testutil::wt_commit_paths(&wt, &["src.txt"], "branch removes src");
        wt_append_commit(&wt, "src.txt", "payload2\n", "branch re-adds src");

        // Main: delete the same `src.txt` and add its own `main.txt`. The branch
        // is now both behind and ahead, and the two sides' changes to `src.txt`
        // cannot be combined by a stale-tip 3-way merge.
        std::fs::remove_file(repo.root.join("src.txt")).unwrap();
        repo.write("main.txt", "main\n");
        repo.commit_all("main removes src, adds main");
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let pre_merge = main_repo.head().unwrap().peel_to_commit().unwrap().id();

        // The stale tip: the branch head BEFORE the sync rebases it. Its tree
        // lacks main's `main.txt` and carries `src.txt` only as a net
        // modification — exactly what a stale-tip landing would mishandle.
        let (stale_tip, stale_tree) = {
            let stale_repo = git2::Repository::open(&wt).unwrap();
            let head = stale_repo.head().unwrap().peel_to_commit().unwrap();
            let tree = head.tree().unwrap();
            assert!(
                tree.get_path(Path::new("main.txt")).is_err(),
                "the stale pre-sync tip must predate main's commit"
            );
            (head.id(), tree.id())
        };

        // The merge seam records each scanned directory and, on the branch
        // re-scan, the rebased tip's head, parent and tree plus its re-added
        // `src.txt` content.
        let scans = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
        let branch_seen = std::rc::Rc::new(std::cell::RefCell::new(
            None::<(git2::Oid, git2::Oid, git2::Oid, Option<String>)>,
        ));
        let seam_wt = wt.clone();
        let seam_scans = std::rc::Rc::clone(&scans);
        let seam_seen = std::rc::Rc::clone(&branch_seen);
        let seam = move |dir: &Path| -> anyhow::Result<()> {
            seam_scans.borrow_mut().push(dir.to_path_buf());
            testutil::scan_checkout_locked(dir)?;
            if dir == seam_wt {
                let branch_repo = git2::Repository::open(dir)?;
                let head = branch_repo.head()?.peel_to_commit()?;
                let parent = if head.parent_count() == 1 {
                    head.parent(0)?.id()
                } else {
                    head.id()
                };
                let tree = head.tree()?;
                let src = tree.get_path(Path::new("src.txt")).ok().and_then(|entry| {
                    let obj = entry.to_object(&branch_repo).ok()?;
                    Some(String::from_utf8_lossy(obj.as_blob()?.content()).into_owned())
                });
                *seam_seen.borrow_mut() = Some((head.id(), parent, tree.id(), src));
            }
            Ok(())
        };

        testutil::issue_plan_stamps(&wt_apg, "mini").unwrap();
        project_merge_at(&repo.apg_root(), "mini", Some(&seam)).unwrap();

        // Main advanced by exactly one squashed commit whose single parent is
        // main's pre-merge tip.
        let after = git2::Repository::open(&repo.root).unwrap();
        let main_tip = after.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            main_tip.id(),
            pre_merge,
            "the merge must advance main by one commit"
        );
        assert_eq!(
            main_tip.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            main_tip.parent(0).unwrap().id(),
            pre_merge,
            "the single parent must be main's pre-merge tip"
        );

        // The sync rebased the branch onto main's pre-merge tip, dropping the
        // now-upstream delete and re-adding the branch's file.
        let (rebased_head, rebased_parent, rebased_tree, rebased_src) = branch_seen
            .borrow()
            .clone()
            .expect("the sync must re-scan the project worktree");
        assert_ne!(
            rebased_head, pre_merge,
            "the re-scanned branch head must be the rebased commit"
        );
        assert_ne!(
            rebased_head, stale_tip,
            "the sync must rebase the branch, moving its tip"
        );
        assert_eq!(
            rebased_parent, pre_merge,
            "the rebased tip must sit on main's pre-merge tip"
        );
        assert_eq!(
            rebased_src.as_deref(),
            Some("payload2\n"),
            "the rebased tip carries the branch's re-added file"
        );

        // The landed tree is the FRESH rebased tip's tree, not the stale tip's:
        // it carries main's `main.txt` and the branch's re-added `src.txt`.
        let landed_tree = main_tip.tree().unwrap();
        assert_landing_equals_branch_tree_plus_log(
            &landed_tree,
            &after.find_tree(rebased_tree).unwrap(),
            "mini",
        );
        assert_ne!(
            landed_tree.id(),
            stale_tree,
            "the landed tree must differ from the stale pre-sync tip's tree"
        );
        assert!(
            landed_tree.get_path(Path::new("main.txt")).is_ok(),
            "the landed tree must carry main's file (only the fresh tip has it)"
        );
        let landed_src = landed_tree
            .get_path(Path::new("src.txt"))
            .ok()
            .and_then(|entry| {
                let obj = entry.to_object(&after).ok()?;
                Some(String::from_utf8_lossy(obj.as_blob()?.content()).into_owned())
            });
        assert_eq!(
            landed_src.as_deref(),
            Some("payload2\n"),
            "the landed src.txt must hold the branch's re-added content"
        );

        // The seam ran against the branch worktree BEFORE the main root: the
        // sync's branch re-scan ran ahead of the post-merge rebuild.
        let scans = scans.borrow().clone();
        assert_eq!(
            scans.len(),
            2,
            "exactly the sync re-scan and the post-merge rebuild must run: {scans:?}"
        );
        assert_eq!(
            scans[0], wt,
            "the sync's branch re-scan must run first, in the project worktree"
        );
        assert_eq!(
            scans[1],
            repo.root.canonicalize().unwrap(),
            "the post-merge main rebuild must run second, at the main root"
        );

        // Self-cleanup: worktree, branch and registry row all removed.
        assert_project_gone(&repo, "mini");
        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        assert!(
            reg.get("mini").unwrap().is_none(),
            "self-cleanup must remove the project's registry row"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-02 task-1 (e2e, real candidate binary + in-test hermetic
    // agent-only fixture): a merge that adds `.opencode/agents/rebuild-extra.md`
    // lands with no panic and a current main graph. The rebuild re-scans main
    // through the REAL pipeline (structfrontend + agentfrontend only — no code
    // sources), and the coverage claim is a File-modify because the branch
    // rescan made the agent File FQN real BEFORE the spec claimed it.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_with_agent_definitions_lands_a_current_main_graph() {
        // In-test hermetic fixture — NOT `warm_scratch`, whose `go.mod` + `.go`
        // files would need a per-language frontend and drop this scenario from
        // the hermetic `--e2e` selection. README.md + config.json keep the
        // structural scanner non-empty; `.opencode/agents/` feeds the bundled
        // agent frontend; every code frontend detects nothing.
        let base =
            std::env::temp_dir().join(format!("apg-agent-merge-{}-agents", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(home.join(".config/opencode/node_modules/@opencode/plugin"))
            .unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();
        let mut opts = git2::RepositoryInitOptions::new();
        opts.initial_head("refs/heads/main");
        let repo = git2::Repository::init_opts(&repo_dir, &opts).unwrap();
        {
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "apg agent merge test").unwrap();
            cfg.set_str("user.email", "apg-agent-merge@example.com")
                .unwrap();
        }
        std::fs::write(
            repo_dir.join(".gitignore"),
            "apg/.trans/\napg/.worktrees/\napg/.scratch/\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo_dir.join(specs::LAYOUT).join(specs::TRANS)).unwrap();
        // `apg init` scaffolds the scratch dir too, and libgit2's dir-only
        // ignore entry (`apg/.scratch/`) only matches an existing directory.
        std::fs::create_dir_all(repo_dir.join(specs::LAYOUT).join(specs::SCRATCH)).unwrap();
        std::fs::write(
            repo_dir.join(specs::LAYOUT).join("config.json"),
            format!(
                "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\"\n}}\n",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("README.md"),
            "# Agent merge fixture\n\nAn agent-definition-only repo.\n",
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("config.json"),
            "{\n  \"name\": \"agent-merge-fixture\"\n}\n",
        )
        .unwrap();
        // One pre-existing definition on main so the rebuild re-scans two.
        let agents_dir = repo_dir.join(".opencode/agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            agents_dir.join("seed-agent.md"),
            "# Seed agent\n\nA pre-existing definition.\n",
        )
        .unwrap();
        warm_commit_all(&repo_dir, "init agent fixture");

        // Main must carry a fresh scan: `project start` seeds the branch DB
        // from it, and the merge rebuild re-scans main.
        seed_start_item_at(&repo_dir, "agents");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "agents"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir
            .join(specs::LAYOUT)
            .join(".worktrees")
            .join("agents");
        let wt_apg = wt.join(specs::LAYOUT);

        // Commit the added definition on the project branch, then rescan so the
        // File FQN `.opencode/agents/rebuild-extra.md` is real in the branch
        // scanned universe before the spec claims it.
        std::fs::create_dir_all(wt.join(".opencode/agents")).unwrap();
        std::fs::write(
            wt.join(".opencode/agents/rebuild-extra.md"),
            "# Rebuild extra\n\nAdded by the merged change-set.\n",
        )
        .unwrap();
        warm_commit_all(&wt, "add rebuild-extra agent definition");
        let branch_scan = warm_run(&wt, &home, &["scan", "."]);
        assert!(
            branch_scan.status.success(),
            "branch scan: {}",
            String::from_utf8_lossy(&branch_scan.stderr)
        );

        // A whole-model spec whose Component claims the now-real agent File FQN
        // as its `implemented-by` target (`write_project` validates it against
        // the branch DB's scanned universe).
        write_spec_node(&wt_apg, "agents", ".opencode/agents/rebuild-extra.md");

        // The verify-passing plan: one phase with one `modifies` task covering
        // that claim with a File modify edge — never a create (the File is
        // already real, so a planned node at its FQN would be realize-dead).
        write_plan(
            &wt_apg,
            "agents",
            &[
                Record::PlanPhase {
                    fqn: "agents/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the landed agent definition".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "agents/plan.phase-01.task-1".into(),
                    title: "touch .opencode/agents/rebuild-extra.md".into(),
                    status: "pending".into(),
                },
                Record::FileModify {
                    from: "agents/plan.phase-01.task-1".into(),
                    to: ".opencode/agents/rebuild-extra.md".into(),
                },
                Record::Contains {
                    from: "agents/plan.phase-01".into(),
                    to: "agents/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();

        let main_repo = git2::Repository::open(&repo_dir).unwrap();
        let pre_merge = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        let branch_commit = main_repo
            .find_branch("agents", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap();
        let branch_tip = branch_commit.id();
        let branch_tree = branch_commit.tree_id();

        // `apg project merge` from the MAIN checkout's CLI: verify -> one
        // squashed commit on main -> unguarded main rebuild (the real pipeline,
        // agentfrontend included) -> self-cleanup. The rebuild must report
        // success, never a caught panic.
        testutil::issue_plan_stamps(&wt_apg, "agents").unwrap();
        let merge = warm_run(&repo_dir, &home, &["project", "merge", "agents"]);
        let merge_err = String::from_utf8_lossy(&merge.stderr);
        assert!(merge.status.success(), "project merge: {merge_err}");
        assert!(
            !merge_err.contains("panicked"),
            "the post-merge rebuild must not panic: {merge_err}"
        );

        // The landing is one squashed commit: a new commit (never the branch
        // tip) with a single parent — main's pre-merge tip — carrying the
        // merged (branch) tree.
        let after = git2::Repository::open(&repo_dir).unwrap();
        let landed = after.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            landed.id(),
            pre_merge,
            "main must advance one commit beyond its pre-merge tip"
        );
        assert_ne!(
            landed.id(),
            branch_tip,
            "the landing must be a new squashed commit, not the branch tip"
        );
        assert_eq!(
            landed.parent_count(),
            1,
            "the squashed landing must have exactly one parent"
        );
        assert_eq!(
            landed.parent(0).unwrap().id(),
            pre_merge,
            "the single parent must be main's pre-merge tip"
        );
        assert_landing_equals_branch_tree_plus_log(
            &landed.tree().unwrap(),
            &after.find_tree(branch_tree).unwrap(),
            "agents",
        );
        assert!(
            !wt.exists(),
            "the merged project's worktree must be removed"
        );
        assert!(
            after
                .find_branch("agents", git2::BranchType::Local)
                .is_err(),
            "the merged project's branch must be deleted"
        );

        // Main's rebuilt graph carries both agent definitions (File + Agent
        // nodes) and the merged requirement.
        let main_apg = repo_dir.join(specs::LAYOUT);
        let _guard = apg::session::RebuildGuard::acquire(&main_apg).unwrap();
        let db = artifacts::ArtifactDb::open(&main_apg).unwrap();
        assert!(
            db.has_node(".opencode/agents/rebuild-extra.md"),
            "main's rebuild must carry the added agent File FQN"
        );
        assert!(
            db.has_node("agent.rebuild-extra"),
            "main's rebuild must carry the rebuild-extra Agent node"
        );
        assert!(
            db.has_node("agent.seed-agent"),
            "the rebuild must re-scan the pre-existing definition too"
        );
        assert!(
            db.has_node("requirements.requirement.timer"),
            "main's rebuild must carry the merged requirement"
        );
        drop(db);
        drop(_guard);
        assert!(
            git::is_fresh(&main_apg),
            "main's rebuilt index must be fresh for the restored HEAD"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ------------------------------------------------------------------
    // phase-2 task-6: the project-start toolchain-cache seeder.
    // ------------------------------------------------------------------

    /// Both `copy` and `auto` materialise the main
    /// checkout's `.trans/cache` byte-for-byte into the new worktree.
    ///
    /// This is the observable clone-or-copy equivalence on this filesystem:
    /// `auto` attempts a CoW clone (`clonefile` on macOS, `FICLONE` on Linux)
    /// and falls back to a full recursive copy where the filesystem cannot
    /// clone, and both policies must land the same tree. The CoW-unsupported
    /// *classification* is unit-tested (`src/project_cmd/tests.rs`),
    /// so no non-CoW filesystem is fabricated here.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/cache tree); run via cargo test-e2e"]
    fn project_start_cache_copy_policies_materialise_the_same_cache() {
        for (tag, policy) in [("start-cache-copy", "copy"), ("start-cache-auto", "auto")] {
            let repo = Repo::new(tag);
            repo.write(
                "code/seed.scan.jsonl",
                &testutil::code_payload(MOD, FILE, &["Store"]),
            );
            repo.commit_all("seed code");
            seed_start_item(&repo, "demo");
            start_scan(&repo.root).unwrap();
            seed_main_cache(&repo.apg_root());
            assert!(
                git::is_fresh(&repo.apg_root()),
                "{policy}: the gitignored cache tree must not make the main scan stale"
            );

            let main_cache = repo.apg_root().join(specs::TRANS).join("cache");
            let main_contents = tree_contents(&main_cache);

            let wt = project_start_at_with(&repo.apg_root(), "demo", Some(policy)).unwrap();
            let wt_cache = wt.join(specs::LAYOUT).join(specs::TRANS).join("cache");
            assert!(
                wt_cache.is_dir(),
                "{policy}: the worktree cache must be materialised at {}",
                wt_cache.display()
            );
            assert_eq!(
                tree_contents(&wt_cache),
                main_contents,
                "{policy}: the worktree cache must be byte-identical to main's"
            );

            // The `.trans` seed copy skips the top-level `cache`, so the
            // destination carries exactly one cache subtree — the materialised
            // one — not a second copy under a nested path.
            assert_eq!(
                count_dirs_named(&wt.join(specs::LAYOUT).join(specs::TRANS), "cache"),
                1,
                "{policy}: the seed copy must not duplicate main's cache subtree"
            );

            testutil::remove(&repo);
        }
    }

    /// The `skip` policy creates no cache subtree in
    /// the new worktree (and leaves main's cache in place).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/cache tree); run via cargo test-e2e"]
    fn project_start_cache_copy_skip_leaves_no_cache_subtree() {
        let repo = Repo::new("start-cache-skip");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "demo");
        start_scan(&repo.root).unwrap();
        seed_main_cache(&repo.apg_root());
        let main_cache = repo.apg_root().join(specs::TRANS).join("cache");
        assert!(main_cache.is_dir(), "the fixture must seed main's cache");

        let wt = project_start_at_with(&repo.apg_root(), "demo", Some("skip")).unwrap();
        let wt_cache = wt.join(specs::LAYOUT).join(specs::TRANS).join("cache");
        assert!(
            !wt_cache.exists(),
            "skip must create no cache subtree at {}",
            wt_cache.display()
        );
        assert!(
            main_cache.is_dir(),
            "skip must leave main's cache untouched"
        );

        testutil::remove(&repo);
    }

    /// A clone or copy failure leaves no partial
    /// `cache/` behind and the error names the destination path and the OS
    /// error. A regular FILE as the destination's parent makes
    /// `create_dir_all(parent)` fail deterministically with a real OS error on
    /// every platform and uid — no chmod and no root caveat.
    #[test]
    #[ignore = "e2e tier: real I/O (real directories/files); run via cargo test-e2e"]
    fn materialise_failure_leaves_no_partial_cache_and_names_the_os_error() {
        let base = std::env::temp_dir().join(format!("apg-cache-copy-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("go").join("shard-d")).unwrap();
        std::fs::write(src.join("go").join("shard-d").join("marker"), b"bytes").unwrap();
        let blocker = base.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let dst = blocker.join("cache");

        for policy in [CacheCopyPolicy::Copy, CacheCopyPolicy::Clone] {
            let err = cache_copy::materialise(&src, &dst, policy).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&dst.display().to_string()),
                "{policy:?}: the error must name the destination {}: {msg}",
                dst.display()
            );
            assert!(
                msg.contains("(os error "),
                "{policy:?}: the error must carry the OS error: {msg}"
            );
            assert!(
                !dst.exists(),
                "{policy:?}: no partial cache may remain at {}",
                dst.display()
            );
            // The temp sibling is `.<dst name>.tmp-<pid>` beside `dst`; the
            // blocker file cannot host it, and nothing may be left in `base`.
            assert!(
                !blocker
                    .join(format!(".cache.tmp-{}", std::process::id()))
                    .exists(),
                "{policy:?}: a temp sibling must not survive"
            );
            let leftovers: Vec<_> = std::fs::read_dir(&base)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name.to_string_lossy().starts_with(".cache.tmp-"))
                .collect();
            assert!(
                leftovers.is_empty(),
                "{policy:?}: temp cache leftovers survived: {leftovers:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `project start` takes the spec lock BEFORE it
    /// judges freshness, so it waits out a running `--force` scan instead of
    /// reading a half-written scan as stale.
    ///
    /// Deterministic inverse hold: a committed-but-unscanned source change
    /// makes main genuinely stale; this process holds the cross-process
    /// `specs.lock` flock (the one a running scan holds for its whole rebuild)
    /// while a separate `apg project start` child is spawned. A start that
    /// judged freshness first would exit immediately with the stale refusal;
    /// blocking on the flock is what proves the lock precedes the gate. Once
    /// released, the child judges the same still-stale graph and refuses
    /// unchanged — the fail-closed predicate is not weakened.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/spec flock); run via cargo test-e2e"]
    fn project_start_waits_on_the_spec_lock_before_the_freshness_gate() {
        let repo = Repo::new("start-lock-before-freshness");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        start_scan(&repo.root).unwrap();
        repo.write(
            "code/more.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Later"]),
        );
        repo.commit_all("later change");
        assert!(
            !git::is_fresh(&repo.apg_root()),
            "the recorded scan must now be stale for HEAD"
        );

        let hold = artifacts::acquire_spec_lock(&repo.apg_root()).unwrap();
        let started = std::time::Instant::now();
        let mut child = testutil::ApgCommand::new(&["project", "start", "demo"])
            .cwd(&repo.root)
            .spawn();
        let mut exited_while_held = false;
        loop {
            if child.try_wait().unwrap().is_some() {
                exited_while_held = true;
                break;
            }
            if started.elapsed() >= std::time::Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let held_for = started.elapsed();
        drop(hold);
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !exited_while_held,
            "the start must block on the held spec lock, not exit while it is held \
             (observed after {held_for:?}): {stderr}"
        );
        assert!(
            !out.status.success(),
            "a genuinely stale main must still refuse after the lock is released: {stderr}"
        );
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        assert!(
            main_repo
                .find_branch("demo", git2::BranchType::Local)
                .is_err(),
            "no project branch may be created"
        );
        assert!(
            main_repo.find_worktree("demo").is_err(),
            "no project worktree may be created"
        );
        assert!(!repo.project_worktree_dir("demo").exists());

        testutil::remove(&repo);
    }

    /// A freshly-scanned main checkout records every present stream's record
    /// and fact set in the repo-shared store (`<git-common-dir>/apg/facts.db`);
    /// `apg project start` seeds the branch `db.lbug` from main's scan and no
    /// per-worktree fact rows — the store is repo-wide, one record per stream.
    /// A one-file commit in the new worktree makes its first scan compare its
    /// snapshot against those repo-shared per-stream records: only the go
    /// stream's file map differs, so only the go frontend spawns (the matching
    /// misc stream keeps its stored record and fact set, no toml/misc stream
    /// spawns) and the graph is re-assembled in one full load (the seeded
    /// `db.lbug` routes the full load through the live session) — with none of
    /// the retired warm-cache/incremental log lines.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/spawned apg/db.lbug); run via cargo test-e2e"]
    fn project_start_seeds_fact_rows_so_the_worktree_first_scan_is_incremental() {
        let (base, repo_dir, home) = warm_scratch("seed-rows");

        // A realised `apg init` repo already carries the merge-driver binding
        // and the backlog layout (`scaffold_backlog_layout`'s additive `durable`
        // mode key, the `.gitignore` entry and the tracked set — it adds no
        // scan-exclusion config). Commit both before the scan so start's
        // self-heal commits nothing and the branch tree matches the scanned tree.
        std::fs::write(repo_dir.join(".gitattributes"), MERGE_DRIVER_ATTRIBUTES).unwrap();
        apg::install::scaffold_backlog_layout(&repo_dir).unwrap();
        warm_commit_all(&repo_dir, "add merge-driver binding");
        // The layout is healed above, so seed the item ignored: start commits
        // nothing and the branch tree still matches the scanned tree.
        seed_start_item_ignored_at(&repo_dir, "demo");

        // (1) Cold full scan of main: records every present stream's record
        // and fact set in the repo-shared store — and lands the `db.lbug` the
        // worktree's start copies.
        let main_scan = warm_run(&repo_dir, &home, &["scan", "."]);
        let main_err = String::from_utf8_lossy(&main_scan.stderr);
        assert!(main_scan.status.success(), "main scan: {main_err}");
        let main_trans = repo_dir.join(specs::LAYOUT).join(specs::TRANS);
        let main_log = std::fs::read_to_string(main_trans.join("apg-frontend.log")).unwrap();
        assert!(
            main_log.contains("running go frontend"),
            "the baseline full scan must spawn the go frontend: {main_log}"
        );
        assert!(
            !main_log.contains("[scan] warm cache:")
                && !main_log.contains("[scan] incremental:")
                && !main_err.contains("[scan] warm cache:")
                && !main_err.contains("[scan] incremental:"),
            "the main checkout's cold scan must not log the retired warm-cache/incremental lines: {main_log}"
        );
        let main_store = apg::cache::FactStore::resolve(&repo_dir.join(specs::LAYOUT))
            .expect("resolve the repo-shared fact store");
        let records_before: BTreeMap<String, apg::cache::LanguageRecord> = main_store
            .language_record_metas()
            .expect("read the stored per-stream records")
            .into_iter()
            .collect();
        assert!(
            records_before.contains_key("go") && records_before.contains_key("misc"),
            "the cold scan records the present go and misc streams: {:?}",
            records_before.keys().collect::<Vec<_>>()
        );
        for path in ["a/a.go", "b/b.go", "c/c.go"] {
            assert!(
                records_before["go"].file_map.contains_key(path),
                "the stored go file map must cover {path}: {:?}",
                records_before["go"].file_map.keys().collect::<Vec<_>>()
            );
        }

        // (2) Project start: branch + worktree + the copied `.trans` scan, and
        // NO per-worktree fact rows — every worktree resolves the one
        // repo-shared store, whose per-stream records are unchanged by start.
        let start = warm_run(&repo_dir, &home, &["project", "start", "demo"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("demo");
        let wt_trans = wt.join(specs::LAYOUT).join(specs::TRANS);
        assert!(wt.is_dir(), "the worktree must exist at {}", wt.display());
        assert!(
            wt_trans.join("db.lbug").exists(),
            "the branch db.lbug must be seeded from main's scan"
        );
        let wt_store = apg::cache::FactStore::resolve(&wt.join(specs::LAYOUT))
            .expect("resolve the worktree's fact store");
        assert_eq!(
            wt_store.root, main_store.root,
            "every worktree resolves the one repo-shared fact store"
        );
        let records_after_start: BTreeMap<String, apg::cache::LanguageRecord> = wt_store
            .language_record_metas()
            .expect("read the stored per-stream records")
            .into_iter()
            .collect();
        assert_eq!(
            records_after_start, records_before,
            "project start seeds no per-worktree fact rows: the shared records are unchanged"
        );

        // (3) One tracked source file changes and is committed in the worktree:
        // only the go stream's snapshot file map now differs from its stored record.
        std::fs::write(
            wt.join("c/c.go"),
            "package c\n\nimport \"scratch/b\"\n\nfunc Bar() int { return b.Foo() + 1 }\n",
        )
        .unwrap();
        warm_commit_all(&wt, "edit one file");

        // (4) The worktree's first scan compares its snapshot against the
        // repo-shared per-stream records: only the go stream's file map differs,
        // so only the go frontend spawns; the matching misc stream (go.mod,
        // .gitignore, .gitattributes) is skipped and keeps its stored record.
        // The graph is assembled in one full load, routed through the live
        // session because the seeded `db.lbug` exists.
        let scan = warm_run(&wt, &home, &["scan", "."]);
        let stderr = String::from_utf8_lossy(&scan.stderr);
        assert!(scan.status.success(), "worktree scan: {stderr}");
        assert!(
            stderr.contains("[scan] running go frontend"),
            "the differing go stream must spawn the go frontend: {stderr}"
        );
        assert!(
            !stderr.contains("[scan] running toml frontend")
                && !stderr.contains("[scan] running misc frontend"),
            "the streams whose files match the repo-shared records must not spawn: {stderr}"
        );
        assert!(
            !stderr.contains("[scan] warm cache:") && !stderr.contains("[scan] incremental:"),
            "the worktree scan must not log the retired warm-cache/incremental lines: {stderr}"
        );
        assert!(
            stderr.contains("graph (full load):")
                && stderr.contains("[load] writing parquet load files...")
                && stderr.contains("[load] db.lbug rebuilt on the session's held connection"),
            "the worktree scan must re-assemble the whole graph in one full load through the live session: {stderr}"
        );

        // Only the go stream's record was rewritten: the skipped streams keep
        // their stored record metadata, and go picks up the edit's content OID
        // and the worktree HEAD sha.
        let records_after: BTreeMap<String, apg::cache::LanguageRecord> = wt_store
            .language_record_metas()
            .expect("read the stored per-stream records")
            .into_iter()
            .collect();
        assert_eq!(
            records_after
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            records_before
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            "targeting rewrites only the differing stream's record"
        );
        for (lang, record) in &records_before {
            if lang != "go" {
                assert_eq!(
                    &records_after[lang], record,
                    "the skipped {lang} stream's stored record stays untouched"
                );
            }
        }
        let new_c_oid = apg::cache::blob_oid_of_file(&wt.join("c/c.go")).expect("hash c/c.go");
        assert_ne!(
            Some(&new_c_oid),
            records_before["go"].file_map.get("c/c.go"),
            "the edit must change c/c.go's content OID"
        );
        assert_eq!(
            records_after["go"].file_map.get("c/c.go"),
            Some(&new_c_oid),
            "the targeted go record picks up the edit's content OID"
        );
        let wt_head = git2::Repository::open(&wt)
            .unwrap()
            .head()
            .unwrap()
            .target()
            .unwrap()
            .to_string();
        assert_eq!(
            records_after["go"].git_sha, wt_head,
            "the targeted go record carries the worktree HEAD sha"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ------------------------------------------------------------------
    // project-registry (e2e): the main checkout's `apg/.trans/projects.db`
    // maps a project name to its worktree/branch/owner. `apg init` seeds the
    // built-in `main` row, `project start` records the caller's session as
    // owner, merge/delete remove the row, and resolve/reconstruct read and
    // rebuild the index from the worktree list.
    // ------------------------------------------------------------------

    /// `apg init` writes exactly one `main` row — the canonical main root, the
    /// checkout's branch, no owner and a creation time. A second init on the
    /// config-bearing layout is refused before any write (init is fresh-only),
    /// naming `apg upgrade`; removing `apg/config.json` and re-running init
    /// heals the partial layout and keeps that one row's original creation time.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry); run via cargo test-e2e"]
    fn registry_init_registers_one_main_row() {
        let (base, repo_dir, home) = warm_scratch("registry-init");
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        assert!(
            !reg_path.exists(),
            "a fresh checkout carries no registry: {}",
            reg_path.display()
        );
        let cfg_path = repo_dir.join(specs::LAYOUT).join("config.json");
        // `apg init` is fresh-only: drop the fixture's committed config so the
        // first init takes the fresh path it owns.
        std::fs::remove_file(&cfg_path).unwrap();

        let first = warm_run(&repo_dir, &home, &["init", "."]);
        assert!(
            first.status.success(),
            "init: {}",
            String::from_utf8_lossy(&first.stderr)
        );

        let created_at = {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let rows = reg.entries().unwrap();
            assert_eq!(rows.len(), 1, "init writes exactly one row: {rows:?}");
            let main = &rows[0];
            assert_eq!(main.name, "main");
            assert_eq!(
                main.worktree,
                repo_dir.canonicalize().unwrap(),
                "the main row's worktree is the canonical main root"
            );
            assert_eq!(main.branch.as_deref(), Some("main"));
            assert_eq!(main.owner, None, "main has no owning session");
            assert!(main.created_at > 0, "the row carries a creation time");
            main.created_at
        };

        // A second init is refused before any write: the layout already exists,
        // so init names the version-advancing `apg upgrade` and touches neither
        // the registry nor the config.
        let reg_before = std::fs::read(&reg_path).unwrap();
        let cfg_before = std::fs::read(&cfg_path).unwrap();
        let second = warm_run(&repo_dir, &home, &["init", "."]);
        assert!(
            !second.status.success(),
            "a second init must refuse the existing layout: {}",
            String::from_utf8_lossy(&second.stdout)
        );
        let second_err = String::from_utf8_lossy(&second.stderr);
        assert!(
            second_err.contains("apg upgrade"),
            "the refusal must name `apg upgrade`: {second_err}"
        );
        assert_eq!(
            std::fs::read(&reg_path).unwrap(),
            reg_before,
            "a refused init must not write the registry"
        );
        assert_eq!(
            std::fs::read(&cfg_path).unwrap(),
            cfg_before,
            "a refused init must not rewrite the config"
        );

        // Removing the config makes the target fresh again: a re-init heals the
        // partial layout and still holds exactly one `main` row with its
        // original creation time.
        std::fs::remove_file(&cfg_path).unwrap();
        let healed = warm_run(&repo_dir, &home, &["init", "."]);
        assert!(
            healed.status.success(),
            "re-init after removing the config: {}",
            String::from_utf8_lossy(&healed.stderr)
        );
        let reg = registry::Registry::open(&reg_path).unwrap();
        let rows = reg.entries().unwrap();
        assert_eq!(rows.len(), 1, "re-init stays at one `main` row: {rows:?}");
        assert_eq!(rows[0].name, "main");
        assert_eq!(
            rows[0].created_at, created_at,
            "re-init keeps the `main` row's original creation time"
        );
        drop(reg);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `apg project start <name>` records the calling `APG_CALLER_SESSION` as
    /// the row's owner, beside the branch and the project worktree.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/worktree/registry); run via cargo test-e2e"]
    fn registry_start_records_the_caller_session_as_owner() {
        let repo = Repo::new("registry-owner");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "owned");
        start_scan(&repo.root).unwrap();

        let out = testutil::ApgCommand::new(&["project", "start", "owned"])
            .cwd(&repo.root)
            .env("APG_CALLER_SESSION", "session-xyz")
            .output();
        assert!(
            out.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        let row = reg
            .get("owned")
            .unwrap()
            .expect("start must register the project");
        assert_eq!(row.owner.as_deref(), Some("session-xyz"));
        assert_eq!(row.branch.as_deref(), Some("owned"));
        assert_eq!(
            row.worktree,
            repo.project_worktree_dir("owned").canonicalize().unwrap()
        );
        drop(reg);
        testutil::remove(&repo);
    }

    /// A name that already has a registry row is refused by the registry path
    /// (its branch and worktree do not exist), naming the project, the registry
    /// path and the row's worktree — and no worktree or branch is created.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry); run via cargo test-e2e"]
    fn registry_start_refuses_an_existing_registry_row() {
        let repo = Repo::new("registry-dup-start");
        let reg_path = registry_path_of(&repo);
        let ghost_wt = repo.root.join("phantom-worktree");
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let mut row = registry::RegistryEntry::new("ghost", &ghost_wt);
            row.branch = Some("ghost".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["project", "start", "ghost"])
            .cwd(&repo.root)
            .output();
        assert!(
            !out.status.success(),
            "a registered name must refuse a second start"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("ghost"), "{stderr}");
        assert!(
            stderr.contains(&reg_path.display().to_string()),
            "the refusal must name the registry path: {stderr}"
        );
        assert!(
            stderr.contains(&ghost_wt.display().to_string()),
            "the refusal must name the row's worktree: {stderr}"
        );

        // The refusal is before any git side effect.
        assert!(!repo.project_worktree_dir("ghost").exists());
        let main_repo = git2_repo_test(&repo);
        assert!(
            main_repo
                .find_branch("ghost", git2::BranchType::Local)
                .is_err(),
            "a refused start must create no branch"
        );
        assert!(
            main_repo.find_worktree("ghost").is_err(),
            "a refused start must create no worktree"
        );
        testutil::remove(&repo);
    }

    /// One worktree belongs to exactly one project: `Registry::put` refuses a
    /// second name claiming an already-registered worktree, naming both names,
    /// and leaves the first row intact.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/registry); run via cargo test-e2e"]
    fn registry_put_refuses_a_worktree_registered_to_another_name() {
        let repo = Repo::new("registry-one-worktree");
        let shared = repo.root.join("shared-worktree");
        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        let first = registry::RegistryEntry::new("alpha", &shared);
        reg.put(&first).unwrap();

        let err = reg
            .put(&registry::RegistryEntry::new("beta", &shared))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("alpha"),
            "the refusal must name the holder: {msg}"
        );
        assert!(
            msg.contains("beta"),
            "the refusal must name the claimant: {msg}"
        );
        assert!(
            msg.contains(&shared.display().to_string()),
            "the refusal must name the worktree: {msg}"
        );

        // The first row survives; the refused name was never written.
        assert_eq!(reg.get("alpha").unwrap().as_ref(), Some(&first));
        assert!(reg.get("beta").unwrap().is_none());
        assert_eq!(reg.entries().unwrap().len(), 1);
        drop(reg);
        testutil::remove(&repo);
    }

    /// A damaged *sibling* row does not block `apg project start`: `Registry::put`
    /// treats a row it cannot decode under another name as absent, so `beta`
    /// registers with a decodable row naming its worktree and branch while the
    /// undecodable `alpha` bytes stay exactly as planted.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/worktree/registry); run via cargo test-e2e"]
    fn registry_start_ignores_an_undecodable_sibling_row() {
        use redb::{ReadableDatabase, ReadableTable};

        let repo = Repo::new("registry-damaged-sibling");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "beta");
        start_scan(&repo.root).unwrap();

        let reg_path = registry_path_of(&repo);
        let planted: &[u8] = b"\xa5\xa5\xa5 not a postcard row";
        // Create the store, then plant bytes that are not a postcard-encoded
        // `RegistryEntry` under `alpha` — the sibling a `beta` write must
        // tolerate rather than refuse.
        drop(registry::Registry::open(&reg_path).unwrap());
        {
            let db = redb::Database::open(&reg_path).unwrap();
            let txn = db.begin_write().unwrap();
            {
                let mut table = txn
                    .open_table(redb::TableDefinition::<&str, &[u8]>::new("projects"))
                    .unwrap();
                table.insert("alpha", planted).unwrap();
            }
            txn.commit().unwrap();
        }
        // The plant is real: the bytes are not a postcard-encoded row, so only
        // the write path's tolerant sibling lookup can let `beta` through.
        assert!(
            postcard::from_bytes::<registry::RegistryEntry>(planted).is_err(),
            "the planted bytes must not decode as a registry row"
        );

        let out = testutil::ApgCommand::new(&["project", "start", "beta"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "a damaged sibling row must not block start: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let row = reg
                .get("beta")
                .unwrap()
                .expect("start must register the project");
            assert_eq!(row.branch.as_deref(), Some("beta"));
            assert_eq!(
                row.worktree,
                repo.project_worktree_dir("beta").canonicalize().unwrap()
            );
        }

        // The undecodable bytes are untouched — `Registry::get("alpha")` refuses
        // them by design, so read the raw value back out of the store.
        {
            let db = redb::Database::open(&reg_path).unwrap();
            let txn = db.begin_read().unwrap();
            let table = txn
                .open_table(redb::TableDefinition::<&str, &[u8]>::new("projects"))
                .unwrap();
            let raw = table
                .get("alpha")
                .unwrap()
                .expect("alpha bytes must survive");
            assert_eq!(raw.value(), planted, "the undecodable sibling bytes stay");
        }

        testutil::remove(&repo);
    }

    /// A merged project's registry row is removed on the successful merge path,
    /// after the merge and self-cleanup; the built-in `main` row stays.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/merge/registry); run via cargo test-e2e"]
    fn registry_merge_removes_the_project_row() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("registry-merge");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(
                MOD,
                FILE,
                &[
                    "Store",
                    "ProjectStart",
                    "MutationGuard",
                    "LayersSerializer",
                    "PlanBridge",
                    "InitVersionGate",
                ],
            ),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "reg-merge");
        start_scan_locked(&repo.root).unwrap();

        // The built-in `main` row must survive the project's removal.
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            reg.put(&registry::RegistryEntry::new(
                "main",
                repo.root.canonicalize().unwrap(),
            ))
            .unwrap();
        }

        let wt = project_start_at(&repo.apg_root(), "reg-merge").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        // The phase-2 write gate: the tier union needs its predecessors current.
        testutil::issue_plan_stamps(&wt_apg, "reg-merge").unwrap();
        layers::write_project(&wt_apg, &apg_projects_tier_nodes(), &[]).unwrap();
        write_plan(
            &wt_apg,
            "reg-merge",
            &apg_projects_plan_records("reg-merge"),
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "reg-merge").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "reg-merge").unwrap();

        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            assert!(
                reg.get("reg-merge").unwrap().is_some(),
                "start must register the project before the merge"
            );
        }

        // The merge success path rebuilds main with the real scan, so a fresh
        // main graph survives `post_rebuild_guard`; with the step done, the
        // registry row's removal is what this test asserts.
        project_merge_at(&repo.apg_root(), "reg-merge", Some(&start_scan_locked)).unwrap();

        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        assert!(
            reg.get("reg-merge").unwrap().is_none(),
            "a merged project's registry row must be removed"
        );
        assert!(
            reg.get("main").unwrap().is_some(),
            "the built-in `main` row must stay"
        );
        drop(reg);
        assert_project_gone(&repo, "reg-merge");
        testutil::remove(&repo);
    }

    /// A deleted (abandoned) project's registry row is removed after the
    /// worktree and branch are gone.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/delete/registry); run via cargo test-e2e"]
    fn registry_delete_removes_the_project_row() {
        let repo = Repo::new("registry-delete");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "doomed");
        start_scan(&repo.root).unwrap();

        project_start_at(&repo.apg_root(), "doomed").unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            assert!(
                reg.get("doomed").unwrap().is_some(),
                "start must register the project before the delete"
            );
        }

        project_delete_at(&repo.apg_root(), "doomed").unwrap();

        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        assert!(
            reg.get("doomed").unwrap().is_none(),
            "a deleted project's registry row must be removed"
        );
        drop(reg);
        assert_project_gone(&repo, "doomed");
        testutil::remove(&repo);
    }

    /// `apg project resolve <name>` prints exactly the registered worktree path;
    /// an unknown name exits non-zero naming the project, the registry and the
    /// registered names (`<none>` on an empty registry).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry); run via cargo test-e2e"]
    fn registry_resolve_prints_exactly_the_registered_worktree() {
        let repo = Repo::new("registry-resolve");
        let reg_path = registry_path_of(&repo);
        assert!(!reg_path.exists(), "the fixture starts with no registry");

        // An absent registry reads as empty: `<none>`.
        let empty = testutil::ApgCommand::new(&["project", "resolve", "nope"])
            .cwd(&repo.root)
            .output();
        assert!(
            !empty.status.success(),
            "an unknown name must exit non-zero"
        );
        let stderr = String::from_utf8_lossy(&empty.stderr);
        assert!(stderr.contains("nope"), "{stderr}");
        assert!(
            stderr.contains(&reg_path.display().to_string()),
            "the refusal must name the registry path: {stderr}"
        );
        assert!(
            stderr.contains("<none>"),
            "an empty registry must report `<none>`: {stderr}"
        );

        let wt = repo.root.join("phantom-worktree");
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            reg.put(&registry::RegistryEntry::new("alpha", &wt))
                .unwrap();
        }

        let found = testutil::ApgCommand::new(&["project", "resolve", "alpha"])
            .cwd(&repo.root)
            .output();
        assert!(
            found.status.success(),
            "resolve alpha: {}",
            String::from_utf8_lossy(&found.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&found.stdout).trim(),
            wt.display().to_string(),
            "resolve must print exactly the registered worktree path"
        );

        // A registered registry lists its names on an unknown lookup.
        let unknown = testutil::ApgCommand::new(&["project", "resolve", "nope"])
            .cwd(&repo.root)
            .output();
        assert!(!unknown.status.success());
        let stderr = String::from_utf8_lossy(&unknown.stderr);
        assert!(
            stderr.contains("alpha"),
            "the refusal must list the registered names: {stderr}"
        );
        testutil::remove(&repo);
    }

    /// Four simultaneous read-only `apg project resolve` calls over one
    /// registered project all resolve: every child succeeds and prints exactly
    /// the registered worktree path, so the registry read class serves
    /// concurrent readers.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry); run via cargo test-e2e"]
    fn registry_resolve_serves_four_concurrent_read_only_calls() {
        let repo = Repo::new("registry-resolve-concurrent");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        testutil::scan_checkout(&repo.root).unwrap();

        // The registry holds the canonicalised worktree, so the `/var` →
        // `/private/var` temp symlink cannot split the store from the path
        // `resolve` prints.
        let wt_canon = repo.start_project("shared").canonicalize().unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            reg.put(&registry::RegistryEntry::new("shared", &wt_canon))
                .unwrap();
        }

        // Spawn all four before waiting on any: every child is live at the
        // same time, so the reads genuinely overlap rather than run one after
        // another.
        let mut children: Vec<_> = (0..4)
            .map(|_| {
                testutil::ApgCommand::new(&["project", "resolve", "shared"])
                    .cwd(&repo.root)
                    .spawn()
            })
            .collect();

        let expected = wt_canon.display().to_string();
        for (i, child) in children.drain(..).enumerate() {
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "concurrent resolve #{i} must succeed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                expected,
                "concurrent resolve #{i} must print exactly the registered worktree path"
            );
        }

        testutil::remove(&repo);
    }

    /// `apg project reconstruct` rebuilds the rows from the git worktree list —
    /// the main checkout as `main` plus each live project, both ownerless — and
    /// drops a stale row that no worktree backs.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/reconstruct/registry); run via cargo test-e2e"]
    fn registry_reconstruct_rebuilds_rows_from_the_worktree_list() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("registry-reconstruct");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "live");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "live").unwrap();
        // A stale row no worktree backs: reconstruct must drop it.
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            reg.put(&registry::RegistryEntry::new(
                "ghost",
                repo.root.join("bogus-worktree"),
            ))
            .unwrap();
        }

        let out = testutil::ApgCommand::new(&["project", "reconstruct"])
            .cwd(&repo.root)
            .output();
        assert!(
            out.status.success(),
            "project reconstruct: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
        let mut rows = reg.entries().unwrap();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["live", "main"],
            "reconstruct rebuilds from the worktree list"
        );
        let main = rows.iter().find(|r| r.name == "main").unwrap();
        assert_eq!(main.worktree, repo.root.canonicalize().unwrap());
        assert_eq!(main.branch.as_deref(), Some("main"));
        assert_eq!(main.owner, None);
        assert!(main.created_at > 0);
        let live = rows.iter().find(|r| r.name == "live").unwrap();
        assert_eq!(live.worktree, wt.canonicalize().unwrap());
        assert_eq!(live.branch.as_deref(), Some("live"));
        assert_eq!(live.owner, None, "a reconstructed project is ownerless");
        assert!(
            reg.get("ghost").unwrap().is_none(),
            "reconstruct must drop a row no worktree backs"
        );
        drop(reg);
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // project-binding (e2e): with `APG_PROJECT` present a read binds to the
    // registered project's worktree. `apg plan render <project> --out -` is the
    // driver — it calls `require_project` before touching any store and needs
    // no `db.lbug`, so every refusal is proven without a database.
    // ------------------------------------------------------------------

    /// A valid row resolves the bound read to its own worktree: with
    /// `APG_PROJECT=alpha` and the caller on the main checkout, `plan render`
    /// reads the registered worktree's plan store (its title), never main's.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_binding_valid_row_resolves_to_its_worktree() {
        let repo = Repo::new("bind-valid");
        let wt = repo.start_project("alpha");

        // Distinct deliverables prove which store the bound read touched.
        specs::write_jsonl(
            &specs::plan_store_dir(&repo.apg_root()).join("phase-1.jsonl"),
            &plan_with_deliverable("alpha", "Main alpha plan"),
        )
        .unwrap();
        specs::write_jsonl(
            &specs::plan_store_dir(&repo.project_apg_root("alpha")).join("phase-1.jsonl"),
            &plan_with_deliverable("alpha", "Worktree alpha plan"),
        )
        .unwrap();

        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            row.owner = Some("session-owner".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "session-owner")
            .output();
        assert!(
            out.status.success(),
            "a valid bound read must succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("# Plan — alpha") && stdout.contains("| Worktree alpha plan |"),
            "the bound read must render the registered worktree's store: {stdout}"
        );
        assert!(
            !stdout.contains("Main alpha plan"),
            "the bound read must never render main's store: {stdout}"
        );

        testutil::remove(&repo);
    }

    /// A stale row is refused before any store is read: a wrong worktree path
    /// and a wrong branch each refuse naming the project, the worktree and the
    /// branch (the row's, and for the branch case the actual checkout).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_binding_mismatched_worktree_and_branch_refuse() {
        let repo = Repo::new("bind-mismatch");
        let wt = repo.start_project("alpha");
        let wt_canon = wt.canonicalize().unwrap();
        let reg_path = registry_path_of(&repo);
        let render = || {
            testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
                .cwd(&repo.root)
                .env("APG_PROJECT", "alpha")
                .output()
        };

        // (a) The row's worktree is not the live linked worktree of that name.
        let bogus_wt = repo.root.join("not-a-worktree");
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", &bogus_wt);
            row.branch = Some("alpha".to_string());
            row.owner = Some("session-owner".to_string());
            reg.put(&row).unwrap();
        }
        let out = render();
        assert!(!out.status.success(), "a mismatched worktree must refuse");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("alpha"), "{stderr}");
        assert!(
            stderr.contains(&bogus_wt.display().to_string()),
            "the refusal must name the row's worktree: {stderr}"
        );
        assert!(
            stderr.contains("branch `alpha`"),
            "the refusal must name the row's branch: {stderr}"
        );

        // (b) The row's branch differs from the linked worktree's checkout.
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", &wt_canon);
            row.branch = Some("wrong-branch".to_string());
            row.owner = Some("session-owner".to_string());
            reg.put(&row).unwrap();
        }
        let out = render();
        assert!(!out.status.success(), "a mismatched branch must refuse");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("alpha"), "{stderr}");
        assert!(
            stderr.contains(&wt_canon.display().to_string()),
            "the refusal must name the worktree: {stderr}"
        );
        assert!(
            stderr.contains("wrong-branch"),
            "the refusal must name the row's recorded branch: {stderr}"
        );
        assert!(
            stderr.contains("checked out"),
            "the refusal must name the actual branch mismatch: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// With the registry file lost a bound read refuses, naming the registry
    /// path, and prints nothing from the main checkout's store — there is no
    /// fallback.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/registry/process); run via cargo test-e2e"]
    fn project_binding_lost_registry_refuses_with_no_fallback_to_main() {
        let repo = Repo::new("bind-lost-registry");
        // Main holds a renderable plan; a fallback would print it.
        specs::write_jsonl(
            &specs::plan_store_dir(&repo.apg_root()).join("phase-1.jsonl"),
            &plan_with_deliverable("main", "Main fallback plan"),
        )
        .unwrap();
        let reg_path = registry_path_of(&repo);
        {
            let reg = registry::Registry::open(&reg_path).unwrap();
            let mut row = registry::RegistryEntry::new("main", repo.root.canonicalize().unwrap());
            row.branch = Some("main".to_string());
            reg.put(&row).unwrap();
        }
        std::fs::remove_file(&reg_path).unwrap();
        assert!(!reg_path.exists(), "the registry file must be gone");

        let out = testutil::ApgCommand::new(&["plan", "render", "main", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "main")
            .output();
        assert!(
            !out.status.success(),
            "a lost registry must refuse a bound read"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&reg_path.display().to_string()),
            "the refusal must name the registry path: {stderr}"
        );
        assert!(stderr.contains("does not exist"), "{stderr}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.trim().is_empty(),
            "a refused bound read must print nothing from main's store: {stdout}"
        );

        testutil::remove(&repo);
    }

    /// A row owned by another session refuses a caller whose session differs
    /// and whose ancestor chain is empty, naming the project and the owner.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_binding_unauthorised_session_refuses() {
        let repo = Repo::new("bind-unauthorised");
        let wt = repo.start_project("alpha");
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            row.owner = Some("other-session".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "caller-session")
            .output();
        assert!(
            !out.status.success(),
            "a non-owning session must be refused"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("alpha"), "{stderr}");
        assert!(
            stderr.contains("other-session"),
            "the refusal must name the owner: {stderr}"
        );
        assert!(
            stderr.contains("apg project claim alpha"),
            "the refusal must carry the claim fix line: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// The built-in `main` row (ownerless) stays readable by every session —
    /// including from inside a project worktree — so `APG_PROJECT=main` reads
    /// the main checkout's store from any caller identity.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_binding_main_row_readable_from_every_session_and_worktree() {
        let repo = Repo::new("bind-main-readable");
        let wt = repo.start_project("alpha");
        specs::write_jsonl(
            &specs::plan_store_dir(&repo.apg_root()).join("phase-1.jsonl"),
            &plan_with_deliverable("main", "Main home plan"),
        )
        .unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("main", repo.root.canonicalize().unwrap());
            row.branch = Some("main".to_string());
            reg.put(&row).unwrap();
        }

        // Run inside the project worktree (its own `apg/.trans` marker makes
        // walk-up resolve the worktree layout) under two session identities and
        // with no session at all.
        for session in [Some("session-a"), Some("session-b"), None] {
            let mut cmd = testutil::ApgCommand::new(&["plan", "render", "main", "--out", "-"])
                .cwd(&wt)
                .env("APG_PROJECT", "main");
            if let Some(s) = session {
                cmd = cmd.env("APG_CALLER_SESSION", s);
            }
            let out = cmd.output();
            assert!(
                out.status.success(),
                "main must stay readable for session {session:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("# Plan — main") && stdout.contains("| Main home plan |"),
                "main's store must render from inside the worktree for {session:?}: {stdout}"
            );
        }

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // project-claim (e2e): `apg project claim` replaces the row's single
    // owner. Reconstruct leaves every row ownerless (so any bound use is
    // refused until claimed); a claim reports the previous owner and ends
    // the previous owner's authorisation.
    // ------------------------------------------------------------------

    /// `apg project reconstruct` rebuilds the live project's row ownerless, and
    /// every bound use is refused until it is claimed: the refusal names the
    /// project, the ownerless state, the caller's branch and one claim fix line.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/reconstruct/registry/process); run via cargo test-e2e"]
    fn project_claim_ownerless_reconstructed_project_refuses_every_use_until_claimed() {
        let repo = Repo::new("claim-ownerless");
        let wt = repo.start_project("alpha");

        // Seed an owned row so the reconstruct's owner reset is observable.
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            row.owner = Some("session-a".to_string());
            reg.put(&row).unwrap();
        }
        let rebuilt = testutil::ApgCommand::new(&["project", "reconstruct"])
            .cwd(&repo.root)
            .output();
        assert!(
            rebuilt.status.success(),
            "project reconstruct: {}",
            String::from_utf8_lossy(&rebuilt.stderr)
        );
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let row = reg
                .get("alpha")
                .unwrap()
                .expect("reconstruct must register the live linked worktree");
            assert_eq!(row.owner, None, "a reconstructed project is ownerless");
            assert_eq!(row.branch.as_deref(), Some("alpha"));
            assert_eq!(row.worktree, wt.canonicalize().unwrap());
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "session-a")
            .output();
        assert!(
            !out.status.success(),
            "an ownerless project must refuse every bound use until it is claimed"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("project `alpha`"), "{stderr}");
        assert!(
            stderr.contains("registered with no owner"),
            "the refusal must name the ownerless state: {stderr}"
        );
        assert!(
            stderr.contains("until it is claimed"),
            "the refusal must say no session may use it until it is claimed: {stderr}"
        );
        assert!(
            stderr.contains("branch `main`"),
            "the refusal must name the caller's branch: {stderr}"
        );
        assert_eq!(
            stderr.matches("apg project claim alpha").count(),
            1,
            "the refusal must carry exactly one claim fix line: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// A claim replaces the single owner: the first claim reports
    /// `previous owner: none`, a second claim reports the first session, and the
    /// row carries exactly the latest owner.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_claim_replaces_the_single_owner_and_reports_the_previous_owner() {
        let repo = Repo::new("claim-replaces");
        let wt = repo.start_project("alpha");
        // The row a reconstruct leaves: live worktree, its branch, no owner.
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            reg.put(&row).unwrap();
        }
        let claim = |session: &str| {
            testutil::ApgCommand::new(&["project", "claim", "alpha"])
                .cwd(&repo.root)
                .env("APG_CALLER_SESSION", session)
                .output()
        };
        let owner_of = || {
            registry::Registry::open(&registry_path_of(&repo))
                .unwrap()
                .get("alpha")
                .unwrap()
                .expect("alpha must stay registered")
                .owner
        };

        let first = claim("session-a");
        assert!(
            first.status.success(),
            "the first claim: {}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&first.stdout).trim(),
            "Project `alpha` claimed by session `session-a` (previous owner: none).",
            "the first claim must report the previous owner as none"
        );
        assert_eq!(owner_of(), Some("session-a".to_string()));

        let second = claim("session-b");
        assert!(
            second.status.success(),
            "the second claim: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&second.stdout).trim(),
            "Project `alpha` claimed by session `session-b` (previous owner: session-a).",
            "the second claim must report the session it replaced"
        );
        assert_eq!(
            owner_of(),
            Some("session-b".to_string()),
            "the row must carry exactly the latest owner"
        );

        testutil::remove(&repo);
    }

    /// A claim ends the previous owner's authorisation: after `session-b`
    /// claims, `session-a` is refused naming `session-b` and the claim fix line,
    /// while `session-b` reads the registered worktree's plan store.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/process); run via cargo test-e2e"]
    fn project_claim_ends_the_previous_owners_authorisation() {
        let repo = Repo::new("claim-authorisation");
        let wt = repo.start_project("alpha");
        // Distinct deliverables prove which store an authorised read touched.
        specs::write_jsonl(
            &specs::plan_store_dir(&repo.apg_root()).join("phase-1.jsonl"),
            &plan_with_deliverable("alpha", "Main alpha plan"),
        )
        .unwrap();
        specs::write_jsonl(
            &specs::plan_store_dir(&repo.project_apg_root("alpha")).join("phase-1.jsonl"),
            &plan_with_deliverable("alpha", "Worktree alpha plan"),
        )
        .unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            reg.put(&row).unwrap();
        }
        for session in ["session-a", "session-b"] {
            let out = testutil::ApgCommand::new(&["project", "claim", "alpha"])
                .cwd(&repo.root)
                .env("APG_CALLER_SESSION", session)
                .output();
            assert!(
                out.status.success(),
                "claim by {session}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let render = |session: &str| {
            testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
                .cwd(&repo.root)
                .env("APG_PROJECT", "alpha")
                .env("APG_CALLER_SESSION", session)
                .output()
        };

        let refused = render("session-a");
        assert!(
            !refused.status.success(),
            "the previous owner's authorisation must end after the claim"
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("owned by session `session-b`"),
            "the refusal must name the new owner: {stderr}"
        );
        assert!(
            !stderr.contains("owned by session `session-a`"),
            "the refusal must not name the previous owner: {stderr}"
        );
        assert!(
            stderr.contains("apg project claim alpha"),
            "the refusal must carry the claim fix line: {stderr}"
        );

        let allowed = render("session-b");
        assert!(
            allowed.status.success(),
            "the new owner must be authorised: {}",
            String::from_utf8_lossy(&allowed.stderr)
        );
        let stdout = String::from_utf8_lossy(&allowed.stdout);
        assert!(
            stdout.contains("# Plan — alpha") && stdout.contains("| Worktree alpha plan |"),
            "the authorised read must render the registered worktree's store: {stdout}"
        );
        assert!(
            !stdout.contains("Main alpha plan"),
            "the authorised read must never render main's store: {stdout}"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // missing-worktree-database (e2e): a bound read and a durable write
    // target the registered worktree's own `db.lbug`; its absence is that
    // project's refusal, named with the database path and the scan fix, never
    // a fall-through to the main checkout's database.
    // ------------------------------------------------------------------

    /// A bound `apg query` on a worktree with no database refuses, naming the
    /// project, the worktree, the worktree's database path and the `apg scan`
    /// fix line — and prints nothing, though the main checkout's database
    /// exists and would answer the same query.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn missing_worktree_database_query_refuses_named_without_falling_through() {
        let (repo, wt_canon, wt_db) = missing_worktree_db_fixture("missing-db-query");

        let out = testutil::ApgCommand::new(&["query", "MATCH (n:Scan) RETURN n.git_sha"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "session-a")
            .output();
        assert!(
            !out.status.success(),
            "a bound read on a worktree with no database must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("project `alpha`"), "{stderr}");
        assert!(
            stderr.contains(&wt_canon.display().to_string()),
            "the refusal must name the worktree: {stderr}"
        );
        assert!(
            stderr.contains(&wt_db.display().to_string()),
            "the refusal must name the worktree's database path: {stderr}"
        );
        assert!(
            stderr.contains(&format!(
                "Fix: run `apg scan` inside `{}`",
                wt_canon.display()
            )),
            "the refusal must carry the scan fix line: {stderr}"
        );
        // Main's database exists and answers this query; an empty stdout proves
        // the read never fell through to it.
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.trim().is_empty(),
            "a refused bound read must not answer from main's database: {stdout}"
        );

        testutil::remove(&repo);
    }

    /// A bound durable write on the same missing worktree database refuses
    /// immediately, naming the worktree's missing `db.lbug` and the `apg scan`
    /// fix line, and creates no database (it never falls through to the main
    /// checkout's, and there is no session to start).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn missing_worktree_database_write_refuses_named_without_creating_one() {
        let (repo, wt_canon, wt_db) = missing_worktree_db_fixture("missing-db-write");

        // A per-invocation write opens read-only, then upgrades under the
        // blocking lock and opens the database write-capable; the missing
        // database is refused before any node file is written or committed.
        let out = testutil::ApgCommand::new(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "timer",
            "--body",
            "A workitem can be started",
        ])
        .cwd(&wt_canon)
        .env("APG_PROJECT", "alpha")
        .env("APG_CALLER_SESSION", "session-a")
        .output();
        assert!(
            !out.status.success(),
            "a durable write on a worktree with no database must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&wt_db.display().to_string()),
            "the refusal must name the missing database: {stderr}"
        );
        assert!(
            stderr.contains("run `apg scan` first"),
            "the refusal must carry the scan fix line: {stderr}"
        );
        assert!(
            !wt_db.exists(),
            "a refused write must create no database: {}",
            wt_db.display()
        );
        let wt_apg = wt_canon.join(specs::LAYOUT);
        assert!(
            !layers::node_file_path(&wt_apg, layers::Layer::Requirements, "requirement", "timer")
                .exists(),
            "a refused write must land no node file"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // project-context refusals (e2e): every guarded mutation on the default
    // branch, and every bound mutation/read refused by the registry binding,
    // names the caller's current branch plus exactly one fix line.
    // ------------------------------------------------------------------

    /// A guarded plan mutation on the default branch refuses naming `main` and
    /// one `apg project start` fix line (`require_project_context`'s
    /// default-branch arm).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_plan_add_on_default_branch_names_main_and_start() {
        let repo = Repo::new("refusal-plan-add-main");
        let out = testutil::ApgCommand::new(&[
            "plan",
            "phase",
            "add",
            "demo",
            "1",
            "--title",
            "P",
            "--deliverable",
            "D",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            !out.status.success(),
            "a plan mutation on the default branch must refuse"
        );
        assert_refusal_contract(
            &String::from_utf8_lossy(&out.stderr),
            "main",
            "apg project start",
        );
        testutil::remove(&repo);
    }

    /// A guarded review mutation on the default branch refuses on the same
    /// context arm, before any argument or store resolution (`apg review add`
    /// carries no target here).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_review_add_on_default_branch_names_main_and_start() {
        let repo = Repo::new("refusal-review-add-main");
        let out = testutil::ApgCommand::new(&["review", "add"])
            .cwd(&repo.root)
            .output();
        assert!(
            !out.status.success(),
            "a review mutation on the default branch must refuse"
        );
        assert_refusal_contract(
            &String::from_utf8_lossy(&out.stderr),
            "main",
            "apg project start",
        );
        testutil::remove(&repo);
    }

    /// A guarded node mutation on the default branch refuses on the same
    /// context arm, before the per-invocation session opens.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_node_add_on_default_branch_names_main_and_start() {
        let repo = Repo::new("refusal-node-add-main");
        let out = testutil::ApgCommand::new(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "x",
            "--body",
            "y",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            !out.status.success(),
            "a node mutation on the default branch must refuse"
        );
        assert_refusal_contract(
            &String::from_utf8_lossy(&out.stderr),
            "main",
            "apg project start",
        );
        testutil::remove(&repo);
    }

    /// A bound mutation whose caller stands on `main` rather than in the
    /// registered row's worktree refuses naming the caller's branch, the row's
    /// worktree and branch, and exactly one `apg project start alpha`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_bound_mutation_outside_the_worktree_names_main_and_start() {
        let repo = Repo::new("refusal-bound-mutation-main");
        let wt = repo.start_project("alpha");
        let wt_canon = wt.canonicalize().unwrap();
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", &wt_canon);
            row.branch = Some("alpha".to_string());
            row.owner = Some("session-a".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&[
            "plan",
            "phase",
            "add",
            "alpha",
            "1",
            "--title",
            "P",
            "--deliverable",
            "D",
        ])
        .cwd(&repo.root)
        .env("APG_PROJECT", "alpha")
        .env("APG_CALLER_SESSION", "session-a")
        .output();
        assert!(
            !out.status.success(),
            "a bound mutation from outside the row's worktree must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_refusal_contract(&stderr, "main", "apg project start alpha");
        assert!(
            stderr.contains(&wt_canon.display().to_string()),
            "the refusal must name the row's worktree: {stderr}"
        );
        assert!(
            stderr.contains("branch `alpha`"),
            "the refusal must name the row's branch: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// A bound read of an ownerless row refuses naming the caller's branch and
    /// exactly one `apg project claim alpha` (`require_owner`'s ownerless arm).
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_bound_read_ownerless_names_main_and_claim() {
        let repo = Repo::new("refusal-bound-ownerless");
        let wt = repo.start_project("alpha");
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .output();
        assert!(
            !out.status.success(),
            "a bound read of an ownerless row must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_refusal_contract(&stderr, "main", "apg project claim alpha");
        assert!(
            stderr.contains("no owner"),
            "the refusal must name the ownerless state: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// A bound read of a row owned by another session refuses naming the
    /// caller's branch, the owner, and exactly one `apg project claim alpha`.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_bound_read_other_owner_names_main_and_claim() {
        let repo = Repo::new("refusal-bound-other-owner");
        let wt = repo.start_project("alpha");
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = registry::RegistryEntry::new("alpha", wt.canonicalize().unwrap());
            row.branch = Some("alpha".to_string());
            row.owner = Some("other-session".to_string());
            reg.put(&row).unwrap();
        }

        let out = testutil::ApgCommand::new(&["plan", "render", "alpha", "--out", "-"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "alpha")
            .env("APG_CALLER_SESSION", "session-a")
            .output();
        assert!(
            !out.status.success(),
            "a bound read owned by another session must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_refusal_contract(&stderr, "main", "apg project claim alpha");
        assert!(
            stderr.contains("other-session"),
            "the refusal must name the owner: {stderr}"
        );

        testutil::remove(&repo);
    }

    /// The detached/unborn-HEAD refusal is the one project-context family with
    /// no branch clause — a checkout with no branch cannot name the caller's
    /// current branch — so it asserts the fix contract alone.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn project_context_refusal_unborn_head_has_one_fix_and_no_branch_clause() {
        let root = std::env::temp_dir().join(format!("apg-refusal-unborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut opts = git2::RepositoryInitOptions::new();
        opts.initial_head("refs/heads/main");
        git2::Repository::init_opts(&root, &opts).unwrap();
        std::fs::create_dir_all(root.join(specs::LAYOUT).join(specs::TRANS)).unwrap();

        let out = testutil::ApgCommand::new(&[
            "plan",
            "phase",
            "add",
            "demo",
            "1",
            "--title",
            "P",
            "--deliverable",
            "D",
        ])
        .cwd(&root)
        .output();
        assert!(
            !out.status.success(),
            "a mutation on an unborn HEAD must refuse"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("detached or unborn HEAD"), "{stderr}");
        assert!(stderr.contains("no project context"), "{stderr}");
        assert_eq!(
            stderr.matches("Fix:").count(),
            1,
            "exactly one fix line expected: {stderr}"
        );
        assert_eq!(
            stderr.matches("apg project start").count(),
            1,
            "exactly one `apg project start` expected: {stderr}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------------
    // phase-9 backlog project integration: start claim / delete abandonment /
    // merge completion, in durable mode against scratch /tmp repos and
    // asserted from each commit's tree (never the working tree).
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_start_claim_commits_the_item_to_doing_in_one_local_commit() {
        let (base, repo_dir, home) = durable_scratch("claim-life", "life", "next");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let repo = git2::Repository::open(&repo_dir).unwrap();
        let pre = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            item_at(&repo, &pre, "life").state,
            apg::backlog::BacklogState::Next,
            "the fixture item starts in `next`"
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "life"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        // Exactly one local commit on the default branch: the claim commit,
        // parented on the pre-claim tip.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let claim = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            commits_between(&repo, claim.id(), pre.id()),
            vec![claim.id()],
            "start adds exactly one commit to the default branch"
        );
        assert_eq!(claim.parent_count(), 1);
        assert_eq!(claim.parent(0).unwrap().id(), pre.id());

        // The claim commit's tree carries the item in `doing` and records no
        // bucket.
        let claimed = item_at(&repo, &claim, "life");
        assert_eq!(claimed.state, apg::backlog::BacklogState::Doing);
        assert!(
            !claimed.render().contains("bucket:"),
            "the claim writes no bucket: line: {}",
            claimed.render()
        );
        // The pre-claim commit still carries the untouched item.
        assert_eq!(
            item_at(&repo, &pre, "life").state,
            apg::backlog::BacklogState::Next
        );

        // The new project branch inherits the claim commit: its tip IS that
        // commit, so the branch is cut from the tree that carries the claim.
        let branch = repo.find_branch("life", git2::BranchType::Local).unwrap();
        let branch_tip = branch.get().peel_to_commit().unwrap();
        assert_eq!(
            branch_tip.id(),
            claim.id(),
            "the project branch is cut from the commit that carries the claim"
        );
        assert_eq!(
            item_at(&repo, &branch_tip, "life").state,
            apg::backlog::BacklogState::Doing
        );

        // Nothing was pushed: the scratch repo has no remote at all.
        assert_eq!(
            repo.remotes().unwrap().len(),
            0,
            "the claim is local-only: nothing was pushed"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_delete_abandons_the_claimed_item_as_done_with_reason_dropped() {
        let (base, repo_dir, home) = durable_scratch("delete-life", "abandon", "now");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "abandon"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        let repo = git2::Repository::open(&repo_dir).unwrap();
        let claimed = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            item_at(&repo, &claimed, "abandon").state,
            apg::backlog::BacklogState::Doing
        );

        let delete = warm_run(&repo_dir, &home, &["project", "delete", "abandon"]);
        assert!(
            delete.status.success(),
            "project delete: {}{}",
            String::from_utf8_lossy(&delete.stdout),
            String::from_utf8_lossy(&delete.stderr)
        );

        // The abandonment is one local commit on the default branch whose tree
        // lands the linked `doing` item `done` with reason `dropped`.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let abandoned_commit = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            commits_between(&repo, abandoned_commit.id(), claimed.id()),
            vec![abandoned_commit.id()],
            "delete abandonment adds exactly one commit to the default branch"
        );
        assert_eq!(abandoned_commit.parent_count(), 1);
        assert_eq!(
            abandoned_commit.parent(0).unwrap().id(),
            claimed.id(),
            "the abandonment commit is parented on the claim commit"
        );
        let abandoned = item_at(&repo, &abandoned_commit, "abandon");
        assert_eq!(abandoned.state, apg::backlog::BacklogState::Done);
        assert_eq!(
            abandoned.reason,
            Some(apg::backlog::BacklogReason::Dropped),
            "the abandoned item records `reason: dropped`"
        );
        let rendered = abandoned.render();
        assert!(
            rendered.contains("reason: dropped") && !rendered.contains("bucket:"),
            "the abandoned item carries `reason: dropped` and no bucket line: {rendered}"
        );
        assert!(
            !repo_dir
                .join(specs::LAYOUT)
                .join(".worktrees")
                .join("abandon")
                .exists(),
            "the deleted project's worktree is removed"
        );
        assert!(
            repo.find_branch("abandon", git2::BranchType::Local)
                .is_err(),
            "the deleted project's branch is removed"
        );
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        assert_eq!(
            registry::Registry::open(&reg_path)
                .unwrap()
                .get("abandon")
                .unwrap(),
            None,
            "the deleted project's registry row is gone"
        );

        // The item is terminal, so re-starting the abandoned project is refused
        // and leaves the item, the default branch and the workspace unchanged.
        let restart = warm_run(&repo_dir, &home, &["project", "start", "abandon"]);
        assert!(
            !restart.status.success(),
            "re-starting an abandoned project is refused: {}{}",
            String::from_utf8_lossy(&restart.stdout),
            String::from_utf8_lossy(&restart.stderr)
        );
        let err = String::from_utf8_lossy(&restart.stderr);
        assert!(err.contains("`abandon`"), "refusal names the item: {err}");
        assert!(
            err.contains("`done` is terminal"),
            "refusal names terminal done: {err}"
        );
        assert!(
            err.contains("keep it finished") && err.contains("add a new item"),
            "refusal names the keep-finished and add-new paths: {err}"
        );
        let item_path = repo_dir
            .join(specs::LAYOUT)
            .join("backlog")
            .join("abandon.md");
        assert_eq!(
            std::fs::read_to_string(&item_path).unwrap(),
            rendered,
            "the refused re-start leaves the abandoned item byte-identical"
        );
        let repo = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().id(),
            abandoned_commit.id(),
            "a refused re-start makes no commit on the default branch"
        );
        assert!(
            repo.find_branch("abandon", git2::BranchType::Local)
                .is_err(),
            "a refused re-start creates no project branch"
        );
        assert!(
            !repo_dir
                .join(specs::LAYOUT)
                .join(".worktrees")
                .join("abandon")
                .exists(),
            "a refused re-start creates no worktree"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_delete_abandons_a_doing_blocked_item_as_done_with_reason_dropped() {
        let (base, repo_dir, home) = durable_scratch("delete-doing-blocked", "foo", "now");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "foo"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        // Mark the linked item `doing.blocked` with a recorded reason (the
        // durable queue is tracked, so commit the blocked item on main).
        let item_path = repo_dir.join(specs::LAYOUT).join("backlog").join("foo.md");
        std::fs::write(
            &item_path,
            "---\nstate: doing\nrank: 10\nkind: feature\nsubstate: blocked\nblocked: reason waiting on review\n---\nfoo body\n",
        )
        .unwrap();
        warm_commit_all(&repo_dir, "block backlog item foo");
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let blocked_commit = repo.head().unwrap().peel_to_commit().unwrap();
        let blocked = item_at(&repo, &blocked_commit, "foo");
        assert_eq!(blocked.state, apg::backlog::BacklogState::Doing);
        assert_eq!(blocked.substate, Some(apg::backlog::DoingStatus::Blocked));
        assert_eq!(
            blocked.blocked_reason,
            Some(apg::backlog::BlockedReason::Explicit(
                "waiting on review".to_string()
            ))
        );

        let delete = warm_run(&repo_dir, &home, &["project", "delete", "foo"]);
        assert!(
            delete.status.success(),
            "project delete: {}{}",
            String::from_utf8_lossy(&delete.stdout),
            String::from_utf8_lossy(&delete.stderr)
        );

        // The abandonment is exactly one local commit on the default branch
        // whose tree lands the blocked `doing` item `done` with reason
        // `dropped` and clears the blocked record.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let abandoned_commit = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            commits_between(&repo, abandoned_commit.id(), blocked_commit.id()),
            vec![abandoned_commit.id()],
            "delete abandonment adds exactly one commit to the default branch"
        );
        assert_eq!(abandoned_commit.parent_count(), 1);
        assert_eq!(
            abandoned_commit.parent(0).unwrap().id(),
            blocked_commit.id()
        );
        let abandoned = item_at(&repo, &abandoned_commit, "foo");
        assert_eq!(abandoned.state, apg::backlog::BacklogState::Done);
        assert_eq!(
            abandoned.reason,
            Some(apg::backlog::BacklogReason::Dropped),
            "the abandoned item records `reason: dropped`"
        );
        assert_eq!(abandoned.substate, None);
        assert_eq!(abandoned.blocked_reason, None);
        let rendered = abandoned.render();
        assert!(
            !rendered.contains("substate:")
                && !rendered.contains("blocked:")
                && !rendered.contains("bucket:"),
            "the abandoned item carries no substate/blocked/bucket line: {rendered}"
        );
        assert!(
            rendered.contains("reason: dropped"),
            "the abandoned item carries `reason: dropped`: {rendered}"
        );

        assert!(
            repo.find_branch("foo", git2::BranchType::Local).is_err(),
            "the deleted project's branch is removed"
        );
        assert!(
            !repo_dir
                .join(specs::LAYOUT)
                .join(".worktrees")
                .join("foo")
                .exists(),
            "the deleted project's worktree is removed"
        );
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        assert_eq!(
            registry::Registry::open(&reg_path)
                .unwrap()
                .get("foo")
                .unwrap(),
            None,
            "the deleted project's registry row is gone"
        );

        // The item is terminal, so re-starting is refused and changes nothing.
        let restart = warm_run(&repo_dir, &home, &["project", "start", "foo"]);
        assert!(
            !restart.status.success(),
            "re-starting an abandoned project is refused: {}{}",
            String::from_utf8_lossy(&restart.stdout),
            String::from_utf8_lossy(&restart.stderr)
        );
        let err = String::from_utf8_lossy(&restart.stderr);
        assert!(err.contains("`foo`"), "refusal names the item: {err}");
        assert!(
            err.contains("`done` is terminal"),
            "refusal names terminal done: {err}"
        );
        assert!(
            err.contains("keep it finished") && err.contains("add a new item"),
            "refusal names the keep-finished and add-new paths: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&item_path).unwrap(),
            rendered,
            "the refused re-start leaves the abandoned item byte-identical"
        );
        let repo = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().id(),
            abandoned_commit.id(),
            "a refused re-start makes no commit on the default branch"
        );
        assert!(
            repo.find_branch("foo", git2::BranchType::Local).is_err(),
            "a refused re-start creates no project branch"
        );
        assert!(
            !repo_dir
                .join(specs::LAYOUT)
                .join(".worktrees")
                .join("foo")
                .exists(),
            "a refused re-start creates no worktree"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_delete_leaves_the_queue_unchanged_when_the_item_is_absent() {
        let (base, repo_dir, home) = durable_scratch("delete-unlinked", "ghost", "now");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "ghost"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        // The linked item is gone (and the removal committed), so the project
        // has no item to abandon.
        let item_path = repo_dir
            .join(specs::LAYOUT)
            .join("backlog")
            .join("ghost.md");
        std::fs::remove_file(&item_path).unwrap();
        warm_commit_all(&repo_dir, "remove the linked backlog item");
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let before = repo.head().unwrap().peel_to_commit().unwrap().id();

        let delete = warm_run(&repo_dir, &home, &["project", "delete", "ghost"]);
        assert!(
            delete.status.success(),
            "project delete: {}{}",
            String::from_utf8_lossy(&delete.stdout),
            String::from_utf8_lossy(&delete.stderr)
        );

        // No item to abandon: delete adds no commit, writes no item file, and
        // removes the worktree, branch and registry row.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "an unlinked delete adds no commit to the default branch"
        );
        assert!(
            !item_path.exists(),
            "the absent item is not recreated by the delete"
        );
        assert!(
            repo.find_branch("ghost", git2::BranchType::Local).is_err(),
            "the deleted project's branch is removed"
        );
        assert!(
            !repo_dir
                .join(specs::LAYOUT)
                .join(".worktrees")
                .join("ghost")
                .exists(),
            "the deleted project's worktree is removed"
        );
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        assert_eq!(
            registry::Registry::open(&reg_path)
                .unwrap()
                .get("ghost")
                .unwrap(),
            None,
            "the deleted project's registry row is gone"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_delete_leaves_the_queue_unchanged_when_the_item_is_already_terminal() {
        let (base, repo_dir, home) = durable_scratch("delete-terminal", "late", "now");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "late"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        // Complete the linked item out-of-band so it is already terminal when
        // the project is deleted.
        let complete = warm_run(
            &repo_dir,
            &home,
            &["backlog", "complete", "late", "--dropped"],
        );
        assert!(
            complete.status.success(),
            "backlog complete: {}{}",
            String::from_utf8_lossy(&complete.stdout),
            String::from_utf8_lossy(&complete.stderr)
        );
        warm_commit_all(&repo_dir, "complete the linked item");
        let item_path = repo_dir.join(specs::LAYOUT).join("backlog").join("late.md");
        let before_item = std::fs::read_to_string(&item_path).unwrap();
        let parsed = apg::backlog::BacklogItem::parse(&item_path, &before_item).unwrap();
        assert_eq!(parsed.state, apg::backlog::BacklogState::Done);
        assert_eq!(parsed.reason, Some(apg::backlog::BacklogReason::Dropped));
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let before = repo.head().unwrap().peel_to_commit().unwrap().id();

        let delete = warm_run(&repo_dir, &home, &["project", "delete", "late"]);
        assert!(
            delete.status.success(),
            "project delete: {}{}",
            String::from_utf8_lossy(&delete.stdout),
            String::from_utf8_lossy(&delete.stderr)
        );

        // The item is already terminal, so delete leaves it byte-identical and
        // adds no commit, while removing the worktree, branch and registry row.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "deleting an already-terminal project adds no commit"
        );
        assert_eq!(
            std::fs::read_to_string(&item_path).unwrap(),
            before_item,
            "the already-terminal item file is untouched"
        );
        assert!(
            repo.find_branch("late", git2::BranchType::Local).is_err(),
            "the deleted project's branch is removed"
        );
        assert!(
            !repo_dir
                .join(specs::LAYOUT)
                .join(".worktrees")
                .join("late")
                .exists(),
            "the deleted project's worktree is removed"
        );
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        assert_eq!(
            registry::Registry::open(&reg_path)
                .unwrap()
                .get("late")
                .unwrap(),
            None,
            "the deleted project's registry row is gone"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_delete_requeue_returns_a_doing_item_to_each_pre_start_bucket() {
        for (dest, expected) in [
            ("now", apg::backlog::BacklogState::Now),
            ("next", apg::backlog::BacklogState::Next),
            ("later", apg::backlog::BacklogState::Later),
        ] {
            let (base, repo_dir, home) =
                durable_scratch(&format!("delete-requeue-{dest}"), "ticket", "next");
            let scan = warm_run(&repo_dir, &home, &["scan", "."]);
            assert!(
                scan.status.success(),
                "main scan: {}",
                String::from_utf8_lossy(&scan.stderr)
            );
            let start = warm_run(&repo_dir, &home, &["project", "start", "ticket"]);
            assert!(
                start.status.success(),
                "project start: {}{}",
                String::from_utf8_lossy(&start.stdout),
                String::from_utf8_lossy(&start.stderr)
            );

            // A blocked doing item carrying a stale completion reason and a
            // legacy bucket line: the requeue keeps its body and kind and
            // clears the reason, sub-state, blocked record and bucket.
            let item_path = repo_dir
                .join(specs::LAYOUT)
                .join("backlog")
                .join("ticket.md");
            std::fs::write(
                &item_path,
                "---\nstate: doing\nrank: 10\nkind: chore\nsubstate: blocked\nblocked: reason waiting on review\nreason: dropped\nbucket: next\n---\npatch the widget\n",
            )
            .unwrap();
            warm_commit_all(&repo_dir, "block backlog item ticket");
            let repo = git2::Repository::open(&repo_dir).unwrap();
            let before = repo.head().unwrap().peel_to_commit().unwrap();
            let blocked = item_at(&repo, &before, "ticket");
            assert_eq!(blocked.state, apg::backlog::BacklogState::Doing);
            assert_eq!(blocked.substate, Some(apg::backlog::DoingStatus::Blocked));
            assert_eq!(
                blocked.blocked_reason,
                Some(apg::backlog::BlockedReason::Explicit(
                    "waiting on review".to_string()
                ))
            );
            assert_eq!(blocked.reason, Some(apg::backlog::BacklogReason::Dropped));

            let delete = warm_run(
                &repo_dir,
                &home,
                &["project", "delete", "ticket", "--requeue", dest],
            );
            assert!(
                delete.status.success(),
                "project delete --requeue {dest}: {}{}",
                String::from_utf8_lossy(&delete.stdout),
                String::from_utf8_lossy(&delete.stderr)
            );

            // One local commit on the default branch: the item lands in `dest`,
            // body and kind preserved, every completion/doing field cleared.
            let repo = git2::Repository::open(&repo_dir).unwrap();
            let requeued_commit = repo.head().unwrap().peel_to_commit().unwrap();
            assert_eq!(
                commits_between(&repo, requeued_commit.id(), before.id()),
                vec![requeued_commit.id()],
                "requeue adds exactly one commit to the default branch"
            );
            assert_eq!(requeued_commit.parent_count(), 1);
            assert_eq!(requeued_commit.parent(0).unwrap().id(), before.id());
            let requeued = item_at(&repo, &requeued_commit, "ticket");
            assert_eq!(requeued.state, expected, "item lands in `{dest}`");
            assert_eq!(requeued.body, "patch the widget");
            assert_eq!(requeued.kind.as_deref(), Some("chore"));
            assert_eq!(requeued.reason, None);
            assert_eq!(requeued.substate, None);
            assert_eq!(requeued.blocked_reason, None);
            let rendered = requeued.render();
            assert!(
                !rendered.contains("reason:")
                    && !rendered.contains("substate:")
                    && !rendered.contains("blocked:")
                    && !rendered.contains("bucket:"),
                "the requeued item carries no reason/substate/blocked/bucket line: {rendered}"
            );
            assert!(
                rendered.contains("kind: chore"),
                "the requeued item keeps its kind: {rendered}"
            );
            assert!(
                !repo_dir
                    .join(specs::LAYOUT)
                    .join(".worktrees")
                    .join("ticket")
                    .exists(),
                "the deleted project's worktree is removed"
            );
            assert!(
                repo.find_branch("ticket", git2::BranchType::Local).is_err(),
                "the deleted project's branch is removed"
            );
            let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
            assert_eq!(
                registry::Registry::open(&reg_path)
                    .unwrap()
                    .get("ticket")
                    .unwrap(),
                None,
                "the deleted project's registry row is gone"
            );

            // The requeued item is claimable again: `project start` takes it
            // back to `doing.active`.
            let restart = warm_run(&repo_dir, &home, &["project", "start", "ticket"]);
            assert!(
                restart.status.success(),
                "re-claiming the requeued item into `{dest}`: {}{}",
                String::from_utf8_lossy(&restart.stdout),
                String::from_utf8_lossy(&restart.stderr)
            );
            let repo = git2::Repository::open(&repo_dir).unwrap();
            let reclaimed = repo.head().unwrap().peel_to_commit().unwrap();
            let claimed = item_at(&repo, &reclaimed, "ticket");
            assert_eq!(claimed.state, apg::backlog::BacklogState::Doing);
            assert_eq!(claimed.substate, Some(apg::backlog::DoingStatus::Active));
            assert_eq!(claimed.body, "patch the widget");
            assert_eq!(claimed.kind.as_deref(), Some("chore"));

            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_delete_refuses_an_invalid_requeue_destination_before_any_change() {
        let (base, repo_dir, home) = durable_scratch("delete-requeue-invalid", "keep", "now");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let start = warm_run(&repo_dir, &home, &["project", "start", "keep"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        let item_path = repo_dir.join(specs::LAYOUT).join("backlog").join("keep.md");
        let before_item = std::fs::read_to_string(&item_path).unwrap();
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let before = repo.head().unwrap().peel_to_commit().unwrap().id();
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("keep");
        assert!(
            wt.is_dir(),
            "the project worktree exists before the refusal"
        );

        for dest in ["doing", "done", "bogus"] {
            let delete = warm_run(
                &repo_dir,
                &home,
                &["project", "delete", "keep", "--requeue", dest],
            );
            assert!(
                !delete.status.success(),
                "`--requeue {dest}` must be refused: {}{}",
                String::from_utf8_lossy(&delete.stdout),
                String::from_utf8_lossy(&delete.stderr)
            );
            let err = String::from_utf8_lossy(&delete.stderr);
            assert!(err.contains("--requeue"), "refusal names the flag: {err}");
            assert!(
                err.contains(dest),
                "refusal names the destination `{dest}`: {err}"
            );
            assert!(
                err.contains("now, next, later"),
                "refusal names the accepted buckets: {err}"
            );
        }

        let missing = warm_run(
            &repo_dir,
            &home,
            &["project", "delete", "keep", "--requeue"],
        );
        assert!(
            !missing.status.success(),
            "a missing `--requeue` value must be refused: {}{}",
            String::from_utf8_lossy(&missing.stdout),
            String::from_utf8_lossy(&missing.stderr)
        );
        let err = String::from_utf8_lossy(&missing.stderr);
        assert!(
            err.contains("--requeue requires a destination"),
            "refusal names the missing value: {err}"
        );
        assert!(
            err.contains("now, next, later"),
            "refusal names the accepted buckets: {err}"
        );

        // Nothing changed: default branch, item file, worktree, branch and
        // registry row are all as they were before the refused deletes.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "a refused delete adds no commit to the default branch"
        );
        assert_eq!(
            std::fs::read_to_string(&item_path).unwrap(),
            before_item,
            "the linked item is byte-identical after the refused deletes"
        );
        assert!(wt.is_dir(), "the worktree survives the refused delete");
        assert!(
            repo.find_branch("keep", git2::BranchType::Local).is_ok(),
            "the branch survives the refused delete"
        );
        assert!(
            registry::Registry::open(&reg_path)
                .unwrap()
                .get("keep")
                .unwrap()
                .is_some(),
            "the registry row survives the refused delete"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_delete_requeue_leaves_the_queue_unchanged_when_the_item_is_absent() {
        let (base, repo_dir, home) = durable_scratch("delete-requeue-unlinked", "ghost", "now");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let start = warm_run(&repo_dir, &home, &["project", "start", "ghost"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        // The linked item is gone (and the removal committed), so the project
        // has no item to requeue.
        let item_path = repo_dir
            .join(specs::LAYOUT)
            .join("backlog")
            .join("ghost.md");
        std::fs::remove_file(&item_path).unwrap();
        warm_commit_all(&repo_dir, "remove the linked backlog item");
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let before = repo.head().unwrap().peel_to_commit().unwrap().id();

        let delete = warm_run(
            &repo_dir,
            &home,
            &["project", "delete", "ghost", "--requeue", "now"],
        );
        assert!(
            delete.status.success(),
            "project delete --requeue now: {}{}",
            String::from_utf8_lossy(&delete.stdout),
            String::from_utf8_lossy(&delete.stderr)
        );

        // No item to requeue: delete adds no commit, writes no item file, and
        // removes the worktree, branch and registry row.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "requeueing an absent item adds no commit to the default branch"
        );
        assert!(
            !item_path.exists(),
            "the absent item is not recreated by the requeue delete"
        );
        assert!(
            repo.find_branch("ghost", git2::BranchType::Local).is_err(),
            "the deleted project's branch is removed"
        );
        assert!(
            !repo_dir
                .join(specs::LAYOUT)
                .join(".worktrees")
                .join("ghost")
                .exists(),
            "the deleted project's worktree is removed"
        );
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        assert_eq!(
            registry::Registry::open(&reg_path)
                .unwrap()
                .get("ghost")
                .unwrap(),
            None,
            "the deleted project's registry row is gone"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_delete_requeue_leaves_the_queue_unchanged_when_the_item_is_already_terminal() {
        let (base, repo_dir, home) = durable_scratch("delete-requeue-terminal", "late", "now");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let start = warm_run(&repo_dir, &home, &["project", "start", "late"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        // Complete the linked item out-of-band so it is already terminal when
        // the project is deleted with `--requeue`.
        let complete = warm_run(
            &repo_dir,
            &home,
            &["backlog", "complete", "late", "--dropped"],
        );
        assert!(
            complete.status.success(),
            "backlog complete: {}{}",
            String::from_utf8_lossy(&complete.stdout),
            String::from_utf8_lossy(&complete.stderr)
        );
        warm_commit_all(&repo_dir, "complete the linked item");
        let item_path = repo_dir.join(specs::LAYOUT).join("backlog").join("late.md");
        let before_item = std::fs::read_to_string(&item_path).unwrap();
        let parsed = apg::backlog::BacklogItem::parse(&item_path, &before_item).unwrap();
        assert_eq!(parsed.state, apg::backlog::BacklogState::Done);
        assert_eq!(parsed.reason, Some(apg::backlog::BacklogReason::Dropped));
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let before = repo.head().unwrap().peel_to_commit().unwrap().id();

        let delete = warm_run(
            &repo_dir,
            &home,
            &["project", "delete", "late", "--requeue", "later"],
        );
        assert!(
            delete.status.success(),
            "project delete --requeue later: {}{}",
            String::from_utf8_lossy(&delete.stdout),
            String::from_utf8_lossy(&delete.stderr)
        );

        // The item is already terminal, so delete leaves it byte-identical and
        // adds no commit, while removing the worktree, branch and registry row.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        assert_eq!(
            repo.head().unwrap().peel_to_commit().unwrap().id(),
            before,
            "requeueing an already-terminal item adds no commit"
        );
        assert_eq!(
            std::fs::read_to_string(&item_path).unwrap(),
            before_item,
            "the already-terminal item file is untouched"
        );
        assert!(
            repo.find_branch("late", git2::BranchType::Local).is_err(),
            "the deleted project's branch is removed"
        );
        assert!(
            !repo_dir
                .join(specs::LAYOUT)
                .join(".worktrees")
                .join("late")
                .exists(),
            "the deleted project's worktree is removed"
        );
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());
        assert_eq!(
            registry::Registry::open(&reg_path)
                .unwrap()
                .get("late")
                .unwrap(),
            None,
            "the deleted project's registry row is gone"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "e2e tier: real git/worktree/merge; run via cargo test-e2e"]
    fn project_merge_lands_the_completed_item_inside_the_single_squash_commit() {
        let (base, repo_dir, home) = durable_scratch("merge-life", "blife", "next");
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "blife"]);
        assert!(
            start.status.success(),
            "project start: {}{}",
            String::from_utf8_lossy(&start.stdout),
            String::from_utf8_lossy(&start.stderr)
        );

        let wt_apg = repo_dir
            .join(specs::LAYOUT)
            .join(".worktrees")
            .join("blife")
            .join(specs::LAYOUT);
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let pre_merge = repo.head().unwrap().peel_to_commit().unwrap();

        // One branch commit: the whole-model-valid spec plus a verify-passing
        // plan (one phase with one task over the implemented-by target) —
        // exactly the merge fixture the CLI round trip uses.
        write_spec_node(&wt_apg, "blife", "go.scratch/a.A");
        write_plan(
            &wt_apg,
            "blife",
            &[
                Record::PlanPhase {
                    fqn: "blife/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the landed spec".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "blife/plan.phase-01.task-1".into(),
                    title: "touch go.scratch/a.A".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "blife/plan.phase-01.task-1".into(),
                    to: "go.scratch/a.A".into(),
                },
                Record::Contains {
                    from: "blife/plan.phase-01".into(),
                    to: "blife/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();

        // The branch still carries the item `doing`; the completion is the
        // merge's act, not something already on the branch.
        let branch_tip = repo
            .find_branch("blife", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap();
        assert_eq!(
            item_at(&repo, &branch_tip, "blife").state,
            apg::backlog::BacklogState::Doing
        );
        assert_eq!(
            commits_between(&repo, branch_tip.id(), pre_merge.id()).len(),
            1,
            "the branch authors exactly one commit beyond the claim"
        );

        testutil::issue_plan_stamps(&wt_apg, "blife").unwrap();
        let merge = warm_run(&repo_dir, &home, &["project", "merge", "blife"]);
        assert!(
            merge.status.success(),
            "project merge: {}{}",
            String::from_utf8_lossy(&merge.stdout),
            String::from_utf8_lossy(&merge.stderr)
        );

        // Exactly one squashed landing commit: single parent = the pre-merge
        // tip, so the completion is inside it — never a second commit.
        let repo = git2::Repository::open(&repo_dir).unwrap();
        let landed = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            commits_between(&repo, landed.id(), pre_merge.id()),
            vec![landed.id()],
            "the merge is exactly one commit beyond the pre-merge tip"
        );
        assert_eq!(landed.parent_count(), 1);
        assert_eq!(landed.parent(0).unwrap().id(), pre_merge.id());

        // The merge commit's TREE carries the completed item.
        let completed = item_at(&repo, &landed, "blife");
        assert_eq!(completed.state, apg::backlog::BacklogState::Done);
        assert_eq!(
            completed.reason,
            Some(apg::backlog::BacklogReason::Merged),
            "the merge records `reason: merged` inside the landing commit"
        );
        assert!(
            !completed.render().contains("bucket:"),
            "the completed item carries no bucket: line: {}",
            completed.render()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ------------------------------------------------------------------
    // phase-01 tasks 2/3 (e2e): a project's linked backlog item is its claim,
    // so `apg project merge` refuses a project whose item is no longer `doing`
    // — moved, or absent — at the same site, after the verify gate and
    // merge-strength validation (their failures keep precedence) and before the
    // default branch is touched. A present `doing` item still completes.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_refuses_a_moved_or_missing_linked_item_in_local_mode() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-item-guard-local");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // Advance the branch past main's default tip with a real committed
        // change: local start claims with no commit and cuts the branch at
        // main's HEAD, and the plan store is gitignored, so the layers write is
        // what keeps the landing off "nothing to merge".
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        // A task `modifies` the claimed real code (derived coverage); `gap`
        // adds an unrealized planned node so verify fails while every other
        // check is clean.
        let plan = |gap: bool| -> Vec<Record> {
            let mut r = vec![
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the item guard".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".into(),
                    title: "touch go.fixture.mod.Store".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "go.fixture.mod.Store".into(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ];
            if gap {
                r.push(Record::StructCreate {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "go.fixture.mod.Widget".into(),
                });
                r.push(Record::PlannedNode {
                    fqn: "go.fixture.mod.Widget".into(),
                    kind: "struct".into(),
                    name: "Widget".into(),
                    parent: "go.fixture.mod".into(),
                });
            }
            r
        };

        let item_path = repo.apg_root().join("backlog").join("foo.md");
        let item_markdown =
            |state: &str| format!("---\nstate: {state}\nrank: 10\nkind: feature\n---\nfoo body\n");
        assert_ne!(
            git2::Repository::open(&wt)
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string(),
            repo.head_sha(),
            "the layers write must put the branch ahead of main before any merge"
        );
        let main_tip = repo.head_sha();
        let assert_untouched = |tip: &str| {
            assert_eq!(
                repo.head_sha(),
                tip,
                "a refused merge must not move the default branch"
            );
            assert!(repo.is_clean(), "the main checkout must stay clean");
            assert_project_present(&repo, "foo");
            assert!(
                wt_apg.join(specs::TRANS).join("db.lbug").exists(),
                "the branch DB must remain for the retry"
            );
        };

        // (a) Precedence: the item is not `doing` AND the plan does not verify,
        // so verify's refusal reports first — the item guard never preempts it.
        std::fs::write(&item_path, item_markdown("now")).unwrap();
        write_plan(&wt_apg, "foo", &plan(true)).unwrap();
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("not realized"),
            "verify's refusal must report first: {msg}"
        );
        assert!(
            !msg.contains("apg/backlog/foo.md"),
            "the item guard must not preempt verify: {msg}"
        );
        assert_untouched(&main_tip);

        // (b) Restore a verify-passing plan; the item is still `now`, so the
        // guard refuses, names the state, the abandon fix and the fresh-item
        // claim, and nothing lands.
        write_plan(&wt_apg, "foo", &plan(false)).unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("project `foo`"), "{msg}");
        assert!(msg.contains("apg/backlog/foo.md"), "{msg}");
        assert!(msg.contains("state `now`"), "{msg}");
        assert!(msg.contains("apg project delete foo"), "{msg}");
        assert!(msg.contains("apg backlog add <new-id>"), "{msg}");
        assert!(msg.contains("apg project start <new-id>"), "{msg}");
        assert_untouched(&main_tip);

        // (c) Absent item: the refusal names the absence, the abandon fix and
        // the fresh-item claim, and nothing lands.
        std::fs::remove_file(&item_path).unwrap();
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("project `foo`"), "{msg}");
        assert!(msg.contains("apg/backlog/foo.md"), "{msg}");
        assert!(msg.contains("is missing"), "{msg}");
        assert!(msg.contains("apg project delete foo"), "{msg}");
        assert!(msg.contains("apg backlog add <new-id>"), "{msg}");
        assert!(msg.contains("apg project start <new-id>"), "{msg}");
        assert_untouched(&main_tip);

        // (d) Restored to `doing`, the merge completes: one squashed landing
        // commit, the item `done`/`reason: merged` in the main working tree
        // (local mode adds no commit for it), and the project self-cleans.
        std::fs::write(&item_path, item_markdown("doing")).unwrap();
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let landed = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            landed.id().to_string(),
            main_tip,
            "the passing merge advances the default branch one commit"
        );
        assert_eq!(
            landed.parent_count(),
            1,
            "the squashed landing has exactly one parent"
        );
        assert_eq!(
            landed.parent(0).unwrap().id().to_string(),
            main_tip,
            "its single parent is the pre-merge tip"
        );
        let completed = apg::backlog::BacklogItem::parse(
            &item_path,
            &std::fs::read_to_string(&item_path).unwrap(),
        )
        .unwrap();
        assert_eq!(completed.state, apg::backlog::BacklogState::Done);
        assert_eq!(completed.reason, Some(apg::backlog::BacklogReason::Merged));
        assert!(
            !completed.render().contains("bucket:"),
            "the completed item carries no bucket: line: {}",
            completed.render()
        );
        assert!(
            repo.is_clean(),
            "the completed local item stays gitignored, leaving main clean"
        );
        assert_project_gone(&repo, "foo");
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-03 task-4 (e2e): the verify gate's stamp arm refuses a merge whose
    // required stamp set was never issued. No tier node is seeded: the shared
    // issuer never consults `artifact_exists`, so a stamp needs none. The
    // refusal leaves the default branch, the project worktree and the claimed
    // backlog item untouched.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_refuses_at_the_stamp_gate_when_a_required_stamp_is_missing() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-stamp-gate");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "stamp-gate");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "stamp-gate").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A merge-strength-valid spec plus a verify-passing plan (no planned
        // node, no open feedback): every gate above the stamp arm — phase
        // review, realization, open feedback, planned-node licensing and
        // change-set coverage — holds, so the missing stamp evidence is the
        // sole blocker.
        write_spec_node(&wt_apg, "stamp-gate", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "stamp-gate",
            &[
                Record::PlanPhase {
                    fqn: "stamp-gate/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the missing stamp".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "stamp-gate/plan.phase-01.task-1".into(),
                    title: "touch go.fixture.mod.Store".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "stamp-gate/plan.phase-01.task-1".into(),
                    to: "go.fixture.mod.Store".into(),
                },
                Record::Contains {
                    from: "stamp-gate/plan.phase-01".into(),
                    to: "stamp-gate/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();

        // No plan or current tier stamp is recorded — the phase-2 write gate
        // forced the seed's seam over the pre-write model, which the spec write
        // staled, and the open phase makes the plan-boundary names required
        // while the log never recorded them: so the refusal names the tier
        // evidence as stale and the plan-boundary names as missing.
        let main_tip = repo.head_sha();
        let item_path = repo.apg_root().join("backlog").join("stamp-gate.md");
        let item_before = std::fs::read_to_string(&item_path).unwrap();
        assert_eq!(
            apg::backlog::BacklogItem::parse(&item_path, &item_before)
                .unwrap()
                .state,
            apg::backlog::BacklogState::Doing,
            "start claims the item `doing` before the merge"
        );

        // The verify gate refuses on the missing required names — the stamp
        // arm, not an earlier gate.
        let err = plan_cmd::plan_verify_at(&wt_apg, "stamp-gate").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("required stamp evidence is incomplete"),
            "the stamp arm must be the refusal: {msg}"
        );
        assert!(msg.contains("missing: "), "{msg}");
        assert!(
            msg.contains("lint:requirements") && msg.contains("review:plan-phase-1"),
            "the refusal must name the required names the log never recorded: {msg}"
        );
        assert!(
            !msg.contains("not realized") && !msg.contains("unresolved review feedback"),
            "no earlier gate may be the refusal: {msg}"
        );

        // The merge refuses at the same arm, leaving main, the project and the
        // claimed item exactly as they were.
        let err =
            project_merge_at(&repo.apg_root(), "stamp-gate", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("required stamp evidence is incomplete") && msg.contains("missing: "),
            "the merge must refuse at the verify gate's stamp arm: {msg}"
        );
        assert_eq!(
            repo.head_sha(),
            main_tip,
            "a stamp-gate refusal must not move the default branch"
        );
        assert!(repo.is_clean(), "the main checkout must stay clean");
        assert_project_present(&repo, "stamp-gate");
        assert!(
            wt_apg.join(specs::TRANS).join("db.lbug").exists(),
            "the branch DB must remain for the retry"
        );
        assert_eq!(
            std::fs::read_to_string(&item_path).unwrap(),
            item_before,
            "the claimed backlog item must be untouched"
        );

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-03 task-5 (e2e): the change-set log is always tracked. A merge in
    // LOCAL backlog mode stages the branch worktree's rendered
    // `apg/logs/<name>.log` into the squashed landing commit even though the
    // gitignored `apg/backlog/<name>.md` item is not staged — the log's
    // tracking is independent of the backlog's durability mode.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_lands_the_rendered_log_in_local_mode_while_the_item_stays_untracked() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-log-local");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A real branch commit (the plan store is gitignored): the layers write
        // plus a verify-passing plan over the claimed scanned code.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the staged change-set log".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".into(),
                    title: "touch go.fixture.mod.Store".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "go.fixture.mod.Store".into(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();

        // The merge's verify gate needs the aggregate stamps; issue them before
        // the log is captured, so the landed log carries every event.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();

        // Seed the branch worktree's in-flight log with two events; the expected
        // landed blob is its JSONL rendering, in seq order. Drop the write
        // handle before the merge opens the store read-only.
        let expected = {
            let store = StampStore::create(&wt_apg).unwrap();
            record_event(
                &store,
                &StampEvent::StampIssued {
                    sha: repo.head_sha(),
                    name: "sign-off".into(),
                    signer: "alice".into(),
                },
            )
            .unwrap();
            record_event(
                &store,
                &StampEvent::FeedbackOpened {
                    sha: repo.head_sha(),
                    feedback: "foo/feedback-1".into(),
                },
            )
            .unwrap();
            serialise_log(&store.events().unwrap())
        };

        let main_tip = repo.head_sha();
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();

        // Exactly one squashed landing commit on the default branch, whose
        // single parent is the pre-merge tip.
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let landed = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(landed.parent_count(), 1);
        assert_eq!(landed.parent(0).unwrap().id().to_string(), main_tip);

        // The landing commit's tree carries the log at `apg/logs/foo.log`,
        // byte-equal to the rendered events — one JSON object per line, in
        // ascending seq order, newline-terminated.
        let tree = landed.tree().unwrap();
        let log_rel = format!("{}/logs/foo.log", specs::LAYOUT);
        let log_entry = tree
            .get_path(Path::new(&log_rel))
            .unwrap_or_else(|e| panic!("{log_rel} must be in the merged commit tree: {e}"));
        let log_blob = main_repo.find_blob(log_entry.id()).unwrap();
        let log_text = std::str::from_utf8(log_blob.content()).unwrap();
        assert_eq!(log_text, expected, "the log is the rendered event JSONL");
        assert!(log_text.ends_with('\n'), "the log is newline-terminated");
        assert_eq!(
            log_text.lines().count(),
            expected.lines().count(),
            "one line per event"
        );
        for line in log_text.lines() {
            serde_json::from_str::<serde_json::Value>(line)
                .unwrap_or_else(|e| panic!("log line is one JSON object: {line}: {e}"));
        }

        // Local mode: the gitignored backlog item is NOT in the landing commit;
        // the merge writes it `done` to the main working tree instead.
        let item_rel = format!("{}/backlog/foo.md", specs::LAYOUT);
        assert!(
            tree.get_path(Path::new(&item_rel)).is_err(),
            "the gitignored backlog item must not be staged into the merge commit"
        );
        let item_path = repo.apg_root().join("backlog").join("foo.md");
        let completed = apg::backlog::BacklogItem::parse(
            &item_path,
            &std::fs::read_to_string(&item_path).unwrap(),
        )
        .unwrap();
        assert_eq!(completed.state, apg::backlog::BacklogState::Done);
        assert!(
            repo.is_clean(),
            "the completed item stays gitignored, leaving main clean"
        );
        assert_project_gone(&repo, "foo");
        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_refuses_a_moved_or_missing_linked_item_in_durable_mode() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-item-guard-durable");
        // Durable mode: the queue is tracked, so the claim and the item
        // rewrites below are commits on the default branch.
        repo.write(
            "apg/config.json",
            &format!(
                "{{\n  \"default\": \"src\",\n  \"types\": [],\n  \"version\": \"{}\",\n  \"durable\": true,\n  \"ignore\": [\"apg/backlog/**\"]\n}}\n",
                env!("CARGO_PKG_VERSION")
            ),
        );
        repo.write(".gitattributes", MERGE_DRIVER_ATTRIBUTES);
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("durable fixture");
        seed_start_item(&repo, "foo");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the item guard".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".into(),
                    title: "touch go.fixture.mod.Store".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "go.fixture.mod.Store".into(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        // The plan verifies, so neither refusal below can be the verify gate's.
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        let item_path = repo.apg_root().join("backlog").join("foo.md");
        let assert_untouched = |tip: &str| {
            assert_eq!(
                repo.head_sha(),
                tip,
                "a refused merge must not move the default branch"
            );
            assert!(repo.is_clean(), "the main checkout must stay clean");
            assert_project_present(&repo, "foo");
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            assert!(
                reg.get("foo").unwrap().is_some(),
                "the project's registry row must survive the refusal"
            );
            assert!(
                wt_apg.join(specs::TRANS).join("db.lbug").exists(),
                "the branch DB must remain for the retry"
            );
        };

        // (a) A claim moved back to `now` whose worktree survives: the tracked
        // item is committed back to `now` on the default branch while the
        // project row and worktree remain, so the merge refuses and nothing
        // lands.
        std::fs::write(&item_path, "---\nstate: now\nrank: 10\n---\nfoo body\n").unwrap();
        git::commit_file(&repo.apg_root(), &item_path, "move claim back to now").unwrap();
        let main_tip = repo.head_sha();
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("project `foo`"), "{msg}");
        assert!(msg.contains("apg/backlog/foo.md"), "{msg}");
        assert!(msg.contains("state `now`"), "{msg}");
        assert!(msg.contains("apg project delete foo"), "{msg}");
        assert!(msg.contains("apg backlog add <new-id>"), "{msg}");
        assert!(msg.contains("apg project start <new-id>"), "{msg}");
        assert_untouched(&main_tip);

        // (b) An orphan row: the tracked item is deleted and committed, so the
        // project's claim names no item at all; the refusal names the absence,
        // the abandon fix and the fresh-item claim, and nothing lands.
        std::fs::remove_file(&item_path).unwrap();
        git::commit_files(
            &repo.apg_root(),
            &[],
            &[item_path.as_path()],
            "orphan the project's claim",
        )
        .unwrap();
        let main_tip = repo.head_sha();
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("project `foo`"), "{msg}");
        assert!(msg.contains("apg/backlog/foo.md"), "{msg}");
        assert!(msg.contains("is missing"), "{msg}");
        assert!(msg.contains("apg project delete foo"), "{msg}");
        assert!(msg.contains("apg backlog add <new-id>"), "{msg}");
        assert!(msg.contains("apg project start <new-id>"), "{msg}");
        assert_untouched(&main_tip);
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-06 tasks 4/5 (e2e): the kind gate refuses a `merge: false` kind
    // (a spike) and a kind with no `apg/types/` definition before the default
    // branch is touched, and a spike reaches `done` through `apg backlog
    // complete` alone — never through a merge landing.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild); run via cargo test-e2e"]
    fn merge_refuses_a_spike_and_an_undefined_kind() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-kind-gate-spike");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A merge-strength-valid spec plus a verify-passing plan (no planned
        // node, no feedback): verify and merge-strength pass, so the kind gate
        // is the refusal each case below actually reaches.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the kind gate".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".into(),
                    title: "touch go.fixture.mod.Store".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "go.fixture.mod.Store".into(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // The item stays `doing` so the linked-item guard cannot preempt the
        // kind gate; local mode's claim self-heal makes it gitignored, so each
        // kind rewrite below never dirties main.
        let item_path = repo.apg_root().join("backlog").join("foo.md");
        let item_markdown =
            |kind: &str| format!("---\nstate: doing\nrank: 10\nkind: {kind}\n---\nfoo body\n");
        let main_tip = repo.head_sha();
        let assert_untouched = |tip: &str| {
            assert_eq!(
                repo.head_sha(),
                tip,
                "a refused merge must not move the default branch"
            );
            assert!(repo.is_clean(), "the main checkout must stay clean");
            assert_project_present(&repo, "foo");
            assert!(
                wt_apg.join(specs::TRANS).join("db.lbug").exists(),
                "the branch DB must remain for the retry"
            );
        };

        // (a) A spike is `merge: false`: refused before the default branch is
        // touched, naming the project, item and kind with the complete/update
        // fix.
        std::fs::write(&item_path, item_markdown("spike")).unwrap();
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("project `foo`"), "{msg}");
        assert!(msg.contains("backlog item `foo`"), "{msg}");
        assert!(msg.contains("kind `spike`"), "{msg}");
        assert!(msg.contains("merge: false"), "{msg}");
        assert!(msg.contains("apg backlog complete foo"), "{msg}");
        assert!(msg.contains("apg backlog update foo"), "{msg}");
        assert_untouched(&main_tip);

        // (b) A kind with no `apg/types/<kind>.md` definition is likewise
        // refused before main is touched, naming the stem and the fix.
        std::fs::write(&item_path, item_markdown("ghost")).unwrap();
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("project `foo`"), "{msg}");
        assert!(msg.contains("backlog item `foo`"), "{msg}");
        assert!(msg.contains("kind `ghost`"), "{msg}");
        assert!(msg.contains("apg/types/"), "{msg}");
        assert!(msg.contains("apg backlog update foo"), "{msg}");
        assert_untouched(&main_tip);

        testutil::remove(&repo);
    }

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild/CLI); run via cargo test-e2e"]
    fn a_spike_reaches_done_through_complete_alone() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-kind-gate-complete");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // Verify and merge-strength pass, so the merge is refused by the kind
        // gate (step 1) and then by the no-longer-`doing` item (step 4) — never
        // by those earlier gates.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the spike completion".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".into(),
                    title: "touch go.fixture.mod.Store".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "go.fixture.mod.Store".into(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        let item_path = repo.apg_root().join("backlog").join("foo.md");
        let main_tip = repo.head_sha();
        let assert_untouched = |tip: &str| {
            assert_eq!(
                repo.head_sha(),
                tip,
                "a refused merge must not move the default branch"
            );
            assert!(repo.is_clean(), "the main checkout must stay clean");
            assert_project_present(&repo, "foo");
            assert!(
                wt_apg.join(specs::TRANS).join("db.lbug").exists(),
                "the branch DB must remain for the retry"
            );
        };

        // (1) The claimed item is a spike (`merge: false`), so the merge
        // refuses before the default branch is touched.
        std::fs::write(
            &item_path,
            "---\nstate: doing\nrank: 10\nkind: spike\n---\nfoo body\n",
        )
        .unwrap();
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("kind `spike`"), "{msg}");
        assert!(msg.contains("merge: false"), "{msg}");
        assert!(msg.contains("apg backlog complete foo"), "{msg}");
        assert_untouched(&main_tip);

        // (2) The spike reaches `done` through the CLI's complete verb alone.
        // The item is gitignored (local mode), so this writes it with no commit
        // and leaves main clean.
        let complete = testutil::ApgCommand::new(&["backlog", "complete", "foo", "--dropped"])
            .cwd(&repo.root)
            .output();
        assert!(
            complete.status.success(),
            "backlog complete: {}{}",
            String::from_utf8_lossy(&complete.stdout),
            String::from_utf8_lossy(&complete.stderr)
        );

        // (3) The item lands in `done` with its reason recorded.
        let completed = apg::backlog::BacklogItem::parse(
            &item_path,
            &std::fs::read_to_string(&item_path).unwrap(),
        )
        .unwrap();
        assert_eq!(completed.state, apg::backlog::BacklogState::Done);
        assert_eq!(completed.reason, Some(apg::backlog::BacklogReason::Dropped));
        assert!(
            repo.is_clean(),
            "the completed local item stays gitignored, leaving main clean"
        );

        // (4) The merge still never lands it: the item is no longer `doing`,
        // and the spike path has already reached `done` through complete alone.
        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("no linked backlog item in state doing"),
            "{msg}"
        );
        assert_untouched(&main_tip);

        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-04 task 2 (e2e): the merge gate refuses a linked `doing.blocked`
    // item naming the project, the item, sub-state `doing.blocked` and the
    // `apg backlog unblock <id>` fix before the default branch is touched,
    // leaving the main tip, cleanliness, worktree, branch DB and item file
    // untouched; once `apg backlog unblock` returns the item to `doing.active`
    // the merge lands and completes it `done` with `reason: merged`.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (worktree/branch/merge/rebuild/CLI); run via cargo test-e2e"]
    fn merge_refuses_a_doing_blocked_item_naming_the_substate_and_unblock_fix() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("merge-doing-blocked");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "foo");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "foo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // A merge-strength-valid spec plus a verify-passing plan: every gate
        // above the backlog completion passes, so the sub-state gate is the
        // refusal reached below.
        write_spec_node(&wt_apg, "foo", "go.fixture.mod.Store");
        write_plan(
            &wt_apg,
            "foo",
            &[
                Record::PlanPhase {
                    fqn: "foo/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the doing sub-state gate".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "foo/plan.phase-01.task-1".into(),
                    title: "touch go.fixture.mod.Store".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "foo/plan.phase-01.task-1".into(),
                    to: "go.fixture.mod.Store".into(),
                },
                Record::Contains {
                    from: "foo/plan.phase-01".into(),
                    to: "foo/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "foo").unwrap();
        plan_cmd::plan_verify_at(&wt_apg, "foo").unwrap();

        // Local mode: the claimed item is gitignored, so rewriting it blocked
        // leaves the main checkout clean.
        let item_path = repo.apg_root().join("backlog").join("foo.md");
        std::fs::write(
            &item_path,
            "---\nstate: doing\nrank: 10\nkind: feature\nsubstate: blocked\nblocked: reason waiting on review\n---\nfoo body\n",
        )
        .unwrap();
        let blocked_before = std::fs::read_to_string(&item_path).unwrap();
        let main_tip = repo.head_sha();
        let assert_untouched = |tip: &str| {
            assert_eq!(
                repo.head_sha(),
                tip,
                "a refused merge must not move the default branch"
            );
            assert!(repo.is_clean(), "the main checkout must stay clean");
            assert_project_present(&repo, "foo");
            assert!(
                wt_apg.join(specs::TRANS).join("db.lbug").exists(),
                "the branch DB must remain for the retry"
            );
            assert_eq!(
                std::fs::read_to_string(&item_path).unwrap(),
                blocked_before,
                "the blocked item file must stay untouched"
            );
        };

        let err = project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("project `foo`"), "{msg}");
        assert!(msg.contains("backlog item `foo`"), "{msg}");
        assert!(msg.contains("doing.blocked"), "{msg}");
        assert!(msg.contains("apg backlog unblock foo"), "{msg}");
        assert_untouched(&main_tip);

        // `apg backlog unblock foo` returns the item to `doing.active`.
        let unblock = testutil::ApgCommand::new(&["backlog", "unblock", "foo"])
            .cwd(&repo.root)
            .output();
        assert!(
            unblock.status.success(),
            "backlog unblock: {}{}",
            String::from_utf8_lossy(&unblock.stdout),
            String::from_utf8_lossy(&unblock.stderr)
        );
        let unblocked = apg::backlog::BacklogItem::parse(
            &item_path,
            &std::fs::read_to_string(&item_path).unwrap(),
        )
        .unwrap();
        assert_eq!(unblocked.state, apg::backlog::BacklogState::Doing);
        assert_eq!(unblocked.substate, Some(apg::backlog::DoingStatus::Active));
        assert!(
            repo.is_clean(),
            "the unblocked local item stays gitignored, leaving main clean"
        );

        // The merge now lands: one squashed commit on the default branch whose
        // single parent is the pre-merge tip, and the item `done` with
        // `reason: merged` in the main working tree (local mode adds no commit).
        project_merge_at(&repo.apg_root(), "foo", Some(&start_scan_locked)).unwrap();
        let main_repo = git2::Repository::open(&repo.root).unwrap();
        let landed = main_repo.head().unwrap().peel_to_commit().unwrap();
        assert_ne!(
            landed.id().to_string(),
            main_tip,
            "the passing merge advances the default branch one commit"
        );
        assert_eq!(
            landed.parent_count(),
            1,
            "the squashed landing has exactly one parent"
        );
        assert_eq!(
            landed.parent(0).unwrap().id().to_string(),
            main_tip,
            "its single parent is the pre-merge tip"
        );
        let completed = apg::backlog::BacklogItem::parse(
            &item_path,
            &std::fs::read_to_string(&item_path).unwrap(),
        )
        .unwrap();
        assert_eq!(completed.state, apg::backlog::BacklogState::Done);
        assert_eq!(completed.reason, Some(apg::backlog::BacklogReason::Merged));
        assert_eq!(completed.substate, None);
        assert_eq!(completed.blocked_reason, None);
        assert!(
            !completed.render().contains("bucket:"),
            "the completed item carries no bucket: line: {}",
            completed.render()
        );
        assert!(
            repo.is_clean(),
            "the completed local item stays gitignored, leaving main clean"
        );
        assert_project_gone(&repo, "foo");
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-04 task 3 (e2e): `apg project sync` never touches the backlog
    // queue — a linked item marked `doing.blocked` (with a recorded reason)
    // stays `doing.blocked` with its blocked record, the item file bytes, the
    // queue directory, the main checkout's HEAD and commit count stay
    // identical, and the worktree, branch and registry row stay — for a
    // current branch (no-op) and for a behind branch rebased, rescanned and
    // re-verified.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/rebase/scan/spawned apg); run via cargo test-e2e"]
    fn project_sync_preserves_a_doing_blocked_item() {
        let (base, repo_dir, home) = warm_scratch("sync-doing-blocked");
        seed_start_item_at(&repo_dir, "mini");

        // Main must carry a fresh scan: `project start` seeds the branch graph
        // from it.
        let scan = warm_run(&repo_dir, &home, &["scan", "."]);
        assert!(
            scan.status.success(),
            "main scan: {}",
            String::from_utf8_lossy(&scan.stderr)
        );

        let start = warm_run(&repo_dir, &home, &["project", "start", "mini"]);
        assert!(
            start.status.success(),
            "project start: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let wt = repo_dir.join(specs::LAYOUT).join(".worktrees").join("mini");
        let wt_apg = wt.join(specs::LAYOUT);

        // A verify-passing branch change-set so the behind-branch sync's
        // post-rebase re-verify passes: a durable spec spine whose Component
        // claims a real scanned-code target, plus the minimal plan covering it.
        // The spec node files commit on the branch; the plan lives in the
        // branch's transient store.
        write_spec_node(&wt_apg, "mini", "go.scratch/a.A");
        write_plan(
            &wt_apg,
            "mini",
            &[
                Record::PlanPhase {
                    fqn: "mini/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the synced change-set".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "mini/plan.phase-01.task-1".into(),
                    title: "touch go.scratch/a.A".into(),
                    status: "pending".into(),
                },
                Record::StructModify {
                    from: "mini/plan.phase-01.task-1".into(),
                    to: "go.scratch/a.A".into(),
                },
                Record::Contains {
                    from: "mini/plan.phase-01".into(),
                    to: "mini/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
            ],
        )
        .unwrap();
        testutil::issue_plan_stamps(&wt_apg, "mini").unwrap();

        // Mark the linked item `doing.blocked` with a recorded reason in the
        // main checkout's gitignored local-mode queue.
        let backlog_dir = repo_dir.join(specs::LAYOUT).join("backlog");
        let item_path = backlog_dir.join("mini.md");
        std::fs::write(
            &item_path,
            "---\nstate: doing\nrank: 10\nkind: feature\nsubstate: blocked\nblocked: reason waiting on review\n---\nmini body\n",
        )
        .unwrap();
        let blocked_before = std::fs::read_to_string(&item_path).unwrap();
        let queue_before = tree_contents(&backlog_dir);
        let reg_path = registry::registry_path(&repo_dir.canonicalize().unwrap());

        let count_commits = |repo: &git2::Repository| -> usize {
            let mut walk = repo.revwalk().unwrap();
            walk.push(repo.head().unwrap().peel_to_commit().unwrap().id())
                .unwrap();
            walk.count()
        };
        let assert_untouched = |expected_tip: git2::Oid, expected_count: usize| {
            // The item stays `doing.blocked` with its recorded reason.
            assert_eq!(
                std::fs::read_to_string(&item_path).unwrap(),
                blocked_before,
                "sync must leave the blocked item file byte-identical"
            );
            let item = apg::backlog::BacklogItem::parse(&item_path, &blocked_before).unwrap();
            assert_eq!(item.state, apg::backlog::BacklogState::Doing);
            assert_eq!(
                item.substate,
                Some(apg::backlog::DoingStatus::Blocked),
                "the item must stay `doing.blocked`"
            );
            assert_eq!(
                item.blocked_reason,
                Some(apg::backlog::BlockedReason::Explicit(
                    "waiting on review".into()
                )),
                "the blocked record must stay"
            );
            // No queue file was written.
            assert_eq!(
                tree_contents(&backlog_dir),
                queue_before,
                "sync must write no queue file"
            );
            // No commit landed on the default branch: same HEAD, same count.
            let repo_now = git2::Repository::open(&repo_dir).unwrap();
            let head = repo_now.head().unwrap().peel_to_commit().unwrap();
            assert_eq!(
                head.id(),
                expected_tip,
                "sync must not move the default branch"
            );
            assert_eq!(
                count_commits(&repo_now),
                expected_count,
                "sync must add no commit to the default branch"
            );
            // The worktree, branch and registry row stay.
            assert!(wt.is_dir(), "the project worktree must stay");
            assert!(
                repo_now
                    .find_branch("mini", git2::BranchType::Local)
                    .is_ok(),
                "the project branch must stay"
            );
            assert!(
                repo_now.find_worktree("mini").is_ok(),
                "the project worktree must stay registered"
            );
            let reg = registry::Registry::open_read_only(&reg_path).unwrap();
            let row = reg
                .get("mini")
                .unwrap()
                .expect("the project registry row must stay");
            assert_eq!(row.branch.as_deref(), Some("mini"));
            assert_eq!(row.worktree, wt.canonicalize().unwrap());
        };

        // Current branch (merge-base equals the default tip): a no-op sync
        // touches neither the queue nor the project.
        let main_repo = git2::Repository::open(&repo_dir).unwrap();
        let current_tip = main_repo.head().unwrap().peel_to_commit().unwrap().id();
        let current_count = count_commits(&main_repo);
        let current_sync = warm_run(&repo_dir, &home, &["project", "sync", "mini"]);
        assert!(
            current_sync.status.success(),
            "project sync (current): {}",
            String::from_utf8_lossy(&current_sync.stderr)
        );
        assert!(
            String::from_utf8_lossy(&current_sync.stdout)
                .contains("is already current with the default branch"),
            "a current-branch sync must report the no-op line: {}",
            String::from_utf8_lossy(&current_sync.stdout)
        );
        assert_untouched(current_tip, current_count);

        // One main-only commit advances the default branch so the project
        // branch becomes behind it (it is already ahead by the spec delta).
        std::fs::write(repo_dir.join("main-only.txt"), "main change\n").unwrap();
        wt_commit(&repo_dir, &["main-only.txt"], "main-only change");
        let behind_repo = git2::Repository::open(&repo_dir).unwrap();
        let behind_tip = behind_repo.head().unwrap().peel_to_commit().unwrap().id();
        let behind_count = count_commits(&behind_repo);
        assert_ne!(
            behind_tip, current_tip,
            "the main-only commit must advance the default branch"
        );
        let branch_before = behind_repo
            .find_branch("mini", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap()
            .id();

        // Behind branch: sync rebases it onto the default tip, re-scans the
        // branch graph and re-verifies the plan — the queue still stays put.
        let sync = warm_run(&repo_dir, &home, &["project", "sync", "mini"]);
        assert!(
            sync.status.success(),
            "project sync (behind): {}",
            String::from_utf8_lossy(&sync.stderr)
        );
        assert!(
            String::from_utf8_lossy(&sync.stdout).contains("synced with the default branch"),
            "a rebased sync must print the rebased success line: {}",
            String::from_utf8_lossy(&sync.stdout)
        );
        let after = git2::Repository::open(&repo_dir).unwrap();
        let branch_after = after
            .find_branch("mini", git2::BranchType::Local)
            .unwrap()
            .get()
            .peel_to_commit()
            .unwrap()
            .id();
        assert_ne!(
            branch_after, branch_before,
            "the rebase must rewrite the branch history"
        );
        assert_eq!(
            after.merge_base(branch_after, behind_tip).unwrap(),
            behind_tip,
            "the rebased branch must sit on the default tip"
        );
        let branch_after_sha = branch_after.to_string();
        let branch_scan = warm_run(&wt, &home, &["query", "MATCH (s:Scan) RETURN s.git_sha"]);
        assert!(
            branch_scan.status.success(),
            "read the branch Scan row: {}",
            String::from_utf8_lossy(&branch_scan.stderr)
        );
        let scanned_sha = String::from_utf8_lossy(&branch_scan.stdout)
            .lines()
            .last()
            .map(|l| l.trim().to_string())
            .unwrap_or_default();
        assert_eq!(
            scanned_sha, branch_after_sha,
            "the sync must re-scan the branch graph onto the rebased head"
        );
        let verify = warm_run(&wt, &home, &["plan", "verify", "mini"]);
        assert!(
            verify.status.success()
                && String::from_utf8_lossy(&verify.stdout).contains("Verify gate passed for mini"),
            "the synced branch's plan must verify: {}{}",
            String::from_utf8_lossy(&verify.stdout),
            String::from_utf8_lossy(&verify.stderr)
        );
        assert_untouched(behind_tip, behind_count);

        let _ = std::fs::remove_dir_all(&base);
    }

    // ------------------------------------------------------------------
    // plan-store lifecycle (e2e): the plan is implicit — born with the
    // worktree, dying with its branch. `apg project start` creates no store,
    // authoring writes it in the worktree alone, a mutation from the default
    // checkout refuses before any store resolution, a read from the default
    // checkout reaches the worktree's store, and both the abandon and the
    // merge path leave nothing behind.
    // ------------------------------------------------------------------
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/worktree/registry/merge/rebuild); run via cargo test-e2e"]
    fn plan_store_is_born_with_the_worktree_and_dies_with_the_branch() {
        // Fold every scan (main pre-scans + the merge rebuild) into ONE
        // CWD_LOCK hold.
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("plan-lifecycle");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "life");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "life").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);
        let store = specs::plan_store_dir(&wt_apg);
        let main_store = specs::plan_store_dir(&repo.apg_root());
        assert!(
            !store.exists(),
            "a started project's plan store is born empty: start creates no store"
        );
        assert!(
            !main_store.exists(),
            "the main checkout never carries a plan store"
        );

        // A store with no phase refuses at verify with its own `no plan`
        // message — the fix names the phase form, never a plan-create step.
        let verify = testutil::ApgCommand::new(&["plan", "verify", "life"])
            .cwd(&wt)
            .output();
        assert!(
            !verify.status.success(),
            "a store with no phase must refuse at verify"
        );
        let stderr = String::from_utf8_lossy(&verify.stderr);
        assert!(stderr.contains("no plan phases under"), "{stderr}");
        assert!(
            stderr.contains(".trans/plan"),
            "the refusal names the store directory: {stderr}"
        );
        assert!(stderr.contains("apg plan phase add life"), "{stderr}");

        // The phase-add boundary: the branch's first phase needs the predecessor
        // review the gate demands, issued here in the worktree.
        testutil::issue_plan_stamps(&wt_apg, "life").unwrap();

        // Authoring from inside the worktree writes the split store there and
        // nowhere else: a phase and a planned node.
        for argv in [
            vec![
                "plan",
                "phase",
                "add",
                "life",
                "1",
                "--title",
                "P1",
                "--deliverable",
                "the split store",
            ],
            vec![
                "plan",
                "planned",
                "add",
                "life",
                "struct",
                "go.fixture.mod.Widget",
            ],
        ] {
            let out = testutil::ApgCommand::new(&argv).cwd(&wt).output();
            assert!(
                out.status.success(),
                "{argv:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(
            store.join("phase-1.jsonl").exists() && store.join("planned.jsonl").exists(),
            "a plan entity authored in the worktree lands in its split store"
        );
        assert!(
            !main_store.exists(),
            "the main checkout's store stays absent while the worktree authors"
        );

        // A task definition lands in that phase's task file and its status in
        // `progress.jsonl`; the store then holds exactly its four bucket files.
        write_plan(
            &wt_apg,
            "life",
            &[
                Record::PlanPhase {
                    fqn: "life/plan.phase-01".into(),
                    number: 1,
                    title: "P1".into(),
                    deliverable: "the split store".into(),
                    status: "pending".into(),
                    completion: None,
                },
                Record::Task {
                    fqn: "life/plan.phase-01.task-1".into(),
                    title: "touch the store".into(),
                    status: "pending".into(),
                },
                Record::Contains {
                    from: "life/plan.phase-01".into(),
                    to: "life/plan.phase-01.task-1".into(),
                    properties: layers::NodeProperties::default(),
                },
                Record::PlannedNode {
                    fqn: "go.fixture.mod.Widget".into(),
                    kind: "struct".into(),
                    name: String::new(),
                    parent: String::new(),
                },
            ],
        )
        .unwrap();
        let mut files: Vec<String> = specs::jsonl_files(&store)
            .into_iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect();
        files.sort();
        assert_eq!(
            files,
            [
                "phase-1.jsonl",
                "planned.jsonl",
                "progress.jsonl",
                "tasks-1.jsonl"
            ],
            "the store holds exactly its four bucket files"
        );

        // A plan mutation from the default checkout refuses at the project
        // context guard, before any store resolution or write.
        let refused = testutil::ApgCommand::new(&[
            "plan",
            "phase",
            "add",
            "life",
            "2",
            "--title",
            "P2",
            "--deliverable",
            "D",
        ])
        .cwd(&repo.root)
        .output();
        assert!(
            !refused.status.success(),
            "a plan mutation from the default checkout must refuse"
        );
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("the default branch is never a mutation place"),
            "the refusal must be the project-context arm: {stderr}"
        );
        assert!(stderr.contains("apg project start"), "{stderr}");
        assert!(
            !store.join("phase-2.jsonl").exists(),
            "a refused mutation from main writes nothing into the worktree store"
        );

        // A read from the default checkout reaches the worktree's store.
        let rendered = testutil::ApgCommand::new(&["plan", "render", "life", "--out", "-"])
            .cwd(&repo.root)
            .output();
        assert!(
            rendered.status.success(),
            "a read from the default checkout reaches the project's store: {}",
            String::from_utf8_lossy(&rendered.stderr)
        );
        let stdout = String::from_utf8_lossy(&rendered.stdout);
        assert!(stdout.contains("# Plan — life"), "{stdout}");
        assert!(stdout.contains("| the split store |"), "{stdout}");

        // The abandon path: delete removes the worktree and branch and leaves
        // no plan behind, on main or anywhere else.
        project_delete_at(&repo.apg_root(), "life").unwrap();
        assert_project_gone(&repo, "life");
        assert!(!wt.exists(), "delete removes the abandoned worktree");
        assert!(!main_store.exists(), "delete leaves no plan on main");

        // The merge path leaves no plan on main either: a verify-passing plan
        // lands its change-set and the store dies with its branch. Along the
        // way it drives start → sync → save_store → CLI node mutation → merge
        // through two spellings of one scratch worktree — the canonical path
        // and a symlinked alias — so the transient arm must canonicalise the
        // layout root and request path before deciding the union merge.
        seed_start_item(&repo, "landed");
        start_scan_locked(&repo.root).unwrap();
        let landed = project_start_at(&repo.apg_root(), "landed").unwrap();
        let landed_apg = landed.join(specs::LAYOUT);

        // `apg project sync` on a current branch is a no-op that still wakes
        // the worktree's live session under its canonical layout root.
        let sync = testutil::ApgCommand::new(&["project", "sync", "landed"])
            .cwd(&repo.root)
            .output();
        assert!(
            sync.status.success(),
            "project sync (current): {}{}",
            String::from_utf8_lossy(&sync.stdout),
            String::from_utf8_lossy(&sync.stderr)
        );
        assert!(
            String::from_utf8_lossy(&sync.stdout)
                .contains("is already current with the default branch"),
            "a current-branch sync must report the no-op line: {}",
            String::from_utf8_lossy(&sync.stdout)
        );

        write_spec_node(&landed_apg, "landed", "go.fixture.mod.Store");

        // Two spellings of the one scratch worktree: the canonical path and an
        // alias symlink under the ignored `.worktrees/` directory. Registering
        // the alias spelling as the project's worktree makes plan-store
        // resolution hand `save_store` the alias layout root while the live
        // session holds the canonical one.
        let canonical_landed = landed.canonicalize().unwrap();
        let alias_wt = repo.apg_root().join(".worktrees").join("alias-landed");
        std::os::unix::fs::symlink(&landed, &alias_wt).unwrap();
        assert_ne!(
            alias_wt, canonical_landed,
            "the alias must be a distinct spelling of the worktree"
        );
        assert_eq!(
            alias_wt.canonicalize().unwrap(),
            canonical_landed,
            "the alias resolves to the same worktree"
        );
        {
            let reg = registry::Registry::open(&registry_path_of(&repo)).unwrap();
            let mut row = reg.get("landed").unwrap().expect("landed registry row");
            row.worktree = alias_wt.clone();
            reg.put(&row).unwrap();
        }

        let records = vec![
            Record::PlanPhase {
                fqn: "landed/plan.phase-01".into(),
                number: 1,
                title: "P1".into(),
                deliverable: "the landed spec".into(),
                status: "pending".into(),
                completion: None,
            },
            Record::Task {
                fqn: "landed/plan.phase-01.task-1".into(),
                title: "touch go.fixture.mod.Store".into(),
                status: "pending".into(),
            },
            Record::StructModify {
                from: "landed/plan.phase-01.task-1".into(),
                to: "go.fixture.mod.Store".into(),
            },
            Record::Contains {
                from: "landed/plan.phase-01".into(),
                to: "landed/plan.phase-01.task-1".into(),
                properties: layers::NodeProperties::default(),
            },
        ];
        write_plan(&landed_apg, "landed", &records).unwrap();

        let worktree_query = |cypher: &str| -> String {
            let out = testutil::ApgCommand::new(&["query", cypher])
                .cwd(&landed)
                .output();
            assert!(
                out.status.success(),
                "query `{cypher}` in the worktree failed: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .last()
                .map(|line| line.trim().to_string())
                .unwrap_or_default()
        };
        assert_eq!(
            worktree_query("MATCH (p:PlanPhase)-[:Contains]->(t:Task) RETURN count(*) AS n"),
            "1",
            "the second transient write must merge the union so the phase→task Contains edge survives"
        );

        // A durable node and a Feedback reviewing it: the CLI node mutation
        // (`apg node rm`) deletes the node through the write arm and sweeps the
        // Feedback through the session's transient arm.
        let added = testutil::ApgCommand::new(&[
            "node",
            "add",
            "global",
            "constraint",
            "doomed",
            "--durable",
        ])
        .cwd(&landed)
        .output();
        assert!(
            added.status.success(),
            "node add doomed: {}{}",
            String::from_utf8_lossy(&added.stdout),
            String::from_utf8_lossy(&added.stderr)
        );
        let doomed_file =
            layers::node_file_path(&landed_apg, layers::Layer::Global, "constraint", "doomed");
        assert!(
            doomed_file.exists(),
            "the durable node file lands under the canonical layout root"
        );

        // Close the canonical-root session: the next transient write (through
        // the alias-spelled layout root) lazily starts a session whose root is
        // the alias spelling, while the CLI node mutation attaches through the
        // canonical path.
        {
            let guard = apg::session::RebuildGuard::acquire(&landed_apg).unwrap();
            drop(guard);
        }
        let mut feedback_records = records.clone();
        feedback_records.push(Record::Feedback {
            fqn: "landed/feedback-1".into(),
            body: "review of the doomed node".into(),
            status: "open".into(),
            disposition: String::new(),
        });
        feedback_records.push(Record::Reviews {
            from: "landed/feedback-1".into(),
            to: "global.constraint.doomed".into(),
        });
        plan_cmd::store::save_store(&landed_apg, "landed", &feedback_records).unwrap();
        assert!(
            specs::plan_jsonl_path(&landed_apg, "landed").exists(),
            "the feedback companion lands in the worktree store"
        );

        let before_rm = testutil::commit_count(&landed);
        let removed = testutil::ApgCommand::new(&[
            "node",
            "rm",
            "global",
            "constraint",
            "doomed",
            "--durable",
        ])
        .cwd(&landed)
        .output();
        assert!(
            removed.status.success(),
            "node rm doomed: {}{}",
            String::from_utf8_lossy(&removed.stdout),
            String::from_utf8_lossy(&removed.stderr)
        );
        assert!(
            !doomed_file.exists(),
            "the CLI node mutation removes the node file"
        );
        assert_eq!(
            testutil::commit_count(&landed),
            before_rm + 1,
            "the durable node mutation lands exactly one commit"
        );
        assert_eq!(
            worktree_query(
                "MATCH (n:Constraint {fqn: 'global.constraint.doomed'}) RETURN count(*) AS n"
            ),
            "0",
            "the CLI node mutation removes the node's graph row"
        );
        assert_eq!(
            worktree_query("MATCH (f:Feedback {fqn: 'landed/feedback-1'}) RETURN count(*) AS n"),
            "0",
            "the CLI node mutation's transient sweep removes the reviewed feedback through the canonicalised transient arm"
        );
        assert_eq!(
            worktree_query("MATCH (p:PlanPhase)-[:Contains]->(t:Task) RETURN count(*) AS n"),
            "1",
            "the phase→task Contains edge survives the CLI node mutation's transient write"
        );
        assert!(
            !specs::plan_jsonl_path(&landed_apg, "landed").exists(),
            "the reviewed feedback's companion is removed"
        );

        testutil::issue_plan_stamps(&landed_apg, "landed").unwrap();
        plan_cmd::plan_verify_at(&landed_apg, "landed").unwrap();
        project_merge_at(&repo.apg_root(), "landed", Some(&start_scan_locked)).unwrap();
        assert!(
            !main_store.exists(),
            "the merge path leaves no plan store on main"
        );
        assert!(!landed_apg.join(specs::TRANS).join("plan").exists());
        assert_project_gone(&repo, "landed");

        testutil::remove(&repo);
    }

    /// Two spellings of one repo's lock path — a non-canonical temp alias and
    /// the canonical path it resolves to — must share one in-process guard:
    /// the nested acquire re-enters the already-held entry rather than opening
    /// a second fd and blocking forever on `flock` of the same inode, and both
    /// guards release cleanly without deadlock.
    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spec flock); run via cargo test-e2e"]
    fn reentrant_spec_lock_through_two_spellings_of_one_repo_does_not_deadlock() {
        let repo = Repo::new("spec-lock-two-spellings");
        let canonical = repo.apg_root().canonicalize().unwrap();
        let non_canonical = std::env::temp_dir().join(format!(
            "apg-spec-lock-alias-{}-two-spellings",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&non_canonical);
        std::os::unix::fs::symlink(repo.apg_root(), &non_canonical).unwrap();
        assert_ne!(
            non_canonical, canonical,
            "the alias must be a distinct spelling of the repo's apg directory"
        );

        let mut first = Some(artifacts::acquire_spec_lock(&non_canonical).unwrap());

        // A nested acquire through the canonical spelling must re-enter the
        // shared in-process guard. Bound the wait so a regression (two `held`
        // entries, a second fd blocking on `flock`) fails instead of hanging.
        let (tx, rx) = std::sync::mpsc::channel();
        let canonical_path = canonical.clone();
        let nested = std::thread::spawn(move || {
            let second = artifacts::acquire_spec_lock(&canonical_path).unwrap();
            tx.send(()).unwrap();
            drop(second);
        });
        if rx.recv_timeout(std::time::Duration::from_secs(2)).is_err() {
            // A regression leaves the nested acquirer holding the process-wide
            // mutex while blocked in `flock`; releasing the outer guard would
            // block the test thread too, so leak it and fail.
            std::mem::forget(first.take());
            panic!("the nested acquire through the canonical spelling blocked on a second flock");
        }
        nested.join().unwrap();

        // The nested guard dropped in the worker; dropping the outer guard
        // releases the flock, so a fresh acquire from another thread succeeds.
        drop(first.take());
        let (tx, rx) = std::sync::mpsc::channel();
        let canonical_path = canonical.clone();
        let fresh = std::thread::spawn(move || {
            let guard = artifacts::acquire_spec_lock(&canonical_path).unwrap();
            drop(guard);
            tx.send(()).unwrap();
        });
        if rx.recv_timeout(std::time::Duration::from_secs(2)).is_err() {
            panic!("the flock must be released after both guards drop");
        }
        fresh.join().unwrap();

        let _ = std::fs::remove_file(&non_canonical);
        testutil::remove(&repo);
    }

    // ------------------------------------------------------------------
    // phase-01 task-8 (e2e): `apg project data <project>` prints the fixed TSV
    // header and exactly one data row — both stage cells empty where the
    // worktree carries no change-set data, then the derived stage row once the
    // worktree's spec reviews are current.
    // ------------------------------------------------------------------

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/registry/stamp log); run via cargo test-e2e"]
    fn project_data_prints_the_exact_tsv_header_and_one_stage_row() {
        let _guard = testutil::CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn start_scan_locked(dir: &Path) -> anyhow::Result<()> {
            testutil::scan_checkout_locked(dir)
        }
        let repo = Repo::new("project-data");
        repo.write(
            "code/seed.scan.jsonl",
            &testutil::code_payload(MOD, FILE, &["Store"]),
        );
        repo.commit_all("seed code");
        seed_start_item(&repo, "demo");
        start_scan_locked(&repo.root).unwrap();

        let wt = project_start_at(&repo.apg_root(), "demo").unwrap();
        let wt_apg = wt.join(specs::LAYOUT);

        // No change-set data in the fresh worktree: the fixed header and one
        // data row with both stage cells empty — never a fabricated stage.
        let empty = testutil::ApgCommand::new(&["project", "data", "demo"])
            .cwd(&repo.root)
            .output();
        assert!(
            empty.status.success(),
            "project data: {}",
            String::from_utf8_lossy(&empty.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&empty.stdout),
            "project\tstage_number\tstage_name\ndemo\t\t\n",
            "the read prints the fixed TSV header and one empty-stage row"
        );

        // Change-set data: the spec tier's current review stamps, all green,
        // with no plan phases — the derived stage is 4/6, Plan Skeleton.
        testutil::issue_plan_stamps(&wt_apg, "demo").unwrap();
        let derived = testutil::ApgCommand::new(&["project", "data", "demo"])
            .cwd(&repo.root)
            .output();
        assert!(
            derived.status.success(),
            "project data: {}",
            String::from_utf8_lossy(&derived.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&derived.stdout),
            "project\tstage_number\tstage_name\ndemo\t4\tPlan Skeleton\n",
            "the read prints one row carrying the derived stage number and canonical name"
        );

        testutil::remove(&repo);
    }
}
