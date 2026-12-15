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

use apg::artifacts::stamp::event::StampEvent;
use apg::artifacts::stamp::store::StampStore;
use apg::registry::{Registry, RegistryEntry, registry_path};
use apg::specs;
use common::{ApgCommand, Repo, scan_checkout, wt_commit};
use std::path::{Path, PathBuf};

const PROJECT: &str = "foo";
const SESSION: &str = "session-stamp";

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
    scan_checkout(&wt).unwrap();

    let wt_apg = wt.join(specs::LAYOUT);
    for (layer, node_type, name) in [
        (apg::layers::Layer::Requirements, "requirement", "demo-req"),
        (apg::layers::Layer::Domain, "service", "demo-svc"),
        (apg::layers::Layer::Solution, "component", "demo-cmp"),
        (apg::layers::Layer::Global, "constraint", "demo-law"),
    ] {
        write_requirement(&wt_apg, &wt, layer, node_type, name);
    }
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
}
