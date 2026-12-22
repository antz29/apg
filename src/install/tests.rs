use super::*;

/// The changelog slicer is one pure function (`render_migration_guide`) over a
/// changelog string; the version comparisons and the section extraction are
/// its private parts, tested through it.
mod unit {
    use super::*;

    /// A synthetic changelog exercising every convention: a `## vX.Y.Z` header
    /// per entry, an inline `### Migration` mention in the intro prose (never a
    /// heading, so ignored), entries with and without a Migration section, and
    /// `0.22.10` after `0.22.2` so numeric — not lexical — patch ordering shows.
    const LOG: &str = "\
# Changelog

Prose mentioning `### Migration` inline, which is not a heading.

## v0.25.0

Notes for 0.25.

### Migration

- do the 0.25 thing
- do the second 0.25 thing

## v0.24.0

No model change.

## v0.23.0

### Migration

- reverse the spine
- invent the role

## v0.22.10

### Migration

- patch-ordered task

## v0.22.2

Patch only.
";

    #[test]
    fn fresh_init_selects_nothing() {
        let guide = render_migration_guide(LOG, None, "0.25.0");
        assert!(
            guide.contains("No migration required"),
            "a fresh init has no prior version: {guide}"
        );
        assert!(!guide.contains("do the 0.25 thing"), "{guide}");
    }

    #[test]
    fn range_is_old_exclusive_and_new_inclusive() {
        let guide = render_migration_guide(LOG, Some("0.23.0"), "0.25.0");
        assert!(guide.contains("0.23.0 → 0.25.0"), "{guide}");
        assert!(guide.contains("do the 0.25 thing"), "{guide}");
        // v0.23.0 is the OLD bound: strictly greater excludes it.
        assert!(
            !guide.contains("reverse the spine"),
            "the old version's own section is excluded: {guide}"
        );
        assert!(!guide.contains("patch-ordered task"), "{guide}");
    }

    #[test]
    fn concatenates_selected_sections_in_ascending_version_order() {
        let guide = render_migration_guide(LOG, Some("0.22.2"), "0.25.0");
        let patch = guide
            .find("patch-ordered task")
            .expect("0.22.10 is in range");
        let spine = guide.find("reverse the spine").expect("0.23.0 is in range");
        let last = guide.find("do the 0.25 thing").expect("0.25.0 is in range");
        assert!(
            patch < spine && spine < last,
            "sections compose in ascending version order (0.22.10 < 0.23.0 < 0.25.0): {guide}"
        );
        assert!(guide.contains("### v0.23.0"), "{guide}");
        assert!(guide.contains("### v0.25.0"), "{guide}");
    }

    #[test]
    fn an_entry_without_a_migration_section_contributes_nothing() {
        // (0.23.0, 0.24.0] selects only v0.24.0, which carries no section.
        let guide = render_migration_guide(LOG, Some("0.23.0"), "0.24.0");
        assert!(guide.contains("No migration required"), "{guide}");
    }

    #[test]
    fn same_version_is_a_no_op() {
        let guide = render_migration_guide(LOG, Some("0.25.0"), "0.25.0");
        assert!(guide.contains("No migration required"), "{guide}");
    }

    #[test]
    fn a_malformed_old_version_lists_every_earlier_migration() {
        // Unparseable old → treated as the floor, so the guide errs toward
        // listing the migration rather than silently skipping it.
        let guide = render_migration_guide(LOG, Some("banana"), "0.25.0");
        for needle in [
            "patch-ordered task",
            "reverse the spine",
            "do the 0.25 thing",
        ] {
            assert!(guide.contains(needle), "{needle}: {guide}");
        }
    }

    #[test]
    fn the_shipped_changelog_slices_the_0_22_to_0_23_migration() {
        let guide = render_migration_guide(CHANGELOG, Some("0.22.2"), "0.23.0");
        for needle in [
            "realises",
            "depends-on",
            "drives",
            "represents",
            "attaches-to",
            "domain.actor",
            "solution.role",
            "is-role",
        ] {
            assert!(
                guide.contains(needle),
                "the shipped 0.23 migration: {needle}"
            );
        }
    }

    #[test]
    fn the_shipped_changelog_slices_the_0_38_2_migration() {
        for old in ["0.38.0", "0.38.1"] {
            let guide = render_migration_guide(CHANGELOG, Some(old), "0.38.2");
            assert!(guide.contains("## Migration:"), "{old}: {guide}");
            assert!(guide.contains("### v0.38.2"), "{old}: {guide}");
            assert!(
                !guide.contains("No migration required"),
                "{old}: a layout at {old} has migration work: {guide}"
            );
            for needle in ["details", "implemented-by", "apg spec lint", "apg scan"] {
                assert!(
                    guide.contains(needle),
                    "{old}: the shipped 0.38.2 migration: {needle}"
                );
            }
            let (_, count) = render_migration_guide_with_count(CHANGELOG, Some(old), "0.38.2");
            assert_eq!(
                upgrade_advice(true, count),
                vec!["advice: agent-builder", "advice: migration-agent"],
                "{old}: a sliced migration advises both follow-up agents"
            );
        }
    }

    #[test]
    fn the_shipped_changelog_is_a_no_op_for_the_current_binary() {
        // A fresh init (no prior version) never needs a migration, whatever
        // the binary version is.
        let guide = render_migration_guide(CHANGELOG, None, env!("CARGO_PKG_VERSION"));
        assert!(guide.contains("No migration required"), "{guide}");
    }

    /// The version decision `apg upgrade` makes over two parseable versions: an
    /// older layout advances, an equal one no-ops, a newer one is refused — and
    /// the comparison is full semver, so a patch bump alone advances.
    #[test]
    fn upgrade_version_action_advances_older_noops_same_and_refuses_newer() {
        assert_eq!(
            upgrade_version_action("0.36.1", "0.36.2"),
            Some(UpgradeAction::Advance),
            "an older layout version advances"
        );
        assert_eq!(
            upgrade_version_action("0.36.2", "0.36.2"),
            Some(UpgradeAction::NoOp),
            "the same version is a no-op"
        );
        assert_eq!(
            upgrade_version_action("0.36.3", "0.36.2"),
            Some(UpgradeAction::RefuseNewer),
            "a newer layout version is refused"
        );
        assert_eq!(
            upgrade_version_action("0.36.0", "0.36.1"),
            Some(UpgradeAction::Advance),
            "an older patch alone advances"
        );
    }

