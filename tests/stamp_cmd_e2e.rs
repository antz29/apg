//! E2E tests for `apg plan stamp`. Real I/O only; every test is `#[ignore]`d and
//! runs through `cargo test-e2e`.
//!
//! `apg plan stamp <project> <name>` is a project-context act whose git/env/DB work
//! leaves no pure unit seam, so the verb and every refusal it carries are
//! proven here by driving the built binary against scratch `/tmp` repos. The
//! fixture mirrors the `plan_cmd_e2e` / `node_cmd_e2e` project context: a real
//! linked worktree on its branch, registered in the main checkout's project
//! registry, carrying a branch `db.lbug` from the hermetic scan stand-in. The
//! fixture commits one node file per durable spec layer, so each tier stamp has
//! a reviewed artifact in its own layer.

mod common;

use apg::artifacts::ArtifactDb;
use apg::artifacts::stamp::event::{StampEvent, record_event};
use apg::artifacts::stamp::store::{StampStore, store_path};
use apg::artifacts::stamp::{gate, grant, issue, relevant_set};
use apg::registry::{Registry, RegistryEntry, registry_path};
use apg::schema::Record;
use apg::specs;
use common::{ApgCommand, Repo, scan_checkout, wt_commit};
use std::path::{Path, PathBuf};

const PROJECT: &str = "foo";
const SESSION: &str = "session-stamp";

/// The signer `agent.plan-review`, who holds the plan-boundary names: the
/// skeleton, every phase and the holistic pass.
const PLAN_REVIEW: &str = "plan-review";

/// The signer `agent.implementation-phase-reviewer`, who holds the numbered
/// implementation-phase family alone.
const IMPLEMENTATION_REVIEWER: &str = "implementation-phase-reviewer";

/// Registers `project` at its linked worktree on branch `project`, owned by
/// `owner` — the row `apg project start` writes, which `apg plan stamp`'s
/// project resolution requires and `APG_PROJECT`/`APG_CALLER_SESSION` authorise.
fn register_owned(repo: &Repo, project: &str, owner: &str) {
    let registry = Registry::open(&registry_path(&repo.root)).unwrap();
    let mut entry = RegistryEntry::new(project, repo.project_worktree_dir(project));
    entry.branch = Some(project.to_string());
    entry.owner = Some(owner.to_string());
    registry.put(&entry).unwrap();
}

/// Writes one `<layer>.<type>.<name>` node file under the worktree's durable
/// `apg/layers/` store and commits it on the branch, so the node is a real
/// reviewed artifact of that layer. It carries no edges — the issuer only
/// reads that a node of the layer exists, and `read_existing_nodes` does no
/// validation, so the bare file suffices.
fn write_requirement(
    wt_apg: &Path,
    wt: &Path,
    layer: apg::layers::Layer,
    node_type: &str,
    name: &str,
) {
    let path = apg::layers::node_file_path(wt_apg, layer, node_type, name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let layer_dir = layer.layer_dir();
    std::fs::write(
        &path,
        format!(
            r#"{{"name":"{name}","type":"{node_type}","layer":"{layer_dir}","body":"x","properties":{{}},"out":[],"in":[]}}"#
        ),
    )
    .unwrap();
    let rel = path.strip_prefix(wt).unwrap().to_str().unwrap().to_string();
    wt_commit(wt, &[&rel], "author node");
}

/// A project context for the stamp verb: a real git repo whose worktree `foo`
/// on branch `foo` is registered, carries a branch `db.lbug` (through the
/// hermetic scan stand-in — no frontend runs) and one committed node file per
/// durable spec layer. Returns `(wt_apg_root, repo, wt_root)`.
fn stamp_fixture(tag: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("stamp-{tag}"));
    let wt = repo.start_project(PROJECT);
    register_owned(&repo, PROJECT, SESSION);

    let seed = wt.join("code/seed.scan.jsonl");
    std::fs::create_dir_all(seed.parent().unwrap()).unwrap();
    std::fs::write(
        &seed,
        apg::testutil::code_payload("fixture.mod", "/abs/store.go", &["Store"]),
    )
    .unwrap();
    wt_commit(&wt, &["code/seed.scan.jsonl"], "seed code");

    let wt_apg = wt.join(specs::LAYOUT);
    for (layer, node_type, name) in [
        (apg::layers::Layer::Requirements, "requirement", "demo-req"),
        (apg::layers::Layer::Domain, "service", "demo-svc"),
        (apg::layers::Layer::Solution, "component", "demo-cmp"),
        (apg::layers::Layer::Global, "constraint", "demo-law"),
    ] {
        write_requirement(&wt_apg, &wt, layer, node_type, name);
    }
    // Scan AFTER the layer commits: the authored digest the database records
    // must fold the durable tree it is built from, or every later plan-store
    // write through `save_store` refuses the graph as stale.
    scan_checkout(&wt).unwrap();
    (wt_apg, repo, wt)
}

