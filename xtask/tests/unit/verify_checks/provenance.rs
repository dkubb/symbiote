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
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "compiler enforces alpha",
    },
    super::VerifyCheckDescriptor {
        name: "check_beta",
        origin_task: "T-EXAMPLE-2",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "compiler enforces beta",
    },
];

const SAMPLE_TOP_DESCRIPTORS: &[super::VerifyCheckDescriptor] = &[super::VerifyCheckDescriptor {
    name: "check_top",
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
