use super::*;

#[test]
fn extract_scenario_tags_matches_valid_bounded_tags_only() {
    assert_eq!(
        extract_scenario_tags("  @PETRI-01 @CTX-002 // `@APP-08`"),
        vec!["@PETRI-01", "@CTX-002", "@APP-08"]
    );
    assert_eq!(
        extract_scenario_tags("email user@EXAMPLE-01 or @lower-01 or @BAD-"),
        Vec::<String>::new()
    );
    assert_eq!(extract_scenario_tags("@PETRI-01-EXTRA or @PETRI-01A"), Vec::<String>::new());
}

#[test]
fn gherkin_scenario_tag_parity_enforces_strict_bidirectional_binding() -> Result<(), String> {
    let dir = TempDir::new("gherkin-tag-parity")?;
    dir.write(
        "spec/features/demo.feature",
        "Feature: Demo\n  @DEMO-01\n  Scenario: First\n    Given @DEMO-01 context\n",
    )?;
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Scenario `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
    )?;
    assert_eq!(check_gherkin_scenario_tag_parity(&dir.path), Ok(()));

    // Unbound declared tag fails strictly with no allowlist escape hatch.
    dir.write(
        "spec/features/demo.feature",
        "Feature: Demo\n  @DEMO-01\n  Scenario: First\n  @DEMO-02\n  Scenario: Second\n",
    )?;
    assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

    // Binding the tag in tests restores strict parity.
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Scenarios `@DEMO-01` and `@DEMO-02`.\n#[test]\nfn demo() {}\n",
    )?;
    assert_eq!(check_gherkin_scenario_tag_parity(&dir.path), Ok(()));

    // Orphaned test tag missing from `spec/features/` must fail with orphaned-tag error.
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Scenarios `@DEMO-01`, `@DEMO-02`, and `@DEMO-99`.\n#[test]\nfn demo() {}\n",
    )?;
    let orphan_err =
        check_gherkin_scenario_tag_parity(&dir.path).err().ok_or("expected orphaned tag error")?;
    assert!(orphan_err.contains("orphaned Gherkin scenario tag `@DEMO-99`"), "{orphan_err}");

    // Unparseable Rust file containing a `@TAG` must fail closed.
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// `@DEMO-01` dangling doc comment\n",
    )?;
    assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

    // Duplicate tag declaration across feature files must fail.
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Scenarios `@DEMO-01` and `@DEMO-02`.\n#[test]\nfn demo() {}\n",
    )?;
    dir.write("spec/features/dup.feature", "Feature: Dup\n  @DEMO-01\n  Scenario: Copy\n")?;
    assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

    Ok(())
}

#[test]
fn gherkin_scenario_tag_parity_requires_executable_test_binding() -> Result<(), String> {
    let dir = TempDir::new("gherkin-exec-binding")?;
    dir.write(
        "spec/features/demo.feature",
        "Feature: Demo\n  @DEMO-01\n  Scenario: Executable binding required\n",
    )?;

    // Negative fixtures: comments or non-test helpers must NOT satisfy binding.
    for (label, source) in [
        (
            "file-header inner doc comment right above test",
            "//! Covers `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
        ),
        (
            "blank-line-separated comment above test",
            "// Covers `@DEMO-01`.\n\n#[test]\nfn demo_01() {}\n",
        ),
        (
            "doc comment on non-test helper function",
            "/// Bound to `@DEMO-01`.\nfn helper() {}\n#[test]\nfn demo_01() { helper(); }\n",
        ),
        ("empty proptest macro without test fn", "proptest! {\n    // `@DEMO-01`\n}\n"),
    ] {
        dir.write("crates/symbiote-demo/tests/demo_scenarios.rs", source)?;
        let err = check_gherkin_scenario_tag_parity(&dir.path);
        assert!(
            err.as_ref().is_err_and(|m| m.contains("outside executable")),
            "expected non-executable binding rejection for {label}, got: {err:?}"
        );
    }

    // Positive fixtures: doc/line comment directly on #[test], inside #[test] body,
    // and on/inside executable proptest! invocations all satisfy binding.
    for (label, source) in [
        (
            "doc comment directly above #[test]",
            "/// Bound to `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
        ),
        (
            "line comment directly above #[test]",
            "// Bound to `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
        ),
        (
            "tag inside #[test] body",
            "#[test]\nfn demo_01() {\n    // Verifies `@DEMO-01`.\n    assert!(true);\n}\n",
        ),
        (
            "tag above executable proptest! block",
            "/// Bound to `@DEMO-01`.\nproptest! {\n    #[test]\n    fn prop_demo_01(x in 0u8..10) { assert!(x < 10); }\n}\n",
        ),
        (
            "tag inside executable proptest! block",
            "proptest! {\n    /// Bound to `@DEMO-01`.\n    #[test]\n    fn prop_demo_01(x in 0u8..10) { assert!(x < 10); }\n}\n",
        ),
    ] {
        dir.write("crates/symbiote-demo/tests/demo_scenarios.rs", source)?;
        assert_eq!(
            check_gherkin_scenario_tag_parity(&dir.path),
            Ok(()),
            "expected executable binding to pass for {label}"
        );
    }

    Ok(())
}