/// Asserts a refusal: non-zero exit and a stderr naming `needle`.
fn assert_refused(out: &std::process::Output, needle: &str) {
    assert!(
        !out.status.success(),
        "expected a refusal, got success; stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(needle),
        "refusal should mention {needle:?}; stderr:\n{stderr}"
    );
}

/// The phase FQN `n` — the zero-padded plan-store identity.
fn phase_fqn(n: u32) -> String {
    format!("{PROJECT}/plan.phase-{n:02}")
}

/// The task FQN `task` inside phase `phase`.
fn task_fqn(phase: u32, task: u32) -> String {
    format!("{PROJECT}/plan.phase-{phase:02}.task-{task}")
}

/// One `plan_phase` record, unlatched unless `completion` carries the latch.
fn phase_record(n: u32, completion: Option<bool>) -> Record {
    Record::PlanPhase {
        fqn: phase_fqn(n),
        number: n,
        title: format!("Phase {n}"),
        deliverable: String::new(),
        status: "pending".to_string(),
        completion,
    }
}

/// A task definition plus the phase `Contains` that makes it a phase member —
/// membership is the `Contains`-derived set `phase_members` derives, never an
/// FQN prefix, so the pair is what a task needs to be a member.
fn task_records(phase: u32, task: u32, status: &str) -> [Record; 2] {
    [
        Record::Task {
            fqn: task_fqn(phase, task),
            title: format!("Task {task}"),
            status: status.to_string(),
        },
        Record::Contains {
            from: phase_fqn(phase),
            to: task_fqn(phase, task),
            properties: Default::default(),
        },
    ]
}

/// Seeds the plan store directly through its one writer — `save_store`, the
/// same writer the plan verbs use — so the fixture's buckets are the real
/// `phase-<n>.jsonl` / `tasks-<n>.jsonl` / `progress.jsonl` split, never a
/// hand-built layout and never a CLI authoring verb.
fn seed_plan(wt_apg: &Path, records: &[Record]) {
    apg::plan_cmd::store::save_store(wt_apg, PROJECT, records).unwrap();
}

/// The arm matrix's fixture family: the stamp project context plus a directly
/// seeded plan store. Every test below builds its own scratch repo from it.
fn plan_fixture(tag: &str, records: &[Record]) -> (PathBuf, Repo, PathBuf) {
    let (wt_apg, repo, wt) = stamp_fixture(tag);
    seed_plan(&wt_apg, records);
    (wt_apg, repo, wt)
}

/// Issues one rendered predecessor name through the library issuer — never
/// through `cmd_stamp`, the arm under test — as the signer the grant table
/// covers that name for.
fn issue_predecessor(apg_root: &Path, rendered: &str) {
    let (name, _kind) = relevant_set::parse_name(rendered).unwrap();
    let signer = grant::GRANTS
        .iter()
        .find(|(agent, _)| grant::check_grant(agent, rendered))
        .map(|(agent, _)| *agent)
        .unwrap();
    issue::issue_stamp(name, rendered, apg_root, PROJECT, signer).unwrap();
}

/// Drives the arm under test through the CLI `apg plan stamp` — the one
/// `cmd_stamp` entry point — as `agent`.
fn stamp(wt: &Path, name: &str, agent: &str) -> std::process::Output {
    ApgCommand::new(&["plan", "stamp", PROJECT, name])
        .cwd(wt)
        .env("APG_PROJECT", PROJECT)
        .env("APG_CALLER_SESSION", SESSION)
        .env("APG_CALLER_AGENT", agent)
        .output()
}

