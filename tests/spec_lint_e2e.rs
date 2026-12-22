//! Relocated e2e tests for the `spec_lint` module: the deterministic
//! `apg spec lint` report (R3/R4 and the shared validator set; the
//! change-set delta gates are plan-verification concerns and are excluded,
//! SPEC §9.3) and the write-surface wording-refusal hook (`apg node add`).
//! Real I/O only; every test is `#[ignore]`d and runs through `cargo test-e2e`.

mod common;

use apg::layers;
use apg::specs;
use apg::testutil::{self, Repo, spawn_apg, wt_commit};
use std::path::{Path, PathBuf};

/// The module/file namespace the hermetic scan payload uses.
const SCAN_MOD: &str = "fixture.mod";
const SCAN_FILE: &str = "/abs/store.go";

/// A project context for the lint/write-surface tests: a real git repo whose
/// worktree `foo` on branch `foo` hosts the durable `apg/layers` store.
/// Returns `(wt_apg_root, repo, wt_root)`.
fn wt_fixture(tag: &str) -> (PathBuf, Repo, PathBuf) {
    let repo = Repo::new(&format!("speclint-{tag}"));
    let wt = repo.start_project("foo");
    register_fixture_project(&repo, "foo");
    let wt_apg = wt.join(specs::LAYOUT);
    (wt_apg, repo, wt)
}

/// A file-local `foo` project row — the entry `apg project start` writes, which
/// the raw git2 [`Repo::start_project`] fixture never writes and
/// [`testutil::issue_plan_stamps`]'s `load_store` → `project_apg_root`
/// resolution reads.
fn register_fixture_project(repo: &Repo, project: &str) {
    // Scoped so the handle releases the registry DB before the store read
    // reopens it.
    let registry =
        apg::registry::Registry::open(&apg::registry::registry_path(&repo.root)).unwrap();
    let mut entry = apg::registry::RegistryEntry::new(project, repo.project_worktree_dir(project));
    entry.branch = Some(project.to_string());
    registry.put(&entry).unwrap();
}

/// Whether the worktree's live session is discoverable (its `/tmp` socket
/// exists and accepts a connection). A connection is opened and dropped
/// immediately; the server ends that empty stream at EOF.
fn live_session_attached(apg_root: &Path) -> bool {
    let identity = apg::git::repo_identity(apg_root).unwrap();
    let project_id = apg::session::project_id(&identity).unwrap();
    apg::session::socket::discover(&identity.main_root, &project_id).is_some()
}

