use super::*;

fn write_valid_constraint_provenance_fixture(dir: &TempDir) -> Result<(), String> {
    dir.write(
        "plan.yaml",
        concat!(
            "tasks:\n",
            "  - id: T-EXAMPLE-1\n",
            "    status: completed\n",
            "  - id: T-EXAMPLE-2\n",
            "    status: pending\n",
        ),
    )?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "# Preferences\n\n",
            "Intro paragraph.\n\n",
            "## 1. Rules\n\n",
            "- **Active rule:** Keep invariants tight.\n",
            "    - `origin_task`: `T-EXAMPLE-1`.\n",
            "    - `enforcement_owner`: `xtask verify` (`check_alpha`, `check_top`) (`active`).\n",
            "    - `Revisit when:` compiler types subsume the check.\n",
            "- **Planned rule — planned (`T-EXAMPLE-2`):** Enforce later.\n",
            "    - `origin_task`: `T-EXAMPLE-2`.\n",
            "    - `enforcement_owner`: `clippy` (`planned (T-EXAMPLE-2)`).\n",
            "    - `Revisit when:` the lint graduates to active across the workspace.\n",
        ),
    )?;
    dir.write(
        "xtask/src/verify_checks.rs",
        concat!(
            "const DEMO_ALLOWLIST: &[&str] = &[];\n",
            "pub(crate) fn run_all(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    check_alpha(repo_root)?;\n",
            "    check_beta(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write(
        "xtask/src/main.rs",
        concat!(
            "fn run_verify(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    check_top(repo_root)?;\n",
            "    verify_checks::run_all(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write("xtask/src/primitive_audit.rs", "pub fn run() {}\n")?;
    dir.write("rules/ast-grep/primitive-obsession.yml", "id: demo\n")?;
    Ok(())
}

const SAMPLE_VERIFY_DESCRIPTORS: &[super::VerifyCheckDescriptor] = &[
    super::VerifyCheckDescriptor {
        name: "check_alpha",
        stratum: crate::domain::WorkStratum::L2ContractsAndDataModels,
        rule: "Enforce alpha invariant.",
        distinction: "Prevents alpha violations.",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "compiler enforces alpha",
    },
    super::VerifyCheckDescriptor {
        name: "check_beta",
        stratum: crate::domain::WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Enforce beta invariant.",
        distinction: "Prevents beta violations.",
        origin_task: "T-EXAMPLE-2",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "compiler enforces beta",
    },
];

const SAMPLE_TOP_DESCRIPTORS: &[super::VerifyCheckDescriptor] = &[super::VerifyCheckDescriptor {
    name: "check_top",
    stratum: crate::domain::WorkStratum::L3ArchitectureAndBoundaries,
    rule: "Enforce top invariant.",
    distinction: "Prevents top violations.",
    origin_task: "T-EXAMPLE-0",
    enforcement_owner: "xtask verify (active)",
    revisit_when: "compiler enforces top",
}];

const SAMPLE_ALLOWLIST_DESCRIPTORS: &[super::AllowlistProvenanceDescriptor] =
    &[super::AllowlistProvenanceDescriptor {
        name: "DEMO_ALLOWLIST",
        source_file: "xtask/src/verify_checks.rs",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "demo debt reaches zero",
    }];

const SAMPLE_PRIMITIVE_DESCRIPTORS: &[super::AllowlistProvenanceDescriptor] =
    &[super::AllowlistProvenanceDescriptor {
        name: "demo-exemption",
        source_file: "rules/ast-grep/primitive-obsession.yml",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "cargo xtask primitive-audit (active)",
        revisit_when: "wire DTOs move to generated types",
    }];

#[test]
fn constraint_provenance_accepts_valid_fixture_and_rejects_preferences_omissions()
-> Result<(), String> {
    let dir = TempDir::new("constraint-provenance-prefs")?;
    write_valid_constraint_provenance_fixture(&dir)?;

    assert_eq!(
        super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    for (label, bad_prefs, expected_fragment) in [
        ("empty sections", "# Preferences\n\nNo rules yet.\n", "no preference rule entries"),
        (
            "missing origin_task",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
            "missing `origin_task`",
        ),
        (
            "placeholder origin_task",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: TBD\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
            "empty or placeholder `origin_task`",
        ),
        (
            "missing enforcement_owner",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `Revisit when:` later.\n",
            "missing `enforcement_owner`",
        ),
        (
            "enforcement_owner missing active or planned status",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify`.\n    - `Revisit when:` later.\n",
            "explicit `active` or `planned (<TASK-ID>)` status",
        ),
        (
            "planned without task ID",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `clippy` (`planned ()`).\n    - `Revisit when:` later.\n",
            "without a non-empty `(<TASK-ID>)`",
        ),
        (
            "bare planned without parens",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `clippy` (`planned`).\n    - `Revisit when:` later.\n",
            "without a non-empty `(<TASK-ID>)`",
        ),
        (
            "missing Revisit when",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n",
            "missing `Revisit when:`",
        ),
        (
            "empty Revisit when",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:`   \n",
            "empty or placeholder `Revisit when:`",
        ),
        (
            "duplicate origin_task",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `origin_task`: `T-2`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
            "duplicate `origin_task`",
        ),
        (
            "planned task already completed in plan.yaml",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-EXAMPLE-1`.\n    - `enforcement_owner`: `xtask verify` (`planned (T-EXAMPLE-1)`).\n    - `Revisit when:` later.\n",
            "has `status: completed` in `plan.yaml`",
        ),
        (
            "planned task missing from plan.yaml",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-MISSING`.\n    - `enforcement_owner`: `xtask verify` (`planned (T-MISSING)`).\n    - `Revisit when:` later.\n",
            "does not exist in `plan.yaml`",
        ),
        (
            "planned task completed in rule heading/prose",
            "## 1. Rules\n\n- **Rule — planned (`T-EXAMPLE-1`):** Body.\n    - `origin_task`: `T-EXAMPLE-1`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
            "has `status: completed` in `plan.yaml`",
        ),
        (
            "unknown check_* cited in enforcement_owner",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-EXAMPLE-1`.\n    - `enforcement_owner`: `xtask verify` (`check_does_not_exist`) (`active`).\n    - `Revisit when:` later.\n",
            "unknown verify check `check_does_not_exist`",
        ),
    ] {
        dir.write("spec/PREFERENCES.md", bad_prefs)?;
        let err = super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .err()
        .ok_or_else(|| format!("expected `{label}` fixture to fail provenance check"))?;
        assert!(
            err.contains(expected_fragment),
            "fixture `{label}` expected `{expected_fragment}`, got: {err}"
        );
    }

    Ok(())
}

#[test]
fn constraint_provenance_rejects_missing_stale_and_empty_verify_descriptors() -> Result<(), String>
{
    let dir = TempDir::new("constraint-provenance-verify-descs")?;
    write_valid_constraint_provenance_fixture(&dir)?;

    let missing_err = super::check_constraint_provenance_with(
        &dir.path,
        &SAMPLE_VERIFY_DESCRIPTORS[..1],
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected missing verify descriptor failure")?;
    assert!(
        missing_err.contains("missing `VERIFY_CHECK_DESCRIPTORS`")
            && missing_err.contains("check_beta"),
        "unexpected error: {missing_err}"
    );

    let mut with_stale = SAMPLE_VERIFY_DESCRIPTORS.to_vec();
    with_stale.push(super::VerifyCheckDescriptor {
        name: "check_ghost",
        stratum: crate::domain::WorkStratum::L4Governance,
        rule: "Ghost check.",
        distinction: "None.",
        origin_task: "T-GHOST",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "never",
    });
    let stale_err = super::check_constraint_provenance_with(
        &dir.path,
        &with_stale,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected stale verify descriptor failure")?;
    assert!(
        stale_err.contains("stale `VERIFY_CHECK_DESCRIPTORS`") && stale_err.contains("check_ghost"),
        "unexpected error: {stale_err}"
    );

    let mut empty_field = SAMPLE_VERIFY_DESCRIPTORS.to_vec();
    empty_field[0].revisit_when = "   ";
    let empty_err = super::check_constraint_provenance_with(
        &dir.path,
        &empty_field,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected empty revisit_when failure")?;
    assert!(empty_err.contains("empty `revisit_when`"), "unexpected error: {empty_err}");

    let bad_top = [
        SAMPLE_TOP_DESCRIPTORS[0],
        super::VerifyCheckDescriptor {
            name: "check_unused_top",
            stratum: crate::domain::WorkStratum::L4Governance,
            rule: "Unused top check.",
            distinction: "None.",
            origin_task: "T-0",
            enforcement_owner: "xtask verify (active)",
            revisit_when: "removed",
        },
    ];
    let top_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        &bad_top,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected stale top-level descriptor failure")?;
    assert!(
        top_err.contains("stale `TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS`"),
        "unexpected error: {top_err}"
    );

    Ok(())
}

#[test]
fn constraint_provenance_rejects_missing_stale_and_empty_allowlist_descriptors()
-> Result<(), String> {
    let dir = TempDir::new("constraint-provenance-allowlist-descs")?;
    write_valid_constraint_provenance_fixture(&dir)?;

    let missing_allowlist_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &[],
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected missing allowlist descriptor failure")?;
    assert!(
        missing_allowlist_err.contains("DEMO_ALLOWLIST"),
        "unexpected error: {missing_allowlist_err}"
    );

    let mut stale_allowlists = SAMPLE_ALLOWLIST_DESCRIPTORS.to_vec();
    stale_allowlists.push(super::AllowlistProvenanceDescriptor {
        name: "GHOST_ALLOWLIST",
        source_file: "xtask/src/verify_checks.rs",
        origin_task: "T-GHOST",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "deleted",
    });
    let stale_allowlist_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &stale_allowlists,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected stale allowlist descriptor failure")?;
    assert!(
        stale_allowlist_err.contains("stale `ALLOWLIST_PROVENANCE_DESCRIPTORS`"),
        "unexpected error: {stale_allowlist_err}"
    );

    let empty_prim_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        &[],
    )
    .err()
    .ok_or("expected empty primitive-audit descriptor failure")?;
    assert!(
        empty_prim_err.contains("PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS"),
        "unexpected error: {empty_prim_err}"
    );

    // Duplicate verify descriptor and missing allowlist source_file fail.
    let dup_verify = [SAMPLE_VERIFY_DESCRIPTORS[0], SAMPLE_VERIFY_DESCRIPTORS[0]];
    let dup_err = super::check_constraint_provenance_with(
        &dir.path,
        &dup_verify,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected duplicate verify descriptor failure")?;
    assert!(
        dup_err.contains("duplicate `VERIFY_CHECK_DESCRIPTORS`"),
        "unexpected error: {dup_err}"
    );

    let missing_file_prim = [super::AllowlistProvenanceDescriptor {
        name: "missing-file-exemption",
        source_file: "rules/ast-grep/does-not-exist.yml",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "cargo xtask primitive-audit (active)",
        revisit_when: "rule is deleted",
    }];
    let missing_file_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        &missing_file_prim,
    )
    .err()
    .ok_or("expected missing source_file failure")?;
    assert!(
        missing_file_err.contains("missing `source_file`"),
        "unexpected error: {missing_file_err}"
    );

    Ok(())
}

#[test]
fn constraint_provenance_scans_split_verify_checks_directory_tree() -> Result<(), String> {
    let dir = TempDir::new("constraint-provenance-split-dir")?;
    dir.write("plan.yaml", "tasks:\n  - id: T-EXAMPLE-1\n    status: completed\n")?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "# Preferences\n\n",
            "## 1. Rules\n\n",
            "- **Active rule:** Keep invariants tight.\n",
            "    - `origin_task`: `T-EXAMPLE-1`.\n",
            "    - `enforcement_owner`: `xtask verify` (`active`).\n",
            "    - `Revisit when:` compiler types subsume the check.\n",
        ),
    )?;
    dir.write(
        "xtask/src/verify_checks/mod.rs",
        concat!(
            "pub(crate) fn run_all(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    check_alpha(repo_root)?;\n",
            "    check_beta(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write("xtask/src/verify_checks/submod.rs", "const SUBMOD_ALLOWLIST: &[&str] = &[];\n")?;
    dir.write("xtask/src/verify_checks/nested/mod.rs", "const NESTED_ALLOWLIST: &[&str] = &[];\n")?;
    dir.write(
        "xtask/src/main.rs",
        concat!(
            "fn run_verify(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    check_top(repo_root)?;\n",
            "    verify_checks::run_all(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write("xtask/src/primitive_audit.rs", "pub fn run() {}\n")?;
    dir.write("rules/ast-grep/primitive-obsession.yml", "id: demo\n")?;

    let valid_allowlists = [
        super::AllowlistProvenanceDescriptor {
            name: "SUBMOD_ALLOWLIST",
            source_file: "xtask/src/verify_checks/submod.rs",
            origin_task: "T-EXAMPLE-1",
            enforcement_owner: "xtask verify (active)",
            revisit_when: "submod debt reaches zero",
        },
        super::AllowlistProvenanceDescriptor {
            name: "NESTED_ALLOWLIST",
            source_file: "xtask/src/verify_checks/nested/mod.rs",
            origin_task: "T-EXAMPLE-2",
            enforcement_owner: "xtask verify (active)",
            revisit_when: "nested debt reaches zero",
        },
    ];
    assert_eq!(
        super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            &valid_allowlists,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    // Omitting a nested submodule allowlist must fail loudly.
    let missing_nested_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &valid_allowlists[..1],
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected missing nested submodule allowlist failure")?;
    assert!(
        missing_nested_err.contains("NESTED_ALLOWLIST")
            && missing_nested_err.contains("xtask/src/verify_checks/nested/mod.rs"),
        "unexpected error: {missing_nested_err}"
    );

    // Pointing `source_file` at mod.rs instead of the declaring submodule must fail.
    let mut wrong_source_file = valid_allowlists;
    wrong_source_file[0].source_file = "xtask/src/verify_checks/mod.rs";
    let wrong_file_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &wrong_source_file,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected wrong source_file failure")?;
    assert!(
        wrong_file_err.contains("SUBMOD_ALLOWLIST")
            && wrong_file_err.contains("xtask/src/verify_checks/submod.rs"),
        "unexpected error: {wrong_file_err}"
    );

    Ok(())
}

#[test]
fn repository_constraint_provenance_passes_end_to_end() -> Result<(), String> {
    let repo_root = crate::resolve_repo_root()?;
    super::check_constraint_provenance(&repo_root)
}

#[test]
fn allowlist_revisit_when_rejects_completed_task_ids_and_accepts_pending_or_non_boundary_tokens()
-> Result<(), String> {
    let dir = TempDir::new("allowlist-revisit-completed")?;
    write_valid_constraint_provenance_fixture(&dir)?;
    dir.write(
        "plan.yaml",
        concat!(
            "tasks:\n",
            "  - id: T-DONE-1\n",
            "    status: completed\n",
            "  - id: T-LIVE-2\n",
            "    status: pending\n",
        ),
    )?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "## 1. Rules\n\n",
            "- **Active rule:** Keep checks tight.\n",
            "    - `origin_task`: `T-DONE-1`.\n",
            "    - `enforcement_owner`: `xtask verify` (`active`).\n",
            "    - `Revisit when:` compiler enforces it.\n",
        ),
    )?;

    // Pending task ID and non-boundary tokens (`NOT-T-DONE-1`, `T-DONE-1_EXTRA`) pass.
    let ok_allow = [AllowlistProvenanceDescriptor {
        revisit_when: "T-LIVE-2 resolves debt (ignoring NOT-T-DONE-1 and T-DONE-1_EXTRA)",
        ..SAMPLE_ALLOWLIST_DESCRIPTORS[0]
    }];
    assert_eq!(
        super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            &ok_allow,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    // Completed task ID cited in `ALLOWLIST_PROVENANCE_DESCRIPTORS::revisit_when` fails closed.
    let stale_allow = [AllowlistProvenanceDescriptor {
        revisit_when: "T-DONE-1 replaces the legacy shim",
        ..SAMPLE_ALLOWLIST_DESCRIPTORS[0]
    }];
    let err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &stale_allow,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected completed revisit_when task ID in allowlist to fail")?;
    assert!(
        err.contains("T-DONE-1") && err.contains("status: completed"),
        "unexpected error: {err}"
    );

    // Completed task ID cited in `PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS::revisit_when` also fails closed.
    let stale_prim = [AllowlistProvenanceDescriptor {
        revisit_when: "wait until T-DONE-1 completes",
        ..SAMPLE_PRIMITIVE_DESCRIPTORS[0]
    }];
    let prim_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &ok_allow,
        &stale_prim,
    )
    .err()
    .ok_or("expected completed revisit_when task ID in primitive exemption to fail")?;
    assert!(
        prim_err.contains("T-DONE-1") && prim_err.contains("status: completed"),
        "unexpected error: {prim_err}"
    );

    Ok(())
}

/// `T-BUG-REVISIT-CHECK-MISSES-ARCHIVED-TASKS`: an entry that waits for a
/// completed task is refused only until that task moves into the archive.
#[test]
fn allowlist_revisit_when_accepts_a_completed_task_once_it_is_archived() -> Result<(), String> {
    let dir = TempDir::new("allowlist-revisit-archived")?;
    write_valid_constraint_provenance_fixture(&dir)?;
    let waiting = [AllowlistProvenanceDescriptor {
        revisit_when: "T-DONE-1 replaces the legacy shim",
        ..SAMPLE_ALLOWLIST_DESCRIPTORS[0]
    }];
    let check = || {
        super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            &waiting,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
    };
    let done = "- id: T-DONE-1\n  status: completed\n";
    let open = "- id: T-EXAMPLE-2\n  status: pending\n";

    // The completed task is still in the plan: the entry is refused.
    dir.write("plan.yaml", &format!("tasks:\n{done}{open}"))?;
    let refusal = check().err().ok_or("expected the completed task to be refused")?;
    assert!(refusal.contains("cites completed task `T-DONE-1`"), "unexpected error: {refusal}");

    // The same task in the archive: the entry is accepted.
    dir.write("plan.yaml", &format!("tasks:\n{open}"))?;
    dir.write("docs/plan-archive.yaml", &format!("tasks:\n{done}"))?;
    assert_eq!(check(), Ok(()));
    Ok(())
}

#[test]
fn regex_edge_cases_enforce_ascii_bounds_and_delimiters_across_verify_checks() -> Result<(), String>
{
    // Gherkin scenario tags: exact length bounds (32 prefix, 16 digits), ASCII-only digits,
    // and boundary checks.
    let max_prefix = "A".repeat(32);
    let over_prefix = "A".repeat(33);
    let max_digits = "9".repeat(16);
    let over_digits = "9".repeat(17);
    let max_tag = format!("@{max_prefix}-{max_digits}");
    assert_eq!(extract_scenario_tags(&format!("@@{max_prefix}-{max_digits}")), vec![max_tag]);
    assert_eq!(extract_scenario_tags(&format!("@{over_prefix}-01")), Vec::<String>::new());
    assert_eq!(extract_scenario_tags(&format!("@PETRI-{over_digits}")), Vec::<String>::new());
    // Arabic-Indic digits must not satisfy ASCII `[0-9]` tag bounds.
    assert_eq!(extract_scenario_tags("@PETRI-\u{0661}\u{0662}"), Vec::<String>::new());
    assert_eq!(extract_scenario_tags("@PETRI-01@CTX-02"), vec!["@PETRI-01".to_owned()]);

    // Gherkin leakage: ASCII identifier boundary behavior.
    assert_eq!(find_gherkin_implementation_leakage_in_step("v1FakeRunner _FakeRunner"), None);
    assert!(
        find_gherkin_implementation_leakage_in_step("123FakeRunner")
            .is_some_and(|msg| msg.contains("FakeRunner"))
    );

    // Glossary: empty backticks before a valid token and empty doc comment lines.
    assert_eq!(extract_rust_doc_comment_line("///"), Some(""));
    assert_eq!(extract_rust_doc_comment_line("  //!"), Some(""));
    let glossary_md = "| Term | Role | Scope | Def | Forbidden Synonyms |\n| :--- | :---: | ---: | --- | --- |\n| `EventLog` | Noun | `core` | History. | `` `ledger` `` |\n";
    let parsed_glossary = parse_glossary_forbidden_synonyms(glossary_md)?;
    assert!(parsed_glossary.get(&GlossaryScope::Core).is_some_and(|m| m.contains_key("ledger")));

    // Workflows: SemVer prerelease hyphenated digits, path-prefix traversal rejections,
    // ASCII-only digits, and `-latest` delimiter boundaries.
    for ok_ref in ["v1.2.3-0-1", "v1.2.3-rc.0+build-1", ".../v1.0.0"] {
        let yaml = format!(
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@{ok_ref}\n"
        );
        assert_eq!(super::find_workflow_pinning_violation(&yaml), None, "expected ok: {ok_ref}");
    }
    for bad_ref in ["./v1.0.0", "../v1.0.0", "/v1.0.0", "v1.2.3+-", "v\u{0661}.\u{0662}.\u{0663}"] {
        let yaml = format!(
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@{bad_ref}\n"
        );
        assert!(
            super::find_workflow_pinning_violation(&yaml).is_some(),
            "expected rejection for {bad_ref}"
        );
    }
    assert_eq!(
        super::find_workflow_pinning_violation("jobs:\n  ci:\n    runs-on: ubuntu-latest-custom\n"),
        None
    );
    assert!(
        super::find_workflow_pinning_violation("jobs:\n  ci:\n    runs-on: ubuntu-latest:\n")
            .is_some_and(|m| m.contains("ubuntu-latest"))
    );

    // Provenance: bold title with single `*`, adjacent `planned planned`, and `inactive` boundary.
    let dir = TempDir::new("regex-provenance-edge")?;
    write_valid_constraint_provenance_fixture(&dir)?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "## 1. Rules\n\n",
            "- **Tightest `NonZero*` backing:** Body.\n",
            "    - **origin_task**: `T-1`.\n",
            "    - enforcement_owner: `xtask verify` (`active`, `unplanned`, `planned-work`).\n",
            "    - `Revisit when:` compiler enforces it.\n",
        ),
    )?;
    assert_eq!(
        super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    for bad_owner in ["`xtask` (`inactive`).", "`xtask` (`planned planned (T-1)`)."] {
        dir.write(
            "spec/PREFERENCES.md",
            &format!(
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: {bad_owner}\n    - `Revisit when:` later.\n"
            ),
        )?;
        assert!(
            super::check_constraint_provenance_with(
                &dir.path,
                SAMPLE_VERIFY_DESCRIPTORS,
                SAMPLE_TOP_DESCRIPTORS,
                SAMPLE_ALLOWLIST_DESCRIPTORS,
                SAMPLE_PRIMITIVE_DESCRIPTORS,
            )
            .is_err(),
            "expected provenance failure for `{bad_owner}`"
        );
    }

    // xtask_docs: command boundaries, non-matching prefixes, and multi-planned clauses.
    let docs_dir = TempDir::new("regex-xtask-docs-edge")?;
    docs_dir.write(
        "docs/edge.md",
        concat!(
            "Ignore `mycargo xtask bogus` and `cargo xtask2 bogus`.\n",
            "12. Ordered item with `(cargo xtask check; cargo xtask lint)`.\n",
            "Empty then valid: `cargo xtask future` (planned () and PLANNED (`T-9`)).\n",
        ),
    )?;
    assert_eq!(super::check_xtask_command_doc_parity(&docs_dir.path), Ok(()));

    Ok(())
}

#[test]
fn constraint_provenance_covers_fences_nested_bullets_plan_and_descriptor_errors()
-> Result<(), String> {
    // 1. Missing/malformed plan.yaml errors.
    let plan_err_dir = TempDir::new("prov-plan-err")?;
    assert!(
        check_constraint_provenance_with(
            &plan_err_dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );
    plan_err_dir.write_bytes("plan.yaml", &[0xff])?;
    assert!(
        check_constraint_provenance_with(
            &plan_err_dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );
    for bad_plan in [
        "tasks: [unclosed",
        "- top_list\n",
        "other: []\n",
        "tasks:\n- not_a_map\n",
        "tasks:\n- status: pending\n",
    ] {
        plan_err_dir.write("plan.yaml", bad_plan)?;
        assert!(
            check_constraint_provenance_with(
                &plan_err_dir.path,
                SAMPLE_VERIFY_DESCRIPTORS,
                SAMPLE_TOP_DESCRIPTORS,
                SAMPLE_ALLOWLIST_DESCRIPTORS,
                SAMPLE_PRIMITIVE_DESCRIPTORS,
            )
            .is_err(),
            "expected bad plan.yaml to fail: `{bad_plan}`"
        );
    }

    Ok(())
}

#[test]
fn constraint_provenance_covers_fences_nested_bullets_and_word_boundaries() -> Result<(), String> {
    // Rich preferences markdown: top-level fence before section, `* ` rule, fence inside rule,
    //    unbold title, non-metadata nested bullet, unknown metadata key, multiline continuation
    //    (both non-empty and initially empty), planned/check_* word boundary skips, and non-.rs file.
    let dir = TempDir::new("prov-rich")?;
    write_valid_constraint_provenance_fixture(&dir)?;
    dir.write("xtask/src/README.md", "ignored non-rs file\n")?;
    dir.write(
        "xtask/src/verify_checks.rs",
        concat!(
            "const DEMO_ALLOWLIST: &[&str] = &[];\n",
            "pub(crate) fn run_all(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    (noop)(repo_root);\n",
            "    check_alpha(repo_root)?;\n",
            "    check_beta(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "# Preferences\n\n",
            "```text\n",
            "## Fake heading inside intro fence\n",
            "```\n\n",
            "## 1. Rules\n\n",
            "* Plain unbold rule mentioning unplanned, planned-work, and xcheck_alpha or check_alpha_x\n",
            "\t- tab-indented note without colon\n",
            "    - plain note without colon\n",
            "    - unknown_key: ignored prose\n",
            "    * `origin_task`:\n",
            "      `T-EXAMPLE-1`\n",
            "    - `enforcement_owner`: `xtask verify` (`active`, `xcheck_alpha`, `check_alpha-x`)\n",
            "      continued owner line\n",
            "    - `Revisit when:` compiler enforces it\n",
            "    same-indent prose resets active key\n",
            "    ```text\n",
            "    planned (T-EXAMPLE-1) inside fence is ignored\n",
            "    ```\n",
            "    1. ordered sub-item resets active key\n",
            "    trailing prose at indent 4\n",
        ),
    )?;
    assert_eq!(
        check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    // Also test `planned` at start/end of prose and `check_alpha` at start/end of owner_val.
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "## 1. Rules\n\n",
            "- **Rule:** planned (`T-EXAMPLE-2`) and trailing planned\n",
            "    - `origin_task`: `T-EXAMPLE-1`\n",
            "    - `enforcement_owner`: planned (T-EXAMPLE-2) active check_alpha\n",
            "    - `Revisit when:` later\n",
        ),
    )?;
    assert_eq!(
        check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    Ok(())
}

#[test]
fn constraint_provenance_rejects_invalid_descriptors() -> Result<(), String> {
    let dir = TempDir::new("prov-bad-desc")?;
    write_valid_constraint_provenance_fixture(&dir)?;

    // Descriptor empty/duplicate errors for verify & allowlist descriptors.
    let bad_verify_cases: &[&[VerifyCheckDescriptor]] = &[
        &[
            VerifyCheckDescriptor {
                name: "  ",
                stratum: crate::domain::WorkStratum::L1ConcreteExecutionAndTriage,
                rule: "r",
                distinction: "d",
                origin_task: "T-1",
                enforcement_owner: "x",
                revisit_when: "y",
            },
            SAMPLE_VERIFY_DESCRIPTORS[0],
        ],
        &[VerifyCheckDescriptor { name: "check_alpha", rule: " ", ..SAMPLE_VERIFY_DESCRIPTORS[0] }],
        &[VerifyCheckDescriptor {
            name: "check_alpha",
            distinction: " ",
            ..SAMPLE_VERIFY_DESCRIPTORS[0]
        }],
        &[VerifyCheckDescriptor {
            name: "check_alpha",
            origin_task: " ",
            ..SAMPLE_VERIFY_DESCRIPTORS[0]
        }],
        &[VerifyCheckDescriptor {
            name: "check_alpha",
            enforcement_owner: " ",
            ..SAMPLE_VERIFY_DESCRIPTORS[0]
        }],
    ];
    for case in bad_verify_cases {
        assert!(
            check_constraint_provenance_with(
                &dir.path,
                case,
                SAMPLE_TOP_DESCRIPTORS,
                SAMPLE_ALLOWLIST_DESCRIPTORS,
                SAMPLE_PRIMITIVE_DESCRIPTORS,
            )
            .is_err()
        );
    }

    let bad_allowlist_cases: &[&[AllowlistProvenanceDescriptor]] = &[
        &[AllowlistProvenanceDescriptor {
            name: " ",
            source_file: "xtask/src/verify_checks.rs",
            origin_task: "T-1",
            enforcement_owner: "x",
            revisit_when: "y",
        }],
        &[SAMPLE_ALLOWLIST_DESCRIPTORS[0], SAMPLE_ALLOWLIST_DESCRIPTORS[0]],
        &[AllowlistProvenanceDescriptor {
            name: "DEMO_ALLOWLIST",
            source_file: " ",
            origin_task: "T-1",
            enforcement_owner: "x",
            revisit_when: "y",
        }],
        &[AllowlistProvenanceDescriptor {
            name: "DEMO_ALLOWLIST",
            source_file: "xtask/src/verify_checks.rs",
            origin_task: " ",
            enforcement_owner: "x",
            revisit_when: "y",
        }],
        &[AllowlistProvenanceDescriptor {
            name: "DEMO_ALLOWLIST",
            source_file: "xtask/src/verify_checks.rs",
            origin_task: "T-1",
            enforcement_owner: " ",
            revisit_when: "y",
        }],
        &[AllowlistProvenanceDescriptor {
            name: "DEMO_ALLOWLIST",
            source_file: "xtask/src/verify_checks.rs",
            origin_task: "T-1",
            enforcement_owner: "x",
            revisit_when: " ",
        }],
    ];
    for case in bad_allowlist_cases {
        assert!(
            check_constraint_provenance_with(
                &dir.path,
                SAMPLE_VERIFY_DESCRIPTORS,
                SAMPLE_TOP_DESCRIPTORS,
                case,
                SAMPLE_PRIMITIVE_DESCRIPTORS,
            )
            .is_err()
        );
    }

    Ok(())
}

#[test]
fn constraint_provenance_covers_missing_fns_syntax_and_io_errors() -> Result<(), String> {
    // Missing fn run_all / empty check calls / syntax errors / missing or unreadable files.
    let no_calls = TempDir::new("prov-no-calls")?;
    write_valid_constraint_provenance_fixture(&no_calls)?;
    no_calls.write("xtask/src/verify_checks.rs", "pub fn run_all() {}\n")?;
    assert!(
        check_constraint_provenance_with(
            &no_calls.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );
    no_calls.write("xtask/src/verify_checks.rs", "pub fn other() {}\n")?;
    assert!(
        check_constraint_provenance_with(
            &no_calls.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );
    no_calls.write("xtask/src/verify_checks.rs", "fn broken(\n")?;
    assert!(
        check_constraint_provenance_with(
            &no_calls.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );
    no_calls.write_bytes("xtask/src/verify_checks.rs", &[0xff])?;
    assert!(
        check_constraint_provenance_with(
            &no_calls.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );

    // Missing spec/PREFERENCES.md, invalid main.rs, invalid extra xtask/src file, unreadable xtask/src.
    Ok(())
}

#[test]
fn constraint_provenance_covers_preferences_main_extra_and_locked_io_errors() -> Result<(), String>
{
    let io_dir = TempDir::new("prov-io")?;
    write_valid_constraint_provenance_fixture(&io_dir)?;
    fs::remove_file(io_dir.path.join("spec/PREFERENCES.md")).map_err(|e| e.to_string())?;
    assert!(
        check_constraint_provenance_with(
            &io_dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );

    write_valid_constraint_provenance_fixture(&io_dir)?;
    io_dir.write("xtask/src/main.rs", "fn broken(\n")?;
    assert!(
        check_constraint_provenance_with(
            &io_dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );
    io_dir.write_bytes("xtask/src/main.rs", &[0xff])?;
    assert!(
        check_constraint_provenance_with(
            &io_dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );

    write_valid_constraint_provenance_fixture(&io_dir)?;
    io_dir.write("xtask/src/extra.rs", "fn broken(\n")?;
    assert!(
        check_constraint_provenance_with(
            &io_dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );
    io_dir.write_bytes("xtask/src/extra.rs", &[0xff])?;
    assert!(
        check_constraint_provenance_with(
            &io_dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .is_err()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let locked_dir = TempDir::new("prov-locked")?;
        write_valid_constraint_provenance_fixture(&locked_dir)?;
        let sub = locked_dir.path.join("xtask/src/locked");
        fs::create_dir_all(&sub).map_err(|e| e.to_string())?;
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let res = check_constraint_provenance_with(
            &locked_dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        );
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}