/// Issues the arm through the CLI, asserting success, and returns the printed
/// content sha.
fn stamp_issued(wt: &Path, name: &str, agent: &str) -> String {
    let out = stamp(wt, name, agent);
    assert!(
        out.status.success(),
        "`{name}` should be issued; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(sha.len(), 64, "stdout should be a content sha, got {sha:?}");
    sha
}

/// Every event the worktree's stamp log holds, in `seq` order.
fn events(apg_root: &Path) -> Vec<StampEvent> {
    StampStore::open(apg_root)
        .unwrap()
        .map(|store| {
            store
                .events::<StampEvent>()
                .unwrap()
                .into_iter()
                .map(|(_, event)| event)
                .collect()
        })
        .unwrap_or_default()
}

/// Runs a refusing arm and proves its refusal left the stamp log untouched:
/// the same bytes, the same event count and no appended `stamp-issued` event.
/// Returns the stderr so a caller can assert which names the arm did not name.
fn refusal_leaves_the_log_intact(
    apg_root: &Path,
    wt: &Path,
    name: &str,
    agent: &str,
    needle: &str,
) -> String {
    let path = store_path(apg_root);
    let before_bytes = std::fs::read(&path).ok();
    let before_events = events(apg_root);

    let out = stamp(wt, name, agent);
    assert_refused(&out, needle);

    assert_eq!(
        std::fs::read(&path).ok(),
        before_bytes,
        "a refusal must leave the stamp log byte-identical"
    );
    assert_eq!(
        events(apg_root),
        before_events,
        "a refusal appends no stamp-issued event"
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The gate's read of the log — [`gate::gate_refusal`], the public seam that
/// matches events through `effective_stamp` against a fresh recomputation —
/// over the branch's current records and database.
fn gate_read(wt_apg: &Path) -> gate::GateRefusal {
    let records = apg::plan_cmd::store::load_store(wt_apg, PROJECT).unwrap();
    let db = ArtifactDb::open_read_only(wt_apg).unwrap();
    gate::gate_refusal(wt_apg, PROJECT, &records, &db).unwrap()
}

/// e2e tier -- real I/O: every test here drives the built binary against a
/// scratch repo and opens `db.lbug`. Each is `#[ignore]`d, so a plain
/// `cargo test` never runs one; the only entry point is `cargo test-e2e`
/// (= `cargo test e2e:: -- --ignored`).
mod e2e {
    use super::*;

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn issuance_prints_the_sha_and_appends_one_signed_event() {
        let (wt_apg, _repo, wt) = stamp_fixture("issue");

        // Each spine reviewer signs its own tier: its cumulative `lint:<tier>`
        // check beside its `review:<tier>` verdict.
        let issuances = [
            ("requirements-reviewer", "review:requirements"),
            ("requirements-reviewer", "lint:requirements"),
            ("domain-reviewer", "review:domain"),
            ("domain-reviewer", "lint:domain"),
            ("solution-reviewer", "review:solution"),
            ("solution-reviewer", "lint:solution"),
        ];
        let mut printed = Vec::new();
        for (agent, name) in issuances {
            let out = ApgCommand::new(&["plan", "stamp", PROJECT, name])
                .cwd(&wt)
                .env("APG_PROJECT", PROJECT)
                .env("APG_CALLER_SESSION", SESSION)
                .env("APG_CALLER_AGENT", agent)
                .output();
            assert!(
                out.status.success(),
                "`{agent}` should issue `{name}`; stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );

            let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
            assert_eq!(
                sha.len(),
                64,
                "stdout should be a 64-character content sha, got {sha:?}"
            );
            assert!(
                sha.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "the content sha is lowercase hex, got {sha:?}"
            );
            printed.push(sha);
        }

        let store = StampStore::open(&wt_apg)
            .unwrap()
            .expect("an issued stamp must leave the worktree's stamp log");
        let events: Vec<StampEvent> = store
            .events::<StampEvent>()
            .unwrap()
            .into_iter()
            .map(|(_, event)| event)
            .collect();
        assert_eq!(
            events.len(),
            issuances.len(),
            "exactly one event per issuance: {events:?}"
        );
        for (index, (agent, name)) in issuances.iter().enumerate() {
            let StampEvent::StampIssued {
                sha,
                name: recorded,
                signer,
            } = &events[index]
            else {
                panic!("expected a stamp-issued event, got {:?}", events[index]);
            };
            assert_eq!(sha, &printed[index], "the event records the printed sha");
            assert_eq!(recorded.as_str(), *name);
            assert_eq!(signer, &format!("agent.{agent}"));
        }
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn an_already_prefixed_signer_is_kept_verbatim() {
        let (wt_apg, _repo, wt) = stamp_fixture("signer-prefix");

        // The suite exports `agent.<stem>`; normalising it again would render
        // `agent.agent.constraints-reviewer`, a signer no grant row keys on.
        let out = ApgCommand::new(&["plan", "stamp", PROJECT, "review:global"])
            .cwd(&wt)
            .env("APG_PROJECT", PROJECT)
            .env("APG_CALLER_SESSION", SESSION)
            .env("APG_CALLER_AGENT", "agent.constraints-reviewer")
            .output();
        assert!(
            out.status.success(),
            "an already-prefixed signer should issue; stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let store = StampStore::open(&wt_apg)
            .unwrap()
            .expect("an issued stamp must leave the worktree's stamp log");
        let events: Vec<StampEvent> = store
            .events::<StampEvent>()
            .unwrap()
            .into_iter()
            .map(|(_, event)| event)
            .collect();
        assert_eq!(
            events.len(),
            1,
            "exactly one event was appended: {events:?}"
        );
        match &events[0] {
            StampEvent::StampIssued { name, signer, .. } => {
                assert_eq!(name, "review:global");
                assert_eq!(signer, "agent.constraints-reviewer");
            }
            other => panic!("expected a stamp-issued event, got {other:?}"),
        }
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn every_refusal_exits_nonzero_and_writes_no_event() {
        let (wt_apg, repo, wt) = stamp_fixture("refuse");

        // No project context: the main checkout's default branch is never a
        // mutation place.
        let outside = ApgCommand::new(&["plan", "stamp", PROJECT, "review:requirements"])
            .cwd(&repo.root)
            .env("APG_PROJECT", "")
            .output();
        assert_refused(&outside, "no project context");

        let run = |name: &str, agent: &str| {
            ApgCommand::new(&["plan", "stamp", PROJECT, name])
                .cwd(&wt)
                .env("APG_PROJECT", PROJECT)
                .env("APG_CALLER_SESSION", SESSION)
                .env("APG_CALLER_AGENT", agent)
                .output()
        };

        // A malformed name: not `<kind>:<scope>`.
        assert_refused(
            &run("requirements", "requirements-reviewer"),
            "is not `<kind>:<scope>`",
        );

        // An undeterminable signer: a blank `APG_CALLER_AGENT`.
        let blank = ApgCommand::new(&["plan", "stamp", PROJECT, "review:requirements"])
            .cwd(&wt)
            .env("APG_PROJECT", PROJECT)
            .env("APG_CALLER_SESSION", SESSION)
            .env("APG_CALLER_AGENT", "")
            .output();
        assert_refused(&blank, "APG_CALLER_AGENT");

        // `review:global` belongs to `constraints-reviewer` alone: no spine-tier
        // reviewer may issue it.
        for spine in [
            "requirements-reviewer",
            "domain-reviewer",
            "solution-reviewer",
        ] {
            assert_refused(&run("review:global", spine), "is not granted");
        }

        // `constraints-reviewer` holds no `lint:` scope — `apg spec lint --tier`
        // ends at `solution` — and no spine tier's `review:<tier>` either.
        assert_refused(
            &run("lint:requirements", "constraints-reviewer"),
            "is not granted",
        );
        assert_refused(
            &run("lint:global", "constraints-reviewer"),
            "is not granted",
        );
        assert_refused(
            &run("review:requirements", "constraints-reviewer"),
            "is not granted",
        );

        // A cross-tier name is refused the same way: each spine reviewer holds
        // its own tier alone.
        assert_refused(
            &run("review:domain", "requirements-reviewer"),
            "is not granted",
        );
        assert_refused(&run("review:solution", "domain-reviewer"), "is not granted");
        assert_refused(
            &run("review:requirements", "solution-reviewer"),
            "is not granted",
        );

        // A name outside every reviewer's role: a tier reviewer signs no plan
        // verdict; an author agent holds no stamp name at all.
        assert_refused(
            &run("review:plan-phase-1", "requirements-reviewer"),
            "is not granted",
        );
        assert_refused(
            &run("review:requirements", "requirements-writer"),
            "is not granted",
        );

        // A name whose reviewed artifact does not exist: `plan-review` may sign a
        // plan phase, but the plan declares no phase 1.
        assert_refused(
            &run("review:plan-phase-1", "plan-review"),
            "has no reviewed artifact",
        );

        assert!(
            StampStore::open(&wt_apg).unwrap().is_none(),
            "every refusal must leave the stamp log uncreated"
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg); run via cargo test-e2e"]
    fn help_and_usage_name_the_stamp_verb() {
        let repo = Repo::new("stamp-help");

        let help = ApgCommand::new(&["--help"]).cwd(&repo.root).output();
        assert!(help.status.success(), "`apg --help` succeeds");
        let stdout = String::from_utf8_lossy(&help.stdout);
        // The issuer is a `plan` leaf: the plan block documents it, and the
        // retired top-level `apg stamp` line is gone.
        let plan_block = stdout
            .lines()
            .skip_while(|l| !l.contains("apg plan <sub>"))
            .take_while(|l| !l.contains("apg project <sub>"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan_block.contains("stamp <project> <name>"),
            "help names the stamp verb under `apg plan`: {plan_block}"
        );
        assert!(
            !stdout.contains("apg stamp <project>"),
            "the retired top-level `apg stamp` line is gone: {stdout}"
        );

        // The argument-shape refusal names the moved verb.
        let usage = ApgCommand::new(&["plan", "stamp"]).cwd(&repo.root).output();
        assert!(
            !usage.status.success(),
            "`apg plan stamp` with no arguments refuses"
        );
        let stderr = String::from_utf8_lossy(&usage.stderr);
        assert!(
            stderr.contains("usage: apg plan stamp <project> <name>"),
            "the usage refusal names the moved verb: {stderr}"
        );

        // The retired top-level spelling is refused by name, naming the move.
        let retired = ApgCommand::new(&["stamp", PROJECT, "review:requirements"])
            .cwd(&repo.root)
            .output();
        assert!(
            !retired.status.success(),
            "the retired top-level `apg stamp` refuses"
        );
        let stderr = String::from_utf8_lossy(&retired.stderr);
        assert!(
            stderr.contains("apg plan stamp"),
            "the retired top-level verb names its replacement: {stderr}"
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn a_completing_stamp_reprojects_the_completion_cell_so_the_next_plan_write_lands() {
        // Phase 1's member set is non-empty and every task is terminal, with
        // zero open Feedback, so the completing stamp completes it — the
        // tree's authored verdict moves while the branch DB still holds the
        // pre-stamp one.
        let mut records = vec![phase_record(1, None)];
        records.extend(task_records(1, 1, "done"));
        records.extend(task_records(1, 2, "cancelled"));
        let (wt_apg, _repo, wt) = plan_fixture("stamp-completion-reproject", &records);

        stamp_issued(
            &wt,
            "review:implementation-phase-1",
            IMPLEMENTATION_REVIEWER,
        );
        assert_eq!(
            apg::git::refusal_message(&wt_apg),
            None,
            "a completing stamp must publish its verdict, leaving the branch graph fresh"
        );

        // Idempotent: a second stamp over the now-current graph is not refused
        // for a verdict the projection already wrote.
        stamp_issued(
            &wt,
            "review:implementation-phase-1",
            IMPLEMENTATION_REVIEWER,
        );
        assert_eq!(apg::git::refusal_message(&wt_apg), None);

        // The completing stamp persisted the latch, so phase 1 is terminal at
        // once: the plan write that used to fold the latch on its own next
        // write is now refused, naming the stored completion latch.
        let update = ApgCommand::new(&[
            "plan", "phase", "update", PROJECT, "1", "--title", "Boundary",
        ])
        .cwd(&wt)
        .env("APG_PROJECT", PROJECT)
        .env("APG_CALLER_SESSION", SESSION)
        .output();
        assert_refused(&update, "is complete (terminal)");
        let update_stderr = String::from_utf8_lossy(&update.stderr);
        assert!(
            update_stderr.contains("stored completion latch is set"),
            "the refusal names the stored completion latch: {update_stderr}"
        );
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn a_completing_stamp_persists_the_latch_so_verify_drops_the_plan_boundary_stamps() {
        // Phase 1's member set is non-empty and every task is terminal, with
        // zero open Feedback, so the completing stamp latches it.
        // Seeded unlatched: the stored latch is not yet set.
        let mut records = vec![phase_record(1, None)];
        records.extend(task_records(1, 1, "done"));
        records.extend(task_records(1, 2, "cancelled"));
        let (wt_apg, _repo, wt) = plan_fixture("stamp-completion-latch-verify", &records);

        // Control: with the latch unset, the plan boundary's own names are
        // required of the gate.
        let before = gate_read(&wt_apg);
        for name in [
            "review:plan-skeleton",
            "review:plan-phase-1",
            "review:plan-holistic",
        ] {
            assert!(
                before.missing.iter().any(|n| n == name),
                "the unlatched phase must require `{name}` before the completing stamp: {before:?}"
            );
        }

        // The completing stamp, issued through the CLI, persists the latch in
        // the plan store in the same invocation — no intervening plan write.
        stamp_issued(
            &wt,
            "review:implementation-phase-1",
            IMPLEMENTATION_REVIEWER,
        );
        let stored = apg::plan_cmd::store::load_store(&wt_apg, PROJECT).unwrap();
        let phase_one = stored.iter().find_map(|record| match record {
            Record::PlanPhase {
                number, completion, ..
            } if *number == 1 => Some(*completion),
            _ => None,
        });
        assert_eq!(
            phase_one,
            Some(Some(true)),
            "the completing stamp must persist the stored completion latch in the plan store"
        );

        // Verify over the stored latch: the plan boundary's names drop out of
        // the required set. The tier stamps are absent, so the gate still
        // refuses — naming only the tier names, never the plan boundary's.
        let verify = ApgCommand::new(&["plan", "verify", PROJECT])
            .cwd(&wt)
            .env("APG_PROJECT", PROJECT)
            .env("APG_CALLER_SESSION", SESSION)
            .output();
        assert!(
            !verify.status.success(),
            "verify still refuses the absent tier stamps; stdout:\n{}",
            String::from_utf8_lossy(&verify.stdout)
        );
        let stderr = String::from_utf8_lossy(&verify.stderr);
        assert!(
            stderr.contains("required stamp evidence is incomplete"),
            "the refusal is the stamp gate's: {stderr}"
        );
        assert!(
            stderr.contains("lint:requirements"),
            "the absent tier stamps remain required: {stderr}"
        );
        for name in [
            "review:plan-skeleton",
            "review:plan-phase-1",
            "review:plan-holistic",
        ] {
            assert!(
                !stderr.contains(name),
                "the stored latch drops `{name}` from the required set: {stderr}"
            );
        }
    }

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn a_completing_stamp_persists_the_latch_so_the_next_phase_pre_start_admits() {
        // Phase 1's member set is non-empty and every task is terminal, with
        // zero open Feedback, and phase 2 is declared with a task; the stored
        // latch starts unset, so the pre-start rung refuses before the
        // completing stamp lands.
        let mut records = vec![phase_record(1, None), phase_record(2, None)];
        records.extend(task_records(1, 1, "done"));
        records.extend(task_records(2, 1, "planned"));
        let (wt_apg, _repo, wt) = plan_fixture("stamp-completion-latch-pre-start", &records);

        issue_predecessor(&wt_apg, "review:plan-phase-2");
        issue_predecessor(&wt_apg, "review:plan-holistic");

        // Control: unlatched, the pre-start arm refuses naming the absent latch.
        let stderr = refusal_leaves_the_log_intact(
            &wt_apg,
            &wt,
            "review:phase-pre-start-2",
            PLAN_REVIEW,
            "the plan declares no completed phase 1 carrying its stored completion latch",
        );
        for arm in ["review:plan-phase-", "review:plan-holistic"] {
            assert!(
                !stderr.contains(arm),
                "the latch rung refuses before `{arm}`: {stderr}"
            );
        }

        // The completing stamp, issued through the CLI, persists the latch in
        // the plan store in the same invocation — no intervening plan write.
        stamp_issued(
            &wt,
            "review:implementation-phase-1",
            IMPLEMENTATION_REVIEWER,
        );

        // The next phase's pre-start review is admitted on that stored latch,
        // with both plan reviews already current.
        let sha = stamp_issued(&wt, "review:phase-pre-start-2", PLAN_REVIEW);
        match events(&wt_apg).last().unwrap() {
            StampEvent::StampIssued {
                sha: recorded,
                name,
                ..
            } => {
                assert_eq!(recorded, &sha, "the event records the printed sha");
                assert_eq!(name, "review:phase-pre-start-2");
            }
            other => panic!("expected a stamp-issued event, got {other:?}"),
        }
    }

    // --- current_review_stamps: the derived stage's evidence from the log. ---

    #[test]
    #[ignore = "e2e tier: real I/O (scratch repo/spawned apg/db.lbug); run via cargo test-e2e"]
    fn current_review_stamps_reports_the_current_review_stamps_from_the_log() {
        let (wt_apg, _repo, wt) = stamp_fixture("stamp-current-review");

        // No log at all: no review names to report.
        assert!(
            gate::current_review_stamps(&wt_apg, PROJECT)
                .unwrap()
                .is_empty(),
            "an absent log reports no current review stamps"
        );

        // An empty log (created, no events) answers the same empty list.
        drop(StampStore::create(&wt_apg).unwrap());
        assert!(
            gate::current_review_stamps(&wt_apg, PROJECT)
                .unwrap()
                .is_empty(),
            "an empty log reports no current review stamps"
        );

        // A feedback event is not a review stamp name: still empty.
        {
            let store = StampStore::create(&wt_apg).unwrap();
            record_event(
                &store,
                &StampEvent::FeedbackOpened {
                    sha: "0".repeat(64),
                    feedback: format!("{PROJECT}/feedback-1"),
                },
            )
            .unwrap();
        }
        assert!(
            gate::current_review_stamps(&wt_apg, PROJECT)
                .unwrap()
                .is_empty(),
            "a feedback event is not a review stamp"
        );

        // A `lint:` stamp is ignored too.
        stamp_issued(&wt, "lint:requirements", "requirements-reviewer");
        assert!(
            gate::current_review_stamps(&wt_apg, PROJECT)
                .unwrap()
                .is_empty(),
            "a lint stamp is not a review stamp"
        );

        // Two current review names come back in log first-appearance order.
        stamp_issued(&wt, "review:domain", "domain-reviewer");
        stamp_issued(&wt, "review:requirements", "requirements-reviewer");
        assert_eq!(
            gate::current_review_stamps(&wt_apg, PROJECT).unwrap(),
            vec![
                relevant_set::StampName::Domain,
                relevant_set::StampName::Requirements,
            ],
            "current review stamps come back in log first-appearance order"
        );

        // A new domain node moves the domain review's relevant set, staling the
        // recorded `review:domain`; the requirements review folds no domain
        // path, so it stays current and only it is reported.
        write_requirement(
            &wt_apg,
            &wt,
            apg::layers::Layer::Domain,
            "service",
            "demo-svc-2",
        );
        assert_eq!(
            gate::current_review_stamps(&wt_apg, PROJECT).unwrap(),
            vec![relevant_set::StampName::Requirements],
            "a stale recorded review name is dropped"
        );
    }
}