/// Writes `content` to `<wt>/<rel>`, creating parent dirs.
fn wt_write(wt: &Path, rel: &str, content: &str) {
    let p = wt.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// e2e tier -- real I/O: every test here writes node files / `apg/layers`
/// trees under a scratch `/tmp` git repo, opens `db.lbug`, runs git, or spawns
/// the built `apg` binary. Each is `#[ignore]`d, so a plain `cargo test` never
/// runs one; the only entry point is the named guard `cargo test-e2e`.
mod e2e {
    use super::*;

    /// `apg spec lint` reports the deterministic R3/R4 violations and the
    /// shared whole-model cardinalities as ERRORS against a scratch `/tmp`
    /// repo: R3 (two notes detailing one node) and R4 (a note whose `details`
    /// names no node). Delta coverage is NOT lint's concern (SPEC §9.3): the
    /// delta-added requirement and the delta-added `implemented-by` claim below
    /// are touched by no plan, and lint stays silent about them — that gate
    /// belongs to `apg plan verify`.
    ///
    /// Lint inspects a deliberately-INVALID durable model, so the fixture writes
    /// that model through the direct `write_project` primitive — the
    /// per-invocation write path, which writes the node files, makes one commit
    /// and projects the change in that one call. It validates the change it is
    /// handed, not the whole-model cardinalities lint reports, so the invalid
    /// store is durable for lint to READ. The read-only lint leaves the durable
    /// store authorable.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn spec_lint_reports_r3_r4_and_skips_delta_gates() {
        testutil::install_fixture_db_config();
        let (apg_root, repo, wt) = wt_fixture("report");

        // Real scanned code: the branch gets a current `db.lbug` and the
        // solution node's `implemented-by` target (`go.fixture.mod.Store`)
        // resolves against the scanned universe.
        wt_write(
            &wt,
            "code/seed.scan.jsonl",
            &testutil::code_payload(SCAN_MOD, SCAN_FILE, &["Store"]),
        );
        wt_commit(&wt, &["code/seed.scan.jsonl"], "seed code");

        // Build the real branch `db.lbug` over the seeded code, so the
        // fixture's `implemented-by` code target resolves against the scanned
        // universe.
        testutil::scan_checkout(&wt).unwrap();

        // The intentionally-invalid durable model, written through the direct
        // primitive (the per-invocation write path validates the change it is
        // handed, not the whole-model cardinalities lint reports). Both are the
        // write-time legitimate halves the lint then reports:
        //
        // R3 — two implementation-layer notes both detailing the same code node
        // (`global.constraint.note-details-shape`), so the code node holds two
        // notes; R4 — an implementation-layer note whose `details` names no node.
        let mut nodes = Vec::new();
        for name in ["first", "second"] {
            let mut note = testutil::node("implementation", "note", name);
            note.out = vec![testutil::out_edge("details", "go.fixture.mod.Store")];
            nodes.push(note);
        }
        nodes.push(testutil::node("implementation", "note", "orphan"));

        // Delta coverage fixtures — with no plan store the whole branch spec is
        // the merge-base delta (an empty base degenerates to the branch spec):
        // this requirement is delta-added, and this solution node's claim is
        // delta-added with no touching task. Ordinary lint excludes that gate
        // (SPEC §9.3); the assertions below pin its absence — `apg plan verify`
        // owns it.
        nodes.push(testutil::node("requirements", "requirement", "uncovered"));
        let mut claim = testutil::node("solution", "component", "claim");
        claim.out = vec![testutil::out_edge("implemented-by", "go.fixture.mod.Store")];
        nodes.push(claim);
        // The write gate demands the requirements/solution predecessors here.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &nodes, &[]).unwrap();

        // The read-only evidence: capture the delta-added requirement's bytes.
        let uncovered_path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Requirements,
            "requirement",
            "uncovered",
        );
        let before = std::fs::read_to_string(&uncovered_path).unwrap();

        let out = testutil::spawn_apg(&["spec", "lint"], &wt);
        assert!(
            !out.status.success(),
            "spec lint must exit non-zero on violations"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        for needle in [
            "R3",
            "go.fixture.mod.Store",
            "implementation.note.first",
            "R4",
            "implementation.note.orphan",
            "requirements.requirement.uncovered",
            "solution.component.claim",
            "go.fixture.mod.Store",
            // The shared whole-model cardinalities surface through lint too.
            "realises no Service",
            "not rooted in a Stakeholder or User",
        ] {
            assert!(
                stderr.contains(needle),
                "spec lint stderr must report `{needle}`:\n{stderr}"
            );
        }
        // Delta coverage is a plan-verification concern (SPEC §9.3): ordinary
        // lint reports no claim-coverage gap, though one is present in this
        // fixture.
        for absent in ["delta gate", "is touched by no plan task"] {
            assert!(
                !stderr.contains(absent),
                "spec lint must exclude the delta coverage gate `{absent}`:\n{stderr}"
            );
        }

        // Read-only: the lint never rewrites a durable node file...
        assert_eq!(
            std::fs::read_to_string(&uncovered_path).unwrap(),
            before,
            "apg spec lint is read-only — it must not rewrite node files"
        );

        // ...and the store stays authorable afterwards: a further direct write
        // (a lone, whole-model-valid `global.constraint`) succeeds and leaves the
        // model as it was otherwise.
        apg::layers::write_project(
            &apg_root,
            &[testutil::node("global", "constraint", "auditor")],
            &[],
        )
        .unwrap();
        assert!(
            apg::layers::node_file_path(
                &apg_root,
                apg::layers::Layer::Global,
                "constraint",
                "auditor"
            )
            .exists(),
            "the durable store must stay authorable after a read-only lint"
        );

        testutil::remove(&repo);
    }

    /// A durable `apg node add` on a tier-1-3 node whose `--body` is not
    /// timeless is a REFUSAL, not an advisory: the invocation exits non-zero
    /// with the shared wording violation (the rule text and the offending
    /// token) on stderr, and nothing is written — no node file appears, no
    /// commit is made, HEAD does not move and the worktree stays clean. The
    /// change is built and validated before the write critical section, so the
    /// refusal lands before any node file, commit or projection.
    ///
    /// A `constraint` body carrying the same wording is accepted (a negative
    /// rule lives legitimately in a layer-scoped constraint, R2), and a body
    /// whose flagged word is inside an inline-code span or whose only negative
    /// is plain negation is accepted too.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/db.lbug/git/process); run via cargo test-e2e"]
    fn node_add_refuses_wording_violation_before_writing() {
        testutil::install_fixture_db_config();
        let (apg_root, repo, wt) = wt_fixture("refuse");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Requirements,
            "requirement",
            "demo-val",
        );

        // A durable write always opens the worktree database, so seed a
        // committed baseline and scan it before the write.
        //
        // Ordering constraint: the direct `write_project` seed validates code
        // refs against the worktree database, so a minimal current (empty) DB
        // must exist BEFORE it — seed the schema and record it at the worktree
        // HEAD first. The scan below then rebuilds that DB over the seeded
        // model.
        testutil::touch_db(&apg_root);
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );
        testutil::seed_valid_model(&apg_root, "foo");
        testutil::scan_checkout(&wt).unwrap();
        // The seed's issuance is stale once its write lands; the CLI adds below
        // need a current predecessor.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        let run = |args: &[&str]| -> std::process::Output {
            testutil::ApgCommand::new(args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };
        let head = |wt: &Path| -> String {
            git2::Repository::open(wt)
                .unwrap()
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id()
                .to_string()
        };
        let head_before = head(&wt);
        let before_commits = testutil::commit_count(&wt);

        // Future/obligation wording (`will`) on a requirement is refused; the
        // shared violation text names the rule and the offending token.
        let out = run(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "demo-val",
            "--body",
            "The service will retry the request.",
        ]);
        assert!(
            !out.status.success(),
            "a non-timeless tier-1-3 body must refuse the add: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(apg::spec_lint::WORDING_ADVISORY),
            "the refusal must carry the shared wording violation: {stderr}"
        );
        assert!(
            stderr.contains("offending token(s): will"),
            "the refusal must name the offending token: {stderr}"
        );
        assert!(
            stderr.contains("requirements.requirement.demo-val"),
            "the refusal must name the refused node: {stderr}"
        );
        assert!(
            !stderr.contains("apg: warning:"),
            "the retired advisory must not reappear: {stderr}"
        );
        // Nothing was written: no node file, no commit, no HEAD move, and the
        // worktree is clean.
        assert!(!path.exists(), "a refused add must not land its node file");
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits,
            "a refused add must make no commit"
        );
        assert_eq!(head(&wt), head_before, "a refused add must not move HEAD");
        let mut status = git2::StatusOptions::new();
        status.include_untracked(true);
        assert!(
            git2::Repository::open(&wt)
                .unwrap()
                .statuses(Some(&mut status))
                .unwrap()
                .is_empty(),
            "a refused add must leave the worktree clean"
        );

        // A constraint body with the same wording is exempt (R2) and lands.
        let law_path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Requirements,
            "constraint",
            "timeless-wording",
        );
        let out = run(&[
            "node",
            "add",
            "requirements",
            "constraint",
            "timeless-wording",
            "--body",
            "The service will retry the request.",
            "--durable",
        ]);
        assert!(
            out.status.success(),
            "a constraint body with the same wording must be accepted: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(law_path.exists(), "the constraint's node file must land");
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the constraint write must land exactly one commit"
        );

        // A flagged word inside an inline-code span, and plain negation, are
        // not flagged: the requirement lands.
        let code_path = apg::layers::node_file_path(
            &apg_root,
            apg::layers::Layer::Requirements,
            "requirement",
            "demo-code",
        );
        let out = run(&[
            "node",
            "add",
            "requirements",
            "requirement",
            "demo-code",
            "--body",
            "The retry flag is `now`; the service never retries without it.",
            "--durable",
        ]);
        assert!(
            out.status.success(),
            "inline-code and plain negation are not flagged: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            code_path.exists(),
            "the accepted add must land its node file"
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 2,
            "each accepted write must land exactly one commit"
        );

        testutil::remove(&repo);
    }

    /// `apg spec lint` reports tier-1-3 non-timeless wording as a BLOCKING
    /// violation — one severity, no advisory tier: a sound spec prints exactly
    /// `no violations` (no `apg: warning:` line, no advisory suffix), while a
    /// requirement whose body carries future/obligation or time-relative prose
    /// makes the command exit non-zero and lists that node's wording violation
    /// among the errors. A flagged word inside an inline-code span and plain
    /// negation are not flagged, and a constraint carrying the same flagged
    /// wording stays clean (R2).
    #[test]
    #[ignore = "e2e tier: real I/O (node files/git/process); run via cargo test-e2e"]
    fn spec_lint_reports_wording_as_blocking_violation() {
        testutil::install_fixture_db_config();
        let repo = Repo::new("speclint-wording");
        let wt = repo.start_project("foo");
        register_fixture_project(&repo, "foo");
        let apg_root = wt.join(specs::LAYOUT);
        // Ordering constraint: `seed_valid_model` validates code refs against
        // the worktree database, so seed the empty DB and record it at the
        // worktree HEAD first.
        testutil::touch_db(&apg_root);
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );
        testutil::seed_valid_model(&apg_root, "foo");

        let lint = || testutil::spawn_apg(&["spec", "lint"], &wt);

        // The complete model is sound — exactly `no violations`, no advisory
        // line and no suffix anywhere.
        let out = lint();
        assert!(
            out.status.success(),
            "the complete model must pass lint: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            "no violations",
            "a sound spec prints exactly `no violations`"
        );
        assert!(
            !stdout.contains("advisory"),
            "a sound spec prints no advisory suffix: {stdout}"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).trim().is_empty(),
            "a sound spec prints no warning line: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // The requirement's body now holds a flagged word only inside an
        // inline-code span, beside plain negation — not flagged, so lint stays
        // clean.
        let nodes = testutil::valid_model();
        let mut requirement = nodes
            .into_iter()
            .find(|n| {
                n.layer == "requirements" && n.node_type == "requirement" && n.name == "place-order"
            })
            .unwrap();
        requirement.body =
            "The retry flag is `now`; the service never retries without it.".to_string();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &[requirement], &[]).unwrap();
        let out = lint();
        assert!(
            out.status.success(),
            "inline-code and plain negation are not flagged: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "no violations");

        // A layer-scoped constraint carrying the same flagged wording is exempt
        // (R2): the model stays sound.
        let mut law = testutil::node("domain", "constraint", "timeless-wording");
        law.body = "The service will retry the request.".to_string();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &[law], &[]).unwrap();
        let out = lint();
        assert!(
            out.status.success(),
            "a constraint carrying flagged wording stays clean: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "no violations");

        // One requirement body carries future/obligation prose: lint exits
        // non-zero listing that node's wording violation among the errors, and
        // still prints no advisory line.
        let mut requirement = testutil::valid_model()
            .into_iter()
            .find(|n| {
                n.layer == "requirements" && n.node_type == "requirement" && n.name == "place-order"
            })
            .unwrap();
        requirement.body = "The service will retry the request.".to_string();
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &[requirement], &[]).unwrap();

        let out = lint();
        assert!(
            !out.status.success(),
            "a non-timeless tier-1-3 body must fail the lint"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("requirements.requirement.place-order"),
            "the finding must name the offending node: {stderr}"
        );
        assert!(
            stderr.contains("wording: body carries"),
            "the finding must be the wording rule: {stderr}"
        );
        assert!(
            stderr.contains("offending token(s): will"),
            "the finding must name the offending token: {stderr}"
        );
        assert!(
            !stderr.contains("apg: warning:"),
            "the retired advisory must not reappear: {stderr}"
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("no violations"),
            "a violating spec must not print the clean line"
        );

        testutil::remove(&repo);
    }

    /// Drop one out-edge (and its matching in half) from an in-memory model,
    /// keeping the fixture pairing-consistent for `write_project`.
    fn drop_edge(
        nodes: &mut [apg::layers::NodeFile],
        layer: &str,
        node_type: &str,
        name: &str,
        kind: &str,
        target: &str,
    ) {
        let source = format!("{layer}.{node_type}.{name}");
        nodes
            .iter_mut()
            .find(|n| n.layer == layer && n.node_type == node_type && n.name == name)
            .unwrap_or_else(|| panic!("fixture node {source} is missing"))
            .out
            .retain(|e| !(e.kind == kind && e.target == target));
        nodes
            .iter_mut()
            .find(|n| format!("{}.{}.{}", n.layer, n.node_type, n.name) == target)
            .unwrap_or_else(|| panic!("fixture node {target} is missing"))
            .in_edges
            .retain(|e| !(e.kind == kind && e.source == source));
    }

    /// The `--tier` scope is separate from context (SPEC §9.2/§9.4), and each
    /// tier-crossing coverage rule is supplied by its more concrete downstream
    /// tier: service realisation needs Solution, so an unrealised Service is
    /// invisible to `--tier domain` — its subject is a Domain node, but the
    /// supplying Solution tier is out of scope — while `--tier solution` and
    /// the all-tier run report it. Requirement coverage needs Domain, so a
    /// dropped `driven-by` is invisible to `--tier requirements` and is
    /// reported once Domain is in scope (`--tier domain`, `--tier solution`,
    /// all tiers). The complete model passes every scope.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/git/process); run via cargo test-e2e"]
    fn spec_lint_tier_scopes_domain_violations() {
        testutil::install_fixture_db_config();
        let repo = Repo::new("speclint-tier-domain");
        let wt = repo.start_project("foo");
        register_fixture_project(&repo, "foo");
        let apg_root = wt.join(specs::LAYOUT);
        // Ordering constraint: `seed_valid_model` is the direct `write_project`
        // path, which validates code refs against the worktree database — so
        // seed a minimal current (empty) DB and record it at the worktree HEAD
        // BEFORE the first seed. No fixture step removes it, so one seed
        // serves the later writes too.
        testutil::touch_db(&apg_root);
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );
        testutil::seed_valid_model(&apg_root, "foo");

        // The complete model passes every cumulative scope and the all-tier run
        // (a missing Component implemented-by is the sole deferred obligation,
        // §8.2).
        for args in [
            vec!["spec", "lint", "--tier", "requirements"],
            vec!["spec", "lint", "--tier", "domain"],
            vec!["spec", "lint", "--tier", "solution"],
            vec!["spec", "lint"],
        ] {
            let out = testutil::spawn_apg(&args, &wt);
            assert!(
                out.status.success(),
                "the complete model must pass `{args:?}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // Unrealised Service: the Component no longer realises it. Both
        // endpoint files are rewritten so pairing stays intact. The rule is
        // supplied by Solution, so scopes below Solution must not report it.
        let mut nodes = testutil::valid_model();
        drop_edge(
            &mut nodes,
            "solution",
            "component",
            "order-handler",
            "realises",
            "domain.service.place-order",
        );
        let changed: Vec<apg::layers::NodeFile> = nodes
            .into_iter()
            .filter(|n| {
                (n.layer == "solution" && n.node_type == "component" && n.name == "order-handler")
                    || (n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
            })
            .collect();
        // The solution half needs a current `review:domain`; the seed's
        // issuance is stale once its write lands.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &changed, &[]).unwrap();

        for args in [
            vec!["spec", "lint", "--tier", "requirements"],
            vec!["spec", "lint", "--tier", "domain"],
        ] {
            let out = testutil::spawn_apg(&args, &wt);
            assert!(
                out.status.success(),
                "`{args:?}` must not apply the Solution-supplied realisation rule: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let rule = "Service `domain.service.place-order` is realised by no Component";
        for args in [
            vec!["spec", "lint", "--tier", "solution"],
            vec!["spec", "lint"],
        ] {
            let out = testutil::spawn_apg(&args, &wt);
            assert!(
                !out.status.success(),
                "`{args:?}` must report the unrealised Service"
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(rule),
                "`{args:?}` must report `{rule}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // The mirror case: restore the model, then drop the Service's
        // `driven-by` to the Requirement. Requirement coverage is supplied by
        // Domain, so the Requirements scope cannot see it.
        testutil::seed_valid_model(&apg_root, "foo");
        let mut nodes = testutil::valid_model();
        drop_edge(
            &mut nodes,
            "domain",
            "service",
            "place-order",
            "driven-by",
            "requirements.requirement.place-order",
        );
        let changed: Vec<apg::layers::NodeFile> = nodes
            .into_iter()
            .filter(|n| {
                (n.layer == "domain" && n.node_type == "service" && n.name == "place-order")
                    || (n.layer == "requirements"
                        && n.node_type == "requirement"
                        && n.name == "place-order")
            })
            .collect();
        // The seed's issuance is stale once its write lands; this write's
        // domain half needs `review:requirements`.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &changed, &[]).unwrap();

        let requirements = testutil::spawn_apg(&["spec", "lint", "--tier", "requirements"], &wt);
        assert!(
            requirements.status.success(),
            "requirements lint must not apply the Domain-supplied coverage rule: {}",
            String::from_utf8_lossy(&requirements.stderr)
        );
        let coverage =
            "Requirement `requirements.requirement.place-order` is `driven-by` no Service";
        for args in [
            vec!["spec", "lint", "--tier", "domain"],
            vec!["spec", "lint", "--tier", "solution"],
            vec!["spec", "lint"],
        ] {
            let out = testutil::spawn_apg(&args, &wt);
            assert!(
                !out.status.success(),
                "`{args:?}` must report the uncovered Requirement"
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(coverage),
                "`{args:?}` must report `{coverage}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        testutil::remove(&repo);
    }

    /// The `--tier` scope is cumulative (SPEC §9.2/§9.4): a scope checks its own
    /// tier and every tier upstream of it. A Requirements cardinality violation
    /// is therefore reported by requirements, domain and solution lint alike —
    /// every cumulative window includes Requirements — as well as by the
    /// all-tier run, while the complete model passes every one of those scopes.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/git/process); run via cargo test-e2e"]
    fn spec_lint_tier_scopes_requirements_violations() {
        testutil::install_fixture_db_config();
        let repo = Repo::new("speclint-tier-req");
        let wt = repo.start_project("foo");
        register_fixture_project(&repo, "foo");
        let apg_root = wt.join(specs::LAYOUT);
        // Ordering constraint: `seed_valid_model` is the direct `write_project`
        // path, which validates code refs against the worktree database — so
        // seed a minimal current (empty) DB and record it at the worktree HEAD
        // BEFORE the first seed. No fixture step removes it, so one seed
        // serves the later write.
        testutil::touch_db(&apg_root);
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );
        testutil::seed_valid_model(&apg_root, "foo");

        // The complete model passes every cumulative scope and the all-tier run.
        for args in [
            vec!["spec", "lint", "--tier", "requirements"],
            vec!["spec", "lint", "--tier", "domain"],
            vec!["spec", "lint", "--tier", "solution"],
            vec!["spec", "lint"],
        ] {
            let out = testutil::spawn_apg(&args, &wt);
            assert!(
                out.status.success(),
                "the complete model must pass `{args:?}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // The User no longer requires a Requirement (its only `requires` edge).
        let mut nodes = testutil::valid_model();
        drop_edge(
            &mut nodes,
            "requirements",
            "user",
            "customer",
            "requires",
            "requirements.requirement.place-order",
        );
        let changed: Vec<apg::layers::NodeFile> = nodes
            .into_iter()
            .filter(|n| {
                (n.layer == "requirements" && n.node_type == "user" && n.name == "customer")
                    || (n.layer == "requirements"
                        && n.node_type == "requirement"
                        && n.name == "place-order")
            })
            .collect();
        // The seed's issuance is stale once its write lands; this requirements
        // write needs a current `review:global`.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();
        apg::layers::write_project(&apg_root, &changed, &[]).unwrap();

        // Every cumulative window includes Requirements, so each scope reports
        // the requirements-local violation — as does the all-tier run.
        let rule = "`requirements.user.customer` requires no Requirement";
        for args in [
            vec!["spec", "lint", "--tier", "requirements"],
            vec!["spec", "lint", "--tier", "domain"],
            vec!["spec", "lint", "--tier", "solution"],
            vec!["spec", "lint"],
        ] {
            let out = testutil::spawn_apg(&args, &wt);
            assert!(
                !out.status.success(),
                "`{args:?}` must report the requirements violation"
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(rule),
                "`{args:?}` must report `{rule}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        testutil::remove(&repo);
    }

    /// The `apg spec lint` usage surface (SPEC §9.4): unknown flags, a repeated
    /// `--tier`, a missing/invalid value, and unexpected positionals are usage
    /// errors; `--tier implementation` is outside the tier-1-3 document.
    #[test]
    #[ignore = "e2e tier: real I/O (process/git); run via cargo test-e2e"]
    fn spec_lint_refuses_bad_tier_usage() {
        let repo = Repo::new("speclint-tier-usage");
        let wt = repo.start_project("foo");
        for args in [
            vec!["spec", "lint", "--tier"],
            vec!["spec", "lint", "--tier", "implementation"],
            vec!["spec", "lint", "--tier", "bogus"],
            vec!["spec", "lint", "--tier", "domain", "--tier", "solution"],
            vec!["spec", "lint", "--bogus"],
            vec!["spec", "lint", "extra"],
        ] {
            let out = testutil::spawn_apg(&args, &wt);
            assert!(!out.status.success(), "`{args:?}` must be a usage error");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("usage:"),
                "`{args:?}` must report a usage error: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        testutil::remove(&repo);
    }

    /// A tier-scoped constraint is prose-only and needs no attachment: a NEW
    /// `domain.constraint.*` with an arbitrary metadata property is ADMITTED
    /// (the model has no constraint-attachment edge or property), and its node
    /// file lands — with exactly one commit and the database projection — in
    /// the same invocation.
    ///
    /// The write goes to the worktree's live session as one `--durable` `write`
    /// request: the session applies it to its held database at once and returns
    /// only after its durable step (node file, exactly one commit) completes,
    /// so the file/read-back assertions below observe the write directly. The
    /// session stays live and discoverable afterwards; there is no session to
    /// start, save or end.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/git/process); run via cargo test-e2e"]
    fn tier_scoped_constraint_with_metadata_is_authorable() {
        testutil::install_fixture_db_config();
        let (apg_root, repo, wt) = wt_fixture("attaches");
        let home = repo.root.join("home");
        std::fs::create_dir_all(&home).unwrap();

        // A durable write always opens the worktree database, so seed a
        // committed baseline and scan it before the write. The base node is a
        // lone `global.constraint` — an unconstrained type, so the seeded store
        // is whole-model-valid (SPEC §8.1) on its own.
        //
        // Ordering constraint: the direct `write_project` seed validates code
        // refs against the worktree database, so a minimal current (empty) DB
        // must exist BEFORE it — seed the schema and record it at the worktree
        // HEAD first. The scan below then rebuilds that DB over the seeded
        // model.
        testutil::touch_db(&apg_root);
        testutil::write_scan_meta(
            &apg_root,
            Some(&repo.head_sha()),
            true,
            "2026-09-07T00:00:00Z",
        );
        apg::layers::write_project(
            &apg_root,
            &[testutil::node("global", "constraint", "seed")],
            &[],
        )
        .unwrap();
        testutil::scan_checkout(&wt).unwrap();
        // The global-only seed takes no predecessor, but the CLI domain write
        // below needs a current `review:requirements`.
        testutil::issue_plan_stamps(&apg_root, "foo").unwrap();

        let before_commits = testutil::commit_count(&wt);
        let run = |args: &[&str]| -> std::process::Output {
            testutil::ApgCommand::new(args)
                .cwd(&wt)
                .env("HOME", home.to_str().unwrap())
                .output()
        };

        // A NEW domain-tier constraint, with arbitrary metadata, is accepted.
        let law_path =
            apg::layers::node_file_path(&apg_root, apg::layers::Layer::Domain, "constraint", "law");
        let out = run(&[
            "node",
            "add",
            "domain",
            "constraint",
            "law",
            "--property",
            "scope=global",
            "--durable",
        ]);
        assert!(
            out.status.success(),
            "a tier-scoped constraint must be authorable: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Durable result: this one invocation landed the constraint's node file
        // with its metadata, made exactly one commit and projected the change.
        assert!(
            law_path.exists(),
            "the plain constraint's node file must land"
        );
        let back =
            apg::layers::read_node_file(&apg_root, apg::layers::Layer::Domain, "constraint", "law")
                .unwrap();
        assert_eq!(
            back.properties.get("scope").map(String::as_str),
            Some("global")
        );
        assert_eq!(
            testutil::commit_count(&wt),
            before_commits + 1,
            "the write must land exactly one commit"
        );
        let q = testutil::spawn_apg(
            &[
                "query",
                "MATCH (c:Constraint {fqn: 'domain.constraint.law'}) RETURN count(c)",
            ],
            &wt,
        );
        assert!(
            q.status.success(),
            "query: {}",
            String::from_utf8_lossy(&q.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&q.stdout)
                .lines()
                .last()
                .map(str::trim),
            Some("1"),
            "the written constraint must be in the branch database"
        );

        // The worktree's live session stays live and discoverable after the
        // write; there is no session to end.
        assert!(
            live_session_attached(&apg_root),
            "the worktree's live session socket must exist while the session is live"
        );

        testutil::remove(&repo);
    }

    /// On the MAIN checkout `apg spec lint` reads MAIN's
    /// own `apg/layers` store and REPORTS its violations — the non-zero exit is
    /// the findings case, not a project-context refusal. The seeded R4 shape
    /// (a lone implementation note with no `details` edge) is the finding the
    /// report must name; no `mutation refused` text is printed.
    #[test]
    #[ignore = "e2e tier: real I/O (node files/spawned apg); run via cargo test-e2e"]
    fn spec_lint_reads_main_checkout_layers_and_reports_findings() {
        let repo = Repo::new("speclint-main");
        let apg_root = repo.apg_root();

        // Seeded through the unguarded single-node writer: `write_project`
        // refuses on main by design, and a guarded seed would defeat this read.
        layers::write_node(
            &apg_root,
            &testutil::node("implementation", "note", "orphan"),
        )
        .unwrap();

        let out = spawn_apg(&["spec", "lint"], &repo.root);
        assert!(
            !out.status.success(),
            "spec lint must exit non-zero on a seeded violation"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        for needle in [
            "R4",
            "implementation.note.orphan",
            "has 0 `details` edge(s)",
        ] {
            assert!(
                stderr.contains(needle),
                "main's seeded violation must be reported (`{needle}`):\n{stderr}"
            );
        }
        assert!(
            !stderr.contains("mutation refused"),
            "spec lint is a read and must not refuse a main checkout:\n{stderr}"
        );

        testutil::remove(&repo);
    }
}