#[test]
fn gherkin_implementation_leakage_check_extracts_steps_and_rejects_symbols_and_test_doubles()
-> Result<(), String> {
    assert_eq!(extract_gherkin_step_text("    Given an empty EventLog"), Some("an empty EventLog"));
    assert_eq!(
        extract_gherkin_step_text("\tWhen\tadmitting Proposal 1:1"),
        Some("admitting Proposal 1:1")
    );
    assert_eq!(extract_gherkin_step_text("  Then admission succeeds"), Some("admission succeeds"));
    assert_eq!(
        extract_gherkin_step_text("  And EventId 1:1 is stored"),
        Some("EventId 1:1 is stored")
    );
    assert_eq!(
        extract_gherkin_step_text("  But rejected history stays empty"),
        Some("rejected history stays empty")
    );
    assert_eq!(extract_gherkin_step_text("Feature: Deterministic Simulation Testing"), None);
    assert_eq!(extract_gherkin_step_text("  Scenario: Clean scenario"), None);
    assert_eq!(extract_gherkin_step_text("  Givenness is not a step keyword"), None);

    assert_eq!(
        find_gherkin_implementation_leakage_in_step(
            "admission records EventId 1:1 in event_log.jsonl under --resume with deterministic order",
        ),
        None
    );
    assert_eq!(
        find_gherkin_implementation_leakage_in_step(
            "JSON UTF-8 CLI DST HTTP API NDJSON SSE ID PID GID UUID SHA-1 SHA-256 EOF POSIX ENOSPC TCB OK FIFO V1 V2 L1 L2 L3 L4 @BABL-01 format_version",
        ),
        None
    );

    let dir = TempDir::new("gherkin-leakage")?;
    dir.write(
        "spec/features/clean.feature",
        concat!(
            "Feature: Deterministic Simulation Testing\n",
            "  Rule: EventLog admission stays contract-level\n",
            "    @DEMO-01\n",
            "    Scenario: Admit root Proposal\n",
            "      Given an empty EventLog with deterministic ordering\n",
            "      When a producer submits Proposal 1:1 via --resume on event_log.jsonl\n",
            "      Then admission returns a sealed Accepted fact with EventId 1:1\n",
            "      And EventLog contains EventId 1:1\n",
            "      But rejected history stays empty\n",
        ),
    )?;
    assert_eq!(check_gherkin_no_implementation_leakage(&dir.path), Ok(()));

    for (label, bad_step, expected_fragment) in [
        ("rust path in Given", "      Given EventLog::new is empty\n", "::"),
        ("rust path in When", "      When EventLog::admit runs\n", "::"),
        ("rust path in Then", "      Then Refusal::MissingCause is returned\n", "::"),
        ("rust path in And", "      And TickOutcome::Completed finishes\n", "::"),
        ("rust path in But", "      But JobPhase::Cancelled is excluded\n", "::"),
        ("Fake prefix", "      Given a Coordinator over FakeProcessRunner\n", "FakeProcessRunner"),
        ("quoted Fake prefix", "      When `FakeHttpTransport` responds\n", "FakeHttpTransport"),
        ("InMemory prefix", "      Given an InMemoryEventLogStore\n", "InMemoryEventLogStore"),
        ("Scripted prefix", "      Given a ScriptedWorker with two responses\n", "ScriptedWorker"),
        ("Deterministic prefix", "      And DeterministicEnv advances\n", "DeterministicEnv"),
        ("SCREAMING_SNAKE constant", "      Then CAP_PLAN_FORK equals 1\n", "CAP_PLAN_FORK"),
        (
            "SCREAMING_SNAKE capacity constant",
            "      Given tasks exceed PETRI_MAX_TRANSITIONS\n",
            "PETRI_MAX_TRANSITIONS",
        ),
        ("SCREAMING_SNAKE guard constant", "      And WORK_DONE_GUARD fires\n", "WORK_DONE_GUARD"),
        ("serde_json crate", "      When serde_json decodes the payload\n", "serde_json"),
        ("proptest crate", "      Then proptest shrinks the seed\n", "proptest"),
    ] {
        dir.write(
            "spec/features/leak.feature",
            &format!("Feature: Leak\n  @DEMO-02\n  Scenario: Bad\n{bad_step}"),
        )?;
        let err = check_gherkin_no_implementation_leakage(&dir.path)
            .err()
            .ok_or_else(|| format!("expected `{label}` fixture to fail leakage check"))?;
        assert!(
            err.contains("leak.feature:4") && err.contains(expected_fragment),
            "fixture `{label}` produced unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn gherkin_dst_tag_linkage_requires_valid_scenario_tag_and_sim_binding() -> Result<(), String> {
    let dir = TempDir::new("gherkin-dst-linkage")?;

    // 1. Tagless `@DST` scenario (same line, invalid tag, or trailing EOF) must fail.
    for (label, feature) in [
        ("tagless @DST", "Feature: Demo\n  @DST\n  Scenario: Missing ID\n"),
        ("invalid tag alongside @DST", "Feature: Demo\n  @DST @bad-tag\n  Scenario: Bad ID\n"),
        ("trailing @DST at EOF", "Feature: Demo\n  @DST\n"),
    ] {
        dir.write("spec/features/demo.feature", feature)?;
        let err = check_gherkin_scenario_tag_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail @DST validation"))?;
        assert!(
            err.contains("`@DST`-tagged scenario") && err.contains("lacks a valid `@TAG`"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    // 2. `@DST` scenario bound ONLY in a non-sim crate must fail.
    dir.write(
        "spec/features/demo.feature",
        "Feature: Demo\n  @DEMO-01 @DST\n  Scenario: Needs symbiote-sim oracle\n",
    )?;
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Bound to `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
    )?;
    let missing_sim_err = check_gherkin_scenario_tag_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected @DST bound only outside symbiote-sim to fail".to_owned())?;
    assert!(
        missing_sim_err.contains("unbound `@DST` scenario tag `@DEMO-01`")
            && missing_sim_err.contains("crates/symbiote-sim/"),
        "unexpected error: {missing_sim_err}"
    );

    // 3. Non-executable comment in `crates/symbiote-sim/` must NOT satisfy `@DST` binding.
    dir.write(
        "crates/symbiote-sim/tests/integration/sim_scenarios.rs",
        "// Mentions `@DEMO-01` outside any test.\nfn helper() {}\n",
    )?;
    let non_exec_sim_err = check_gherkin_scenario_tag_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected non-executable symbiote-sim mention to fail @DST".to_owned())?;
    assert!(
        non_exec_sim_err.contains("outside executable")
            && non_exec_sim_err.contains("crates/symbiote-sim/"),
        "unexpected error: {non_exec_sim_err}"
    );

    // 4. Executable `#[test]` or `proptest!` in `crates/symbiote-sim/` satisfies `@DST`
    //    for both same-line (`@DEMO-01 @DST`) and stacked multi-line (`@DST\n@DEMO-01`).
    dir.write(
        "spec/features/demo.feature",
        concat!(
            "Feature: Demo\n",
            "  @DEMO-01 @DST\n",
            "  Scenario: Same-line DST tag\n",
            "  @DST\n",
            "  @DEMO-02\n",
            "  Scenario: Stacked multi-line DST tag\n",
            "  @DST-01\n",
            "  Scenario: Distinct tag prefix starting with DST is not @DST\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Bound to `@DST-01`.\n#[test]\nfn dst_prefix_only() {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/tests/integration/sim_scenarios.rs",
        concat!(
            "/// Bound to `@DEMO-01`.\n",
            "#[test]\n",
            "fn sim_demo_01() {}\n",
            "proptest! {\n",
            "    /// Bound to `@DEMO-02`.\n",
            "    #[test]\n",
            "    fn sim_demo_02(x in 0u8..2) { assert!(x < 2); }\n",
            "}\n",
        ),
    )?;
    assert_eq!(check_gherkin_scenario_tag_parity(&dir.path), Ok(()));

    Ok(())
}

#[test]
fn gherkin_scenario_tag_parity_handles_cfg_attr_tests_and_block_comments() -> Result<(), String> {
    let dir = TempDir::new("gherkin-cfg-attr-comments")?;
    dir.write(
        "spec/features/demo.feature",
        concat!(
            "Feature: Demo\n",
            "  @DEMO-01 @DST\n",
            "  Scenario: Bound via cfg_attr test and multi-line block comment\n",
            "  @DEMO-02 @DST\n",
            "  Scenario: Bound via proptest with non-test attr and cfg_attr test\n",
            "  @DEMO-03\n",
            "  Scenario: Inner doc block comment does not attach to following test\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/tests/integration/sim_scenarios.rs",
        concat!(
            "/*! Inner doc comment mentioning `@DEMO-03`.\n",
            "    Must not attach to the following test.\n",
            " */\n",
            "#[test]\n",
            "fn unrelated_test() {}\n",
            "\n",
            "/* Multi-line block comment\n",
            " * binding `@DEMO-01`.\n",
            " */\n",
            "#[cfg_attr(all(), test)]\n",
            "fn cfg_attr_test() {}\n",
            "\n",
            "proptest! {\n",
            "    /// Bound to `@DEMO-02`.\n",
            "    #[allow(dead_code)]\n",
            "    #[cfg_attr(all(), core::prelude::v1::test)]\n",
            "    fn proptest_cfg_attr(x in 0u8..2) { assert!(x < 2); }\n",
            "}\n",
        ),
    )?;

    let err = check_gherkin_scenario_tag_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected `@DEMO-03` in inner doc block comment to fail".to_owned())?;
    assert!(
        err.contains("`@DEMO-03`") && !err.contains("`@DEMO-01`") && !err.contains("`@DEMO-02`"),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn gherkin_checks_cover_stmt_proptest_attrs_non_matching_files_and_io_errors() -> Result<(), String>
{
    assert_eq!(extract_scenario_tags("@DEMO-01 at start"), vec!["@DEMO-01"]);
    assert_eq!(extract_scenario_tags("@DEMO-01_suffix"), Vec::<String>::new());

    // Direct test of extend_upward_preceding_comments for line 1, single-line inner block doc,
    // and stray `*/` without an opening `/*`.
    assert_eq!(super::super::gherkin::extend_upward_preceding_comments(&["#[test]"], 1), 1);
    assert_eq!(
        super::super::gherkin::extend_upward_preceding_comments(&["/*! inner */", "#[test]"], 2),
        2
    );
    assert_eq!(
        super::super::gherkin::extend_upward_preceding_comments(&["stray */", "#[test]"], 2),
        2
    );

    let dir = TempDir::new("gherkin-edges")?;
    dir.write("spec/features/notes.txt", "ignored non-feature file\n")?;
    dir.write(
        "spec/features/demo.feature",
        "Feature: Demo\n  @DEMO-01\n  Scenario: Bound via stmt proptest\n",
    )?;
    dir.write("crates/symbiote-demo/README.md", "ignored non-rs file\n")?;
    dir.write("crates/symbiote-demo/src/plain.rs", "pub fn no_tags_here() {}\n")?;
    dir.write(
        "crates/symbiote-demo/tests/demo.rs",
        concat!(
            "#[doc = \"note\"]\n",
            "#[cfg_attr(feature = \"demo\", bad = ,)]\n",
            "#[allow(dead_code)]\n",
            "fn wrapper() {\n",
            "    /// Bound to `@DEMO-01`.\n",
            "    #[allow(dead_code)]\n",
            "    proptest! {\n",
            "        #[not valid meta !!!]\n",
            "        #(paren_group)\n",
            "        !(bang_group)\n",
            "        # not_bracket\n",
            "        #[test]\n",
            "        fn stmt_prop(x in 0u8..2) { assert!(x < 2); }\n",
            "    }\n",
            "}\n",
        ),
    )?;
    assert_eq!(check_gherkin_scenario_tag_parity(&dir.path), Ok(()));
    assert_eq!(check_gherkin_no_implementation_leakage(&dir.path), Ok(()));

    // Non-directory spec/features or crates triggers collect_files errors.
    let file_features = TempDir::new("gherkin-file-features")?;
    file_features.write("spec/features", "not a dir")?;
    assert!(check_gherkin_scenario_tag_parity(&file_features.path).is_err());
    assert!(check_gherkin_no_implementation_leakage(&file_features.path).is_err());

    let file_crates = TempDir::new("gherkin-file-crates")?;
    file_crates.write("spec/features/demo.feature", "Feature: Demo\n")?;
    file_crates.write("crates", "not a dir")?;
    assert!(check_gherkin_scenario_tag_parity(&file_crates.path).is_err());

    // Invalid UTF-8 feature and Rust files fail closed.
    let bad_feature = TempDir::new("gherkin-utf8-feature")?;
    bad_feature.write_bytes("spec/features/bad.feature", &[0xff])?;
    assert!(check_gherkin_scenario_tag_parity(&bad_feature.path).is_err());
    assert!(check_gherkin_no_implementation_leakage(&bad_feature.path).is_err());

    let bad_rs = TempDir::new("gherkin-utf8-rs")?;
    bad_rs.write("spec/features/demo.feature", "Feature: Demo\n")?;
    bad_rs.write_bytes("crates/symbiote-demo/src/bad.rs", &[0xff])?;
    assert!(check_gherkin_scenario_tag_parity(&bad_rs.path).is_err());

    Ok(())
}