    /// The follow-up advice `apg upgrade` prints after a version crossing —
    /// every crossing needs agent-builder, the migration-agent only when at
    /// least one `### Migration` section was sliced, and a same-version no-op
    /// yields no advice at all.
    #[test]
    fn upgrade_advice_requires_agent_builder_on_a_crossing_and_migration_agent_only_when_sliced() {
        assert_eq!(
            upgrade_advice(true, 0),
            vec!["advice: agent-builder"],
            "a crossing with no migration section advises only agent-builder"
        );
        assert_eq!(
            upgrade_advice(true, 2),
            vec!["advice: agent-builder", "advice: migration-agent"],
            "a crossing with migration work advises both"
        );
        assert!(
            upgrade_advice(false, 0).is_empty(),
            "a same-version no-op advises nothing"
        );
        assert!(
            upgrade_advice(false, 3).is_empty(),
            "no crossing means no advice even when sections were sliced"
        );
    }

    fn permission_value<'a>(name: &str, rule: &[&'a str], index: usize, key: &str) -> &'a str {
        rule[index]
            .strip_prefix(key)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                panic!(
                    "{name}: permission rule `{key}` missing or empty: {:?}",
                    rule[index]
                )
            })
    }

    /// The `permissions:` value as ordered `{action, resource, effect}`
    /// rules: one `  - ` item, its keys at four spaces, in that order.
    fn permission_rules<'a>(name: &str, block: &'a [&'a str]) -> Vec<(&'a str, &'a str, &'a str)> {
        let mut items: Vec<Vec<&'a str>> = Vec::new();
        for &line in block {
            if line.trim().is_empty() {
                continue;
            }
            assert!(
                line.starts_with("  "),
                "{name}: only the indented `permissions:` sequence may follow that key: {line:?}"
            );
            if let Some(rest) = line.strip_prefix("  - ") {
                items.push(vec![rest]);
            } else if let Some(rest) = line.strip_prefix("    ") {
                items
                    .last_mut()
                    .unwrap_or_else(|| panic!("{name}: permission key without a rule: {line:?}"))
                    .push(rest);
            } else {
                panic!("{name}: malformed permission line: {line:?}");
            }
        }
        assert!(
            !items.is_empty(),
            "{name}: `permissions:` declares no rules"
        );
        items
            .into_iter()
            .map(|item| {
                assert_eq!(
                    item.len(),
                    3,
                    "{name}: a permission rule is one {{action, resource, effect}} mapping: {item:?}"
                );
                (
                    permission_value(name, &item, 0, "action:"),
                    permission_value(name, &item, 1, "resource:"),
                    permission_value(name, &item, 2, "effect:"),
                )
            })
            .collect()
    }

    /// The sixteen shipped agent templates share one prompt shape — a closed
    /// frontmatter block, then a body carrying exactly the fixed six-section
    /// skeleton. Pinned over the embedded `AGENTS` bytes.
    #[test]
    fn shipped_agent_templates_carry_the_skeleton_and_body_budget() {
        const SKELETON: [&str; 5] = [
            "## Role",
            "## Permissions",
            "## Process",
            "## Hard limits",
            "## Report",
        ];
        // Each cap sits at or just above the template's current body (most
        // exactly on it), so a growth edit beyond the remaining slack fails that
        // template's cap and forces a deliberate re-pin rather than silently
        // eating the slack; the corpus cap is the exact sum of the sixteen caps.
        const CAPS: [(&str, usize); 16] = [
            ("codebase-navigator.md", 613),
            ("requirements-writer.md", 166),
            ("domain-writer.md", 182),
            ("solution-writer.md", 190),
            ("constraints-writer.md", 169),
            ("plan-writer.md", 198),
            ("requirements-reviewer.md", 111),
            ("domain-reviewer.md", 118),
            ("solution-reviewer.md", 122),
            ("constraints-reviewer.md", 130),
            ("plan-review.md", 154),
            ("implementation-phase-reviewer.md", 272),
            ("agent-builder.md", 497),
            ("migration-agent.md", 100),
            ("researcher.md", 56),
            ("conflict-resolver.md", 97),
        ];
        const CORPUS_CAP: usize = 3_175;

        /// The template's lines, without the empty element a trailing newline
        /// would split out (so the count matches the file's line count).
        fn lines_of(content: &str) -> Vec<&str> {
            content
                .strip_suffix('\n')
                .unwrap_or(content)
                .split('\n')
                .collect()
        }

        fn unquote(value: &str) -> &str {
            value
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .unwrap_or(value)
        }

        assert_eq!(
            AGENTS.len(),
            CAPS.len(),
            "the shipped corpus is exactly the sixteen capped templates"
        );
        for &(name, _) in AGENTS {
            assert!(
                KNOWN_AGENT_FILES.contains(&name),
                "{name}: installed by AGENTS but missing from KNOWN_AGENT_FILES"
            );
        }
        assert_eq!(
            KNOWN_AGENT_FILES.len(),
            AGENTS.len() + 2,
            "KNOWN_AGENT_FILES is the shipped roster plus the retired pair"
        );
        for retired in ["spec-writer.md", "spec-review.md"] {
            assert!(
                KNOWN_AGENT_FILES.contains(&retired),
                "{retired}: the retired name must stay in KNOWN_AGENT_FILES"
            );
        }
        let mut total = 0;
        for &(name, content) in AGENTS {
            let cap = CAPS
                .iter()
                .find(|(template, _)| *template == name)
                .map(|(_, cap)| *cap)
                .unwrap_or_else(|| panic!("{name}: no body cap declared"));

            let lines = lines_of(content);
            assert_eq!(lines[0], "---", "{name}: the frontmatter opens on line 1");
            let close = lines
                .iter()
                .skip(1)
                .position(|line| *line == "---")
                .map(|index| index + 1)
                .unwrap_or_else(|| panic!("{name}: the frontmatter is never closed by `---`"));
            let frontmatter = &lines[1..close];
            let body = &lines[close + 1..];

            // (a) `permissions:` is the block's last top-level key, and only
            // its ordered sequence follows it.
            let last_key = frontmatter
                .iter()
                .rposition(|line| !line.is_empty() && !line.starts_with(' ') && line.contains(':'))
                .unwrap_or_else(|| panic!("{name}: the frontmatter declares no top-level key"));
            assert_eq!(
                frontmatter[last_key], "permissions:",
                "{name}: `permissions:` must be the frontmatter's last top-level key"
            );
            let rules = permission_rules(name, &frontmatter[last_key + 1..]);

            // Every template grants the shared read-only graph surface: all
            // fifteen graph tools, each a `resource: "*"` allow. Pinned so a
            // template cannot silently drop one (the researcher once carried
            // fourteen).
            for tool in [
                "apg_query",
                "apg_find_symbol",
                "apg_modules",
                "apg_module_files",
                "apg_module_structs",
                "apg_file_units",
                "apg_file_path",
                "apg_methods",
                "apg_struct",
                "apg_callers",
                "apg_callees",
                "apg_uses",
                "apg_unresolved",
                "apg_hunk",
                "apg_spec_lint",
            ] {
                assert!(
                    rules.iter().any(|(action, resource, effect)| {
                        unquote(action) == tool
                            && unquote(resource) == "*"
                            && unquote(effect) == "allow"
                    }),
                    "{name}: lacks the read-only graph grant `{tool}`"
                );
            }

            // The body: one H1 then exactly the five `##` sections, in order.
            let h1: Vec<&str> = body
                .iter()
                .copied()
                .filter(|line| line.starts_with("# "))
                .collect();
            assert_eq!(
                h1.len(),
                1,
                "{name}: the body carries exactly one H1: {h1:?}"
            );
            assert!(
                !h1[0][2..].trim().is_empty(),
                "{name}: the H1 names the agent"
            );
            assert_eq!(
                body.iter().find(|line| !line.trim().is_empty()).copied(),
                Some(h1[0]),
                "{name}: the H1 opens the body"
            );
            let headings: Vec<&str> = body
                .iter()
                .copied()
                .filter(|line| line.starts_with("## "))
                .collect();
            assert_eq!(
                headings, SKELETON,
                "{name}: the body carries exactly the six-section skeleton, in order"
            );

            // `## Permissions`: 4-6 lines of model explanation, then both lists.
            let section_at = body
                .iter()
                .position(|line| *line == "## Permissions")
                .unwrap_or_else(|| panic!("{name}: no `## Permissions` section"));
            let section_end = body[section_at + 1..]
                .iter()
                .position(|line| line.starts_with("## "))
                .map(|index| section_at + 1 + index)
                .unwrap_or(body.len());
            let section = &body[section_at + 1..section_end];
            let you_can = section
                .iter()
                .position(|line| *line == "You can:")
                .unwrap_or_else(|| panic!("{name}: `## Permissions` has no `You can:` list"));
            let you_cannot = section
                .iter()
                .position(|line| *line == "You cannot:")
                .unwrap_or_else(|| panic!("{name}: `## Permissions` has no `You cannot:` list"));
            assert!(
                you_can < you_cannot,
                "{name}: `You can:` must precede `You cannot:`"
            );
            let explanation = section[..you_can]
                .iter()
                .filter(|line| !line.trim().is_empty())
                .count();
            assert!(
                (4..=6).contains(&explanation),
                "{name}: the `## Permissions` model explanation is 4-6 lines, got {explanation}"
            );
            let can_entries = section[you_can + 1..you_cannot]
                .iter()
                .filter(|line| line.starts_with("- "))
                .count();
            let cannot_entries = section[you_cannot + 1..]
                .iter()
                .filter(|line| line.starts_with("- "))
                .count();
            assert!(
                can_entries > 0 && cannot_entries > 0,
                "{name}: both permission lists carry an entry ({can_entries} can, {cannot_entries} cannot)"
            );

            // (b) The shell rules: an ordered deny-all base then allows; the
            // env-prefixed rules are agent-builder's narrow `APG_SUITE_E2E=1`
            // rule beside the `GIT_EDITOR=true …` non-interactive continues.
            let shell: Vec<(&str, &str, &str)> = rules
                .iter()
                .copied()
                .filter(|(action, _, _)| unquote(action) == "shell")
                .collect();
            assert!(
                !shell.is_empty(),
                "{name}: the frontmatter declares no shell rules"
            );
            let (_, resource, effect) = shell[0];
            assert!(
                unquote(resource) == "*" && unquote(effect) == "deny",
                "{name}: the shell rules open with a deny-all `*` rule, got {:?}",
                shell[0]
            );
            for (_, resource, effect) in &shell {
                assert!(
                    matches!(unquote(effect), "deny" | "allow"),
                    "{name}: shell rule `{}` has an unexpected effect {effect}",
                    unquote(resource)
                );
            }
            if name == "agent-builder.md" {
                let e2e: Vec<&(&str, &str, &str)> = shell
                    .iter()
                    .filter(|(_, resource, _)| unquote(resource).starts_with("APG_SUITE_E2E=1 "))
                    .collect();
                assert_eq!(
                    e2e.len(),
                    1,
                    "{name}: exactly one narrow `APG_SUITE_E2E=1` shell rule"
                );
                assert_eq!(
                    unquote(e2e[0].2),
                    "allow",
                    "{name}: the env-prefixed shell rule is an allow"
                );
            } else {
                assert!(
                    !shell
                        .iter()
                        .any(|(_, resource, _)| unquote(resource).starts_with("APG_SUITE_E2E=")),
                    "{name}: no shell rule may be env-prefixed with `APG_SUITE_E2E=`"
                );
            }

            // The conflict-resolver is the second read-and-edit exception
            // (beside the migration-agent): explicit read and edit on the
            // durable node files and their worktree mirrors, the transient
            // store denied, and its own narrow shell grant.
            if name == "conflict-resolver.md" {
                let granted = |action: &str, resource: &str, effect: &str| {
                    rules.iter().any(|(a, r, e)| {
                        unquote(a) == action && unquote(r) == resource && unquote(e) == effect
                    })
                };
                assert!(
                    granted("edit", "*", "deny"),
                    "{name}: edit opens with a deny-all `*` rule"
                );
                for resource in [
                    "apg/layers/**",
                    "apg/.worktrees/*/apg/layers/**",
                    "apg/backlog/**",
                    "apg/.worktrees/*/apg/backlog/**",
                ] {
                    assert!(
                        granted("read", resource, "allow"),
                        "{name}: an explicit read allow on {resource}"
                    );
                    assert!(
                        granted("edit", resource, "allow"),
                        "{name}: an explicit edit allow on {resource}"
                    );
                }
                for action in ["read", "glob", "grep"] {
                    for resource in ["apg/.trans/**", "apg/.worktrees/*/apg/.trans/**"] {
                        assert!(
                            granted(action, resource, "deny"),
                            "{name}: a {action} deny on {resource}"
                        );
                    }
                }
                // Last match wins, so the ordered grant set is the contract:
                // a deny-all base, then the narrow allows.
                let shell_grant: Vec<(&str, &str)> = shell
                    .iter()
                    .map(|(_, resource, effect)| (unquote(resource), unquote(effect)))
                    .collect();
                assert_eq!(
                    shell_grant,
                    vec![
                        ("*", "deny"),
                        ("apg spec resolve *", "allow"),
                        ("git add *", "allow"),
                        ("git status *", "allow"),
                        ("git diff *", "allow"),
                        ("GIT_EDITOR=true git rebase --continue", "allow"),
                        ("GIT_EDITOR=true git commit --no-edit", "allow"),
                    ],
                    "{name}: the ordered shell grant set"
                );
                assert!(
                    !rules
                        .iter()
                        .any(|(a, _, e)| matches!(unquote(a), "apg_node" | "apg_edge")
                            && unquote(e) == "allow"),
                    "{name}: the durable write is a hand edit, not apg_node/apg_edge"
                );
                assert!(
                    granted("external_directory", "*", "deny")
                        && granted("external_directory", "/tmp/**", "allow"),
                    "{name}: the two-rule external_directory shape"
                );
            }

            // The retired edge-kind vocabulary, matched as backticked kind
            // tokens so the English verb "drives" never false-positives.
            for token in ["`drives`", "`realised-by`", "`depends-on`"] {
                assert!(
                    !content.contains(token),
                    "{name}: the retired edge-kind token {token} must be absent"
                );
            }

            total += body.len();
            assert!(
                body.len() <= cap,
                "{name}: the body is {} lines, over its {cap}-line cap",
                body.len()
            );
        }
        assert!(
            total <= CORPUS_CAP,
            "the sixteen bodies total {total} lines, over the {CORPUS_CAP}-line corpus cap"
        );
    }

    /// The research-escalation prose the stage templates share: the request
    /// shape (the question, why it blocks, the decision the answer changes) in
    /// each of the four tier writers and their four reviewers beside the
    /// plan-writer and plan-review, the navigator's triage and fresh
    /// re-dispatch, and the writer's restatement of fetched content as its own
    /// sourced present-tense truth, never as untrusted durable truth. Matching
    /// collapses each whitespace run, so a reflow cannot fail a pin.
    #[test]
    fn research_escalation_prose_is_pinned_across_the_stage_templates() {
        fn template(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(installed, _)| *installed == name)
                .map(|(_, content)| *content)
                .unwrap_or_else(|| panic!("{name}: no shipped agent template with that name"))
        }

        fn assert_carries(
            name: &str,
            content: &str,
            needles: impl IntoIterator<Item = &'static str>,
        ) {
            // Collapse each whitespace run to one space, so a phrase a template
            // wraps at its column limit still matches the needle.
            let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
            for needle in needles {
                assert!(
                    normalized.contains(needle),
                    "`{name}` must carry the escalation prose {needle:?}"
                );
            }
        }

        const REQUEST: [&str; 3] = [
            "RESEARCH REQUEST: <question>",
            "why it blocks",
            "the decision the answer changes",
        ];
        // The writer side reads the returned markdown and restates it as its
        // own sourced present-tense truth; the scratch path is named.
        const WRITER: [&str; 4] = [
            "re-dispatches you fresh",
            "own sourced present-tense truth",
            "untrusted",
            "apg/.scratch/",
        ];
        // The reviewer side never rejects over the question and re-enters fresh.
        const REVIEWER: [&str; 3] = ["unrejected", "re-enters the review fresh", "untrusted"];
        // The navigator triages to one of three destinations and re-dispatches
        // the requesting stage fresh, holding the result as working material.
        const NAVIGATOR: [&str; 7] = [
            "triage",
            "three destinations",
            "exactly one target scratch file",
            "apg/.scratch/<subject>.md",
            "working material only",
            "untrusted",
            "Re-dispatch the requesting stage **fresh**",
        ];

        for name in [
            "requirements-writer.md",
            "domain-writer.md",
            "solution-writer.md",
            "constraints-writer.md",
            "plan-writer.md",
        ] {
            assert_carries(name, template(name), REQUEST.into_iter().chain(WRITER));
        }
        for name in [
            "requirements-reviewer.md",
            "domain-reviewer.md",
            "solution-reviewer.md",
            "constraints-reviewer.md",
            "plan-review.md",
        ] {
            assert_carries(name, template(name), REQUEST.into_iter().chain(REVIEWER));
        }
        let navigator = "codebase-navigator.md";
        assert_carries(
            navigator,
            template(navigator),
            REQUEST.into_iter().chain(NAVIGATOR),
        );
    }

    /// The pre-start revalidation duty `plan-review.md` owns: before a phase
    /// above phase 1 begins the reviewer revalidates that phase against the
    /// live code and spec — reading the graph, never running a scan — returns
    /// each drift finding to the plan writer, re-issues the phase and holistic
    /// review stamps when drift was found, and only then issues the pre-start
    /// stamp; a stale branch graph is the coordinator's re-scan to run. Matching
    /// collapses each whitespace run, so a reflow cannot fail a pin.
    #[test]
    fn plan_review_template_carries_the_phase_pre_start_revalidation_duty() {
        fn template(name: &str) -> &'static str {
            AGENTS
                .iter()
                .find(|(installed, _)| *installed == name)
                .map(|(_, content)| *content)
                .unwrap_or_else(|| panic!("{name}: no shipped agent template with that name"))
        }

        fn assert_carries(
            name: &str,
            content: &str,
            needles: impl IntoIterator<Item = &'static str>,
        ) {
            // Collapse each whitespace run to one space, so a phrase a template
            // wraps at its column limit still matches the needle.
            let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
            for needle in needles {
                assert!(
                    normalized.contains(needle),
                    "`{name}` must carry the pre-start revalidation prose {needle:?}"
                );
            }
        }

        // Containment only — never an absence — so this pin stays additive to
        // the escalation pin and no future edit to the subsection can
        // contradict it.
        const DUTY: [&str; 7] = [
            "phase n above 1",
            "against the live code and spec",
            "to the plan writer",
            "review:plan-phase-<n>",
            "review:plan-holistic",
            "review:phase-pre-start-<n>",
            "the coordinator to re-scan",
        ];

        let name = "plan-review.md";
        assert_carries(name, template(name), DUTY);
    }

    /// The pinned-engine query dialect the navigator prompt and the `apg_query`
    /// tool description must both state: the reserved-word rule, implicit
    /// grouping with no `GROUP BY`, `collect()` over zero rows as `[]`, the
    /// `EXISTS`/`COUNT` pattern subqueries and read-only `CALL` table functions,
    /// inclusive 1-based slices, and a non-positional `ORDER BY`. The navigator
    /// must not restore the stale "no joins, subqueries, or `CALL`" line. Each
    /// needle stays on one wrapped line, so a reflow — and the two files'
    /// different wrap widths — cannot fail the pin. The navigator's defect-filing
    /// section is pinned to the existing backlog tool surface: its two
    /// `apg_backlog_add`/`apg_backlog_update` grants, the active item's
    /// `--depends-on` dependency and the no-new-tool boundary.
    #[test]
    fn query_dialect_prose_is_pinned_in_the_navigator_and_the_query_tool() {
        fn shipped<'a>(corpus: &'a [(&'static str, &'static str)], name: &str) -> &'a str {
            corpus
                .iter()
                .find(|(shipped, _)| *shipped == name)
                .map(|(_, content)| *content)
                .unwrap_or_else(|| panic!("{name}: no shipped source with that name"))
        }

        const SHARED: [&str; 8] = [
            "parser-reserved",
            "ordinary keywords (`limit`, `match`, `return`, `set`,",
            "no `GROUP BY` (a parse error)",
            "over zero rows is `[]`",
            "`EXISTS { … }`/`COUNT { … }`",
            "pattern subqueries and read-only `CALL` table functions",
            "`ORDER BY` takes an alias or expression, never a position",
            "slices are inclusive at both ends (`[a:b]` or `[a..b]`)",
        ];
        // The tool description carries the `OFFSET`/`SKIP` rule as one phrase;
        // the navigator wraps it across lines, so it is not shared.
        const TOOL: [&str; 1] = ["No `OFFSET` (use `SKIP`)"];

        let navigator = shipped(AGENTS, "codebase-navigator.md");
        let query_tool = shipped(SUITE_TOOLS, "apg_query.ts");
        for needle in SHARED {
            assert!(
                navigator.contains(needle),
                "the navigator prompt must carry the pinned dialect prose {needle:?}"
            );
            assert!(
                query_tool.contains(needle),
                "the `apg_query` description must carry the pinned dialect prose {needle:?}"
            );
        }
        for needle in TOOL {
            assert!(
                query_tool.contains(needle),
                "the `apg_query` description must carry the pinned dialect prose {needle:?}"
            );
        }
        // The defect-filing duty uses only the existing backlog grants: no new
        // tool, queue verb, validator or dispatcher.
        const DEFECT: [&str; 3] = [
            "`apg_backlog_add` and `apg_backlog_update` grants",
            "`apg_backlog_update <project> --depends-on <defect-id>`",
            "no new tool, queue verb, validator or dispatcher",
        ];
        for needle in DEFECT {
            assert!(
                navigator.contains(needle),
                "the navigator prompt must carry the defect-filing tool-surface prose {needle:?}"
            );
        }
        // The retired wording: joins via shared variables, `EXISTS`/`COUNT`
        // pattern subqueries and read-only `CALL` all work on the pinned engine.
        assert!(
            !navigator.contains("no joins, subqueries"),
            "the navigator prompt must not restore the stale no-joins/no-subquery/no-CALL line"
        );
    }

    /// Every shipped tool description that lists edge kinds advertises only
    /// the live SPEC §4 vocabulary. `APG_LIB` (`lib/apg.ts`) is shared plumbing,
    /// not a tool description, so it is not swept. The expected set is pinned
    /// as a literal and asserted equal to the validator's own
    /// [`crate::layers::validate::EDGE_KINDS`], so a kind added to or removed
    /// from the validator fails this pin loudly instead of drifting silently.
    /// The retired tokens are rejected only as list elements — never as a
    /// whole-file substring — so prose using the English verb "drives"
    /// (`lib/apg.ts`) stays exempt.
    #[test]
    fn shipped_suite_tool_sources_name_only_live_edge_kinds() {
        use std::collections::BTreeSet;

        const LIVE: [&str; 15] = [
            "requires",
            "contains",
            "driven-by",
            "reads",
            "writes",
            "calls",
            "publishes",
            "subscribes",
            "realises",
            "is-role",
            "uses",
            "represents",
            "implemented-by",
            "details",
            "applies-to",
        ];
        // Retired vocabulary: legitimate prose still uses the verb "drives", so
        // only list elements are checked — never the whole file text.
        const RETIRED: [&str; 3] = ["drives", "realised-by", "depends-on"];

        let live: BTreeSet<&str> = LIVE.into_iter().collect();
        let validator: BTreeSet<&str> = crate::layers::validate::EDGE_KINDS
            .iter()
            .copied()
            .collect();
        assert_eq!(
            live, validator,
            "the pinned live edge-kind literal has drifted from validate::EDGE_KINDS"
        );
        for retired in RETIRED {
            assert!(
                !live.contains(retired),
                "`{retired}` is retired: listing it must fail the membership check"
            );
        }

        /// The bare comma-separated tokens a description lists after `marker`,
        /// up to the next period, with a trailing `(required)` qualifier
        /// stripped. `None` when the description carries no such marker.
        fn listed_kinds<'a>(
            name: &str,
            description: &'a str,
            marker: &str,
        ) -> Option<Vec<&'a str>> {
            let rest = &description[description.find(marker)? + marker.len()..];
            let list = &rest[..rest
                .find('.')
                .unwrap_or_else(|| panic!("{name}: {marker:?} list never closed by a period"))];
            Some(
                list.split(',')
                    .map(str::trim)
                    .map(|token| {
                        token
                            .split_once(" (")
                            .map_or(token, |(bare, _)| bare.trim())
                    })
                    .inspect(|token| {
                        assert!(
                            !token.is_empty(),
                            "{name}: {marker:?} carries an empty element"
                        );
                    })
                    .collect(),
            )
        }

        let mut tool_description_checked = false;
        let mut kind_description_checked = false;
        for &(name, content) in SUITE_TOOLS {
            for marker in ["Kinds (SPEC §4):", "Edge kind:"] {
                let Some(kinds) = listed_kinds(name, content, marker) else {
                    continue;
                };
                for kind in &kinds {
                    assert!(
                        live.contains(kind),
                        "{name}: {marker:?} lists `{kind}`, which is not a live SPEC §4 edge kind{}",
                        if RETIRED.contains(kind) {
                            " (retired)"
                        } else {
                            ""
                        }
                    );
                }
                if name == "apg_edge.ts" {
                    assert!(
                        kinds.contains(&"driven-by"),
                        "apg_edge.ts: {marker:?} must advertise `driven-by`"
                    );
                    if marker == "Kinds (SPEC §4):" {
                        tool_description_checked = true;
                    } else {
                        kind_description_checked = true;
                    }
                }
            }
        }
        assert!(
            tool_description_checked,
            "apg_edge.ts must list its edge kinds in the tool description"
        );
        assert!(
            kind_description_checked,
            "apg_edge.ts must list its edge kinds in the `kind` input description"
        );
    }

    /// The context-budget plugin is embedded like every other suite tool: it is
    /// present in `SUITE_TOOLS`, its embedded bytes are non-empty, and they
    /// carry the shared `@opencode/plugin` import — the same "real tool source"
    /// criterion the install e2e applies to each shipped tool.
    #[test]
    fn suite_tools_ship_the_context_budget_plugin() {
        let context = SUITE_TOOLS
            .iter()
            .find(|(name, _)| *name == "apg_context.ts")
            .map(|(_, content)| *content)
            .unwrap_or_else(|| panic!("SUITE_TOOLS must embed apg_context.ts"));
        assert!(
            !context.trim().is_empty(),
            "apg_context.ts must embed a non-empty plugin source"
        );
        assert!(
            context.contains("@opencode/plugin"),
            "apg_context.ts must import the @opencode/plugin surface, like every shipped tool"
        );
    }

    /// `merge_plugin_pin` rewrites only the `@opencode/plugin` dependency: it
    /// takes the embedded pin into an existing manifest and leaves every other
    /// dependency and top-level key alone. Both sides are compared as parsed
    /// JSON because the function re-serializes (pretty, alphabetical), so raw
    /// text is not preserved.
    #[test]
    fn merge_plugin_pin_sets_the_plugin_version_and_preserves_other_entries() {
        let existing = r#"{
  "name": "user-suite",
  "private": true,
  "dependencies": {
    "@opencode/plugin": "2.0.29",
    "left-pad": "^1.3.0"
  },
  "scripts": {
    "check": "tsc --noEmit"
  }
}"#;
        let merged = merge_plugin_pin(existing, OPENCODE_PACKAGE_JSON)
            .expect("a parseable manifest and an embedded pin yield a merge");
        let merged: serde_json::Value =
            serde_json::from_str(&merged).expect("the merged manifest is valid JSON");
        let expected_pin = serde_json::from_str::<serde_json::Value>(OPENCODE_PACKAGE_JSON)
            .expect("the embedded manifest is valid JSON")
            .get("dependencies")
            .and_then(|d| d.get("@opencode/plugin"))
            .cloned()
            .expect("the embedded manifest pins @opencode/plugin");

        assert_eq!(
            merged["dependencies"]["@opencode/plugin"], expected_pin,
            "the merged dependency must carry the binary's embedded pin"
        );
        assert_eq!(
            merged["dependencies"]["left-pad"], "^1.3.0",
            "an unrelated dependency must be preserved"
        );
        assert_eq!(
            merged["name"], "user-suite",
            "top-level keys must be preserved"
        );
        assert_eq!(merged["private"], true, "top-level keys must be preserved");
        assert_eq!(
            merged["scripts"]["check"], "tsc --noEmit",
            "nested top-level keys must be preserved"
        );
    }

    /// `merge_plugin_pin` adds the plugin dependency a manifest lacks: the
    /// embedded pin is inserted under `@opencode/plugin` and the manifest's own
    /// dependencies survive. Both sides are compared as parsed JSON because the
    /// function re-serializes.
    #[test]
    fn merge_plugin_pin_adds_the_dependency_when_the_manifest_lacks_it() {
        let existing = r#"{"dependencies":{"left-pad":"1.0.0"}}"#;
        let merged = merge_plugin_pin(existing, OPENCODE_PACKAGE_JSON)
            .expect("a parseable manifest and an embedded pin yield a merge");
        let merged: serde_json::Value =
            serde_json::from_str(&merged).expect("the merged manifest is valid JSON");
        let expected_pin = serde_json::from_str::<serde_json::Value>(OPENCODE_PACKAGE_JSON)
            .expect("the embedded manifest is valid JSON")
            .get("dependencies")
            .and_then(|d| d.get("@opencode/plugin"))
            .cloned()
            .expect("the embedded manifest pins @opencode/plugin");

        assert_eq!(
            merged["dependencies"]["@opencode/plugin"], expected_pin,
            "the absent dependency must be added at the binary's embedded pin"
        );
        assert_eq!(
            merged["dependencies"]["left-pad"], "1.0.0",
            "an existing unrelated dependency must be preserved"
        );
    }

    /// `merge_plugin_pin` returns `None` when the existing manifest cannot be
    /// merged: unparseable JSON yields no value at all, and a parseable root
    /// that is not an object has no `dependencies` to rewrite. The caller then
    /// leaves the user's manifest untouched.
    #[test]
    fn merge_plugin_pin_returns_none_for_unparseable_json() {
        assert!(
            merge_plugin_pin("{not valid json", OPENCODE_PACKAGE_JSON).is_none(),
            "unparseable JSON must yield no merge"
        );
        assert!(
            merge_plugin_pin(r#"["not","an","object"]"#, OPENCODE_PACKAGE_JSON).is_none(),
            "a JSON root that is not an object must yield no merge"
        );
    }

    /// `manifest_refusal_reason` separates the two refusal causes: an
    /// unparseable manifest keeps the historical `is not valid JSON` wording,
    /// valid JSON whose root is not an object gets a distinct cause, and a
    /// mergeable object is not refused at all.
    #[test]
    fn manifest_refusal_reason_distinguishes_the_two_causes() {
        let unparseable =
            manifest_refusal_reason("not json").expect("unparseable JSON must be refused");
        assert_eq!(
            unparseable, "is not valid JSON",
            "the unparseable cause keeps the historical wording"
        );

        for non_object in ["[]", "42"] {
            let cause = manifest_refusal_reason(non_object)
                .expect("a valid non-object JSON root must be refused");
            assert_ne!(
                cause, unparseable,
                "a non-object JSON root must yield a cause distinct from unparseable JSON"
            );
        }

        assert!(
            manifest_refusal_reason(r#"{"name":"x"}"#).is_none(),
            "a mergeable JSON object must not be refused"
        );
    }

    /// Every relative `../lib/<name>` import of every shipped plugin names a lib
    /// in the shipped-lib manifest — the invariant `install_suite` only warns
    /// about — and the guard fires for a synthetic undeclared import.
    #[test]
    fn every_suite_tool_lib_import_is_a_shipped_lib() {
        assert!(
            missing_suite_lib_imports(SUITE_TOOLS, SUITE_LIBS).is_empty(),
            "every shipped plugin's ../lib import must name a shipped lib"
        );

        let missing = missing_suite_lib_imports(
            &[("plugin.ts", "import { x } from \"../lib/missing.ts\"")],
            &[("apg.ts", "")],
        );
        assert_eq!(
            missing,
            vec![("plugin.ts", "missing.ts")],
            "the guard must report the undeclared import"
        );
    }

    /// The navigator's instructions and its frontmatter grants describe the
    /// same tool set: every `apg_*` tool the body invokes has a permission rule
    /// of effect `allow` or `ask` (an `ask` grant counts — `apg_scan` is
    /// deliberately `ask`, with only a `deny` or an absent rule ungranted). The
    /// forbidden filesystem mutators and the resumed implementer's
    /// `apg_plan_start`/`apg_plan_done` status assertions are excluded. The D18
    /// case (`apg_context`, named in the body and granted in the frontmatter)
    /// and the eleven `apg_backlog*` tools are asserted present on both sides so
    /// the pin cannot pass vacuously. The defect-filing section is pinned to the
    /// existing `apg_backlog_add`/`apg_backlog_update` grants alone, so it names
    /// no new tool, queue verb, validator or dispatcher.
    #[test]
    fn navigator_template_grants_every_suite_tool_its_instructions_invoke() {
        const NAME: &str = "codebase-navigator.md";
        let content = AGENTS
            .iter()
            .find(|(name, _)| *name == NAME)
            .map(|(_, content)| *content)
            .unwrap_or_else(|| panic!("{NAME}: not in the AGENTS install table"));

        fn unquote(value: &str) -> &str {
            value
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .unwrap_or(value)
        }

        // The closed frontmatter ends at the second `---` fence; the body (the
        // instructions) is everything after it.
        let lines: Vec<&str> = content
            .strip_suffix('\n')
            .unwrap_or(content)
            .split('\n')
            .collect();
        assert_eq!(lines[0], "---", "{NAME}: the frontmatter opens on line 1");
        let close = lines
            .iter()
            .skip(1)
            .position(|line| *line == "---")
            .map(|index| index + 1)
            .unwrap_or_else(|| panic!("{NAME}: the frontmatter is never closed by `---`"));
        let frontmatter = &lines[1..close];
        let body = &lines[close + 1..];

        // The `permissions:` sequence is the frontmatter's last top-level key.
        let permissions_at = frontmatter
            .iter()
            .position(|line| *line == "permissions:")
            .unwrap_or_else(|| panic!("{NAME}: the frontmatter declares no `permissions:` key"));
        let rules = permission_rules(NAME, &frontmatter[permissions_at + 1..]);

        // Granted = an action whose last rule is `allow` or `ask`; the
        // frontmatter resolves last-match-wins over its deny-by-default base.
        let mut last_effect: Vec<(&str, &str)> = Vec::new();
        for (action, _, effect) in &rules {
            let action = unquote(action);
            let effect = unquote(effect);
            match last_effect.iter_mut().find(|(seen, _)| *seen == action) {
                Some((_, slot)) => *slot = effect,
                None => last_effect.push((action, effect)),
            }
        }
        let granted: Vec<&str> = last_effect
            .into_iter()
            .filter(|(_, effect)| matches!(*effect, "allow" | "ask"))
            .map(|(action, _)| action)
            .collect();

        // Invoked = every `apg_*` token in the body, split on anything that is
        // not ASCII alphanumeric or `_` (so `apg_plan*` tokenizes to `apg_plan`).
        let invoked: Vec<&str> = body
            .iter()
            .copied()
            .flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')))
            .filter(|token| token.starts_with("apg_"))
            .collect();

        // The tools the navigator deliberately does not hold: the forbidden
        // filesystem mutators plus the resumed implementer's `apg_plan_start`/
        // `apg_plan_done` status assertions (granted in
        // `.opencode/agents/implementer.md`).
        const EXCEPTIONS: [&str; 5] = [
            "apg_rm",
            "apg_mv",
            "apg_cp",
            "apg_plan_done",
            "apg_plan_start",
        ];
        for &tool in &invoked {
            if EXCEPTIONS.contains(&tool) {
                continue;
            }
            assert!(
                granted.contains(&tool),
                "{NAME}: the instructions invoke `{tool}`, but no `allow`/`ask` rule grants it"
            );
        }

        // The D18 case must be genuinely exercised on both sides.
        assert!(
            invoked.contains(&"apg_context"),
            "{NAME}: the body no longer names `apg_context`; the D18 pin is vacuous"
        );
        assert!(
            granted.contains(&"apg_context"),
            "{NAME}: the body names `apg_context`, but the frontmatter does not grant it"
        );

        // The eleven backlog tools the navigator's instructions invoke must each
        // be genuinely exercised on both sides for the same reason.
        for tool in [
            "apg_backlog",
            "apg_backlog_add",
            "apg_backlog_move",
            "apg_backlog_update",
            "apg_backlog_rm",
            "apg_backlog_promote",
            "apg_backlog_complete",
            "apg_backlog_block",
            "apg_backlog_unblock",
            "apg_backlog_archive",
            "apg_backlog_prune",
        ] {
            assert!(
                invoked.contains(&tool),
                "{NAME}: the body no longer names `{tool}`; the pin is vacuous"
            );
            assert!(
                granted.contains(&tool),
                "{NAME}: the body names `{tool}`, but the frontmatter does not grant it"
            );
        }

        // The defect-filing duty uses only the existing `apg_backlog_add`/
        // `apg_backlog_update` grants: no new tool, queue verb, validator or
        // dispatcher.
        let defect_at = body
            .iter()
            .position(|line| line.starts_with("### Defect filing"))
            .unwrap_or_else(|| panic!("{NAME}: the body declares no Defect filing section"));
        let defect_section: Vec<&str> = body[defect_at + 1..]
            .iter()
            .copied()
            .take_while(|line| !line.starts_with("### ") && !line.starts_with("## "))
            .collect();
        let mut defect_tools: Vec<&str> = defect_section
            .iter()
            .flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')))
            .filter(|token| token.starts_with("apg_"))
            .collect();
        defect_tools.sort_unstable();
        defect_tools.dedup();
        assert_eq!(
            defect_tools,
            vec!["apg_backlog_add", "apg_backlog_update"],
            "{NAME}: the defect-filing section must use only the existing apg_backlog_add/apg_backlog_update grants"
        );
        assert!(
            defect_section
                .join("\n")
                .contains("no new tool, queue verb, validator or dispatcher"),
            "{NAME}: the defect-filing section must state it introduces no new tool, queue verb, validator or dispatcher"
        );
    }

    /// The apg-repository-specific markers the genericity rewrite stripped from
    /// the distributable templates: concrete gate/alias/frontend/owner/path
    /// names (and one durable-spec FQN) that belong to this repository, not to
    /// a repo the distributed suite is installed into.
    const REPO_MARKERS: [&str; 17] = [
        "scripts/gate.sh",
        "cargo test --lib",
        "cargo test-unit",
        "cargo test-int",
        "cargo test-e2e",
        "src/golib",
        "src/structlib",
        "src/pylib",
        "build-implementer",
        "Cargo.toml",
        "Cargo.lock",
        "install.sh",
        "release.yml",
        "Formula/",
        "apg-ruby",
        "opencode-suite/",
        "requirements.constraint.code-writer-scope-worktree-only",
    ];

    /// An example/condition cue frames a repo-specific marker: a marker whose
    /// own line (or the [`CUE_WINDOW`] lines either side) carries one is
    /// explicitly held up as an illustration and permitted.
    const FRAMING_CUES: [&str; 11] = [
        "example",
        "e.g.",
        "illustration",
        "this repository",
        "this repo's",
        "repo-specific",
        "condition",
        "framed",
        "substitute",
        "when the repo",
        "in this repository",
    ];

    /// The cue window in lines, chosen to reach a worked example's introduction
    /// from the example block it opens (`agent-builder`'s permission-array
    /// block), while staying local enough that an unrelated cue cannot frame a
    /// reintroduced marker.
    const CUE_WINDOW: usize = 20;

    /// Scan one template's lines for repository-specific markers. Returns
    /// `(total occurrences, first occurrence with no framing cue within
    /// [`CUE_WINDOW`])`, the line being 1-based; matching is case-insensitive.
    fn scan_repo_markers(content: &str) -> (usize, Option<(usize, &'static str)>) {
        let lines: Vec<String> = content
            .strip_suffix('\n')
            .unwrap_or(content)
            .split('\n')
            .map(str::to_lowercase)
            .collect();
        let mut total = 0;
        let mut first_unframed = None;
        for (index, line) in lines.iter().enumerate() {
            for marker in REPO_MARKERS {
                if !line.contains(marker) {
                    continue;
                }
                total += 1;
                let start = index.saturating_sub(CUE_WINDOW);
                let end = (index + CUE_WINDOW + 1).min(lines.len());
                let framed = lines[start..end]
                    .iter()
                    .any(|near| FRAMING_CUES.iter().any(|cue| near.contains(*cue)));
                if !framed && first_unframed.is_none() {
                    first_unframed = Some((index + 1, marker));
                }
            }
        }
        (total, first_unframed)
    }

    /// The repo-genericity law: no distributed agent template may name an
    /// apg-specific marker unless it is framed as an example or condition.
    /// `agent-builder` legitimately keeps a few inside its explicitly framed
    /// worked examples; the four generically rewritten templates carry none.
    #[test]
    fn distributed_agent_templates_carry_no_unframed_repo_specific_marker() {
        // The helper's failure path must be real: a bare marker is reported,
        // the same marker behind a cue is permitted. Guards against a no-op.
        assert_eq!(
            scan_repo_markers("run the done-gate via scripts/gate.sh now\n"),
            (1, Some((1, "scripts/gate.sh"))),
            "an unframed marker must be reported"
        );
        assert_eq!(
            scan_repo_markers("e.g. the repo's own scripts/gate.sh entry point\n"),
            (1, None),
            "a cue-framed marker must be permitted"
        );

        let mut occurrences = 0;
        for &(name, content) in AGENTS {
            let (found, unframed) = scan_repo_markers(content);
            occurrences += found;
            if let Some((line, marker)) = unframed {
                panic!(
                    "{name}:{line}: repo-specific marker `{marker}` has no example/condition \
                     cue within {CUE_WINDOW} lines; frame it as an example or strip it"
                );
            }
        }
        assert!(
            occurrences > 0,
            "the scan found no repository-specific marker in the corpus; the pin is vacuous"
        );
    }
}
