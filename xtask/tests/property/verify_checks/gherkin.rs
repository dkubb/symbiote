use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use crate::domain::GherkinStepKeyword;

use super::{
    check_gherkin_no_implementation_leakage, check_gherkin_scenario_tag_parity,
    collect_executable_test_line_ranges, extend_upward_preceding_comments,
    extract_gherkin_step_text, extract_scenario_tags, find_gherkin_implementation_leakage_in_step,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-gherkin-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("create_dir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("create_dir_all failed: {err}"))?;
        }
        fs::write(&target, bytes).map_err(|err| format!("write failed: {err}"))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

proptest! {
    #[test]
    fn extract_scenario_tags_enforces_identifier_boundaries(
        prefix in "[A-Z]{2,6}",
        digits in "[0-9]{1,5}",
    ) {
        let tag = format!("@{prefix}-{digits}");
        prop_assert_eq!(extract_scenario_tags(&tag), vec![tag.clone()]);
        prop_assert_eq!(extract_scenario_tags(&format!("// ({tag}) ok")), vec![tag.clone()]);

        // Embedded in email or identifier must be rejected.
        let email = format!("user{tag}");
        let under = format!("_{tag}");
        let tail = format!("{tag}_tail");
        let extra = format!("{tag}-extra");
        let letter = format!("{tag}x");
        prop_assert!(extract_scenario_tags(&email).is_empty());
        prop_assert!(extract_scenario_tags(&under).is_empty());
        prop_assert!(extract_scenario_tags(&tail).is_empty());
        prop_assert!(extract_scenario_tags(&extra).is_empty());
        prop_assert!(extract_scenario_tags(&letter).is_empty());
    }

    #[test]
    fn gherkin_step_extractor_and_leakage_detector_enforce_contract_language(
        kw_idx in 0usize..5,
        sep in prop_oneof![Just(" "), Just("\t")],
        body in "[a-z ]{3,20}",
        bad_prefix in prop_oneof![
            Just("Fake"),
            Just("InMemory"),
            Just("Scripted"),
            Just("Deterministic"),
        ],
        suffix in "[A-Z][a-z]{2,8}",
        const_head in "[A-Z][A-Z0-9]{1,6}",
        const_tail in "[A-Z0-9]{1,6}",
        crate_name in prop_oneof![
            Just("serde_json"),
            Just("serde"),
            Just("yaml_rust2"),
            Just("thiserror"),
            Just("proptest"),
            Just("schemars"),
            Just("clap"),
            Just("ctrlc"),
            Just("verin"),
            Just("vstd"),
            Just("regex_lite"),
        ],
        acronym in prop_oneof![
            Just("JSON"),
            Just("UTF-8"),
            Just("CLI"),
            Just("DST"),
            Just("HTTP"),
            Just("API"),
            Just("NDJSON"),
            Just("SSE"),
            Just("SHA-256"),
            Just("POSIX"),
            Just("ENOSPC"),
            Just("V1"),
            Just("L4"),
        ],
    ) {
        let kw = GherkinStepKeyword::members()[kw_idx].as_str();
        let line = format!("  {kw}{sep}{body}");
        prop_assert_eq!(extract_gherkin_step_text(&line), Some(body.trim_start()));

        // Keyword glued to word or non-step lines return None.
        let glued = format!("{kw}extra text");
        prop_assert_eq!(extract_gherkin_step_text(&glued), None);
        prop_assert_eq!(extract_gherkin_step_text("Scenario: clean"), None);

        // Clean step and ordinary acronyms/tags have no leakage; `::`, test-double prefixes,
        // SCREAMING_SNAKE_CASE constants, and Rust crate names are rejected.
        prop_assert_eq!(find_gherkin_implementation_leakage_in_step(&body), None);
        let with_acronym = format!("valid {acronym} payload for @BABL-01");
        prop_assert_eq!(find_gherkin_implementation_leakage_in_step(&with_acronym), None);
        let with_path = format!("the runtime invokes Foo::{suffix}");
        prop_assert!(find_gherkin_implementation_leakage_in_step(&with_path).is_some());
        let with_double = format!("a {bad_prefix}{suffix} responds");
        prop_assert!(find_gherkin_implementation_leakage_in_step(&with_double).is_some());
        let with_const = format!("limit equals {const_head}_{const_tail}");
        prop_assert!(find_gherkin_implementation_leakage_in_step(&with_const).is_some());
        let with_crate = format!("{crate_name} decodes the fixture");
        prop_assert!(find_gherkin_implementation_leakage_in_step(&with_crate).is_some());
    }

    #[test]
    fn extend_upward_preceding_comments_respects_inner_docs_blank_lines_and_block_comments(
        note in "[a-z]{2,10}",
    ) {
        // Starts at line 1 -> stays 1.
        let one = vec!["#[test]"];
        prop_assert_eq!(extend_upward_preceding_comments(&one, 1), 1);

        // Extends over `//` and multi-line `/* ... */`, stops at blank line.
        let l1 = format!("/* {note}");
        let l2 = format!("   {note} */");
        let l3 = format!("// {note}");
        let lines = vec!["", l1.as_str(), l2.as_str(), l3.as_str(), "#[test]"];
        prop_assert_eq!(extend_upward_preceding_comments(&lines, 5), 2);

        // Stops at `//!` inner line doc.
        let inner_line = vec!["//! module doc", l3.as_str(), "#[test]"];
        prop_assert_eq!(extend_upward_preceding_comments(&inner_line, 3), 2);

        // Stops at `/*! ... */` single-line and multi-line inner block docs.
        let inner_single = vec!["/*! inner */", "#[test]"];
        prop_assert_eq!(extend_upward_preceding_comments(&inner_single, 2), 2);
        let inner_multi = vec!["/*! inner", "line 2 */", "#[test]"];
        prop_assert_eq!(extend_upward_preceding_comments(&inner_multi, 3), 3);

        // Orphan closing `*/` without matching `/*` stops safely.
        let orphan_close = vec!["code()", "orphan */", "#[test]"];
        prop_assert_eq!(extend_upward_preceding_comments(&orphan_close, 3), 3);

        // Regular code stops upward scan.
        let code_above = vec!["fn helper() {}", "#[test]"];
        prop_assert_eq!(extend_upward_preceding_comments(&code_above, 2), 2);
    }

    #[test]
    fn executable_test_span_collector_detects_test_attrs_cfg_attr_and_proptest_macros(
        tag in "@[A-Z]{2,5}-[0-9]{1,4}",
    ) {
        let src = format!(
            "#[allow(dead_code)]\n\
             fn non_test() {{}}\n\
             #[doc = \"note\"]\n\
             #[core::prelude::v1::test]\n\
             fn prelude_test() {{ /* {tag} */ }}\n\
             #[cfg_attr(feature = \"x\", test)]\n\
             fn cfg_test() {{}}\n\
             #[cfg_attr(all(), allow(dead_code))]\n\
             fn cfg_non_test() {{}}\n\
             #[cfg_attr(all(), 123)]\n\
             fn cfg_bad_meta() {{}}\n\
             other_macro! {{ #[test] fn ignored() {{}} }}\n\
             proptest! {{ fn no_attr() {{}} }}\n\
             proptest! {{ #[test] const NO_FN: u8 = 1; }}\n\
             #[allow(unused)]\n\
             proptest! {{ #[invalid meta!] #[allow(unused)] +(x) #[test] #(y) ![z] fn prop_item() {{}} }}\n\
             fn container() {{\n\
                 #[allow(unused)]\n\
                 proptest! {{ #[test] fn prop_stmt() {{}} }}\n\
                 other_macro! {{ #[test] fn not_prop_stmt() {{}} }}\n\
             }}\n"
        );
        let ranges = collect_executable_test_line_ranges(&src);
        prop_assert!(ranges.is_ok());
        if let Ok(ranges) = ranges {
            // Expect exactly 4 executable spans: prelude_test, cfg_test, prop_item, prop_stmt.
            prop_assert_eq!(ranges.len(), 4);
        }

        let broken_src = "fn broken( {";
        prop_assert!(collect_executable_test_line_ranges(broken_src).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn check_gherkin_scenario_tag_parity_enforces_bidirectional_and_dst_oracle_invariants(
        prefix in "[A-Z]{2,5}",
        num_a in 1u16..50,
        num_b in 51u16..99,
    ) {
        let tag_a = format!("@{prefix}-{num_a}");
        let tag_b = format!("@{prefix}-{num_b}");
        let dir = PropTempDir::new("parity").map_err(TestCaseError::fail)?;

        // Valid baseline with normal tag + @DST tag bound in crates/symbiote-sim.
        dir.write(
            "spec/features/core.feature",
            format!(
                "Feature: Core\n  {tag_a}\n  Scenario: A\n    Given a valid state\n  @DST\n  {tag_b}\n  Scenario: B\n    When it runs\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write("spec/features/notes.txt", b"@IGNORED-999\n").map_err(TestCaseError::fail)?;
        dir.write(
            "crates/symbiote-core/src/lib.rs",
            format!("// {tag_a}\n#[test]\nfn covers_a() {{}}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write("crates/symbiote-core/README.md", b"@IGNORED-1\n").map_err(TestCaseError::fail)?;
        dir.write("crates/symbiote-core/src/notags.rs", b"pub fn plain() {}\n")
            .map_err(TestCaseError::fail)?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            format!("#[test]\nfn sim_b() {{ /* {tag_b} */ }}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write("apps/symbiote/src/main.rs", b"fn main() {}\n").map_err(TestCaseError::fail)?;

        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_ok());

        // Duplicate tag declaration fails.
        dir.write(
            "spec/features/dup.feature",
            format!("Feature: Dup\n  {tag_a}\n  Scenario: Dup\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());
        drop(fs::remove_file(dir.path.join("spec/features/dup.feature")));

        // @DST without scenario tag (both before Scenario and at EOF) fails.
        dir.write("spec/features/bad_dst.feature", b"Feature: Bad\n  @DST\n  Scenario: NoTag\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());
        dir.write("spec/features/bad_dst.feature", b"Feature: Bad\n  @DST\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());
        drop(fs::remove_file(dir.path.join("spec/features/bad_dst.feature")));

        // Orphaned tag referenced in Rust fails.
        dir.write("apps/symbiote/src/main.rs", b"// @ORPHAN-999\n#[test]\nfn orphan() {}\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        // Syntax error in tagged Rust file fails.
        dir.write("apps/symbiote/src/main.rs", format!("// {tag_a}\nfn broken( {{").as_bytes())
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());
        dir.write("apps/symbiote/src/main.rs", b"fn main() {}\n").map_err(TestCaseError::fail)?;

        // Unbound tag (only non-executable references both before and after a test fn vs none).
        dir.write(
            "crates/symbiote-core/src/lib.rs",
            format!("// {tag_a}\n\n#[test]\nfn unrelated() {{}}\n// {tag_a}\npub fn not_a_test() {{}}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());
        dir.write("crates/symbiote-core/src/lib.rs", b"pub fn none() {}\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());
        dir.write(
            "crates/symbiote-core/src/lib.rs",
            format!("#[test]\nfn covers_both() {{ /* {tag_a} {tag_b} */ }}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;

        // @DST bound outside sim, but in sim only non-executable reference -> fails.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            format!("// {tag_b}\npub fn non_exec() {{}}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        // @DST bound outside sim, absent from sim -> fails.
        dir.write("crates/symbiote-sim/src/lib.rs", b"pub fn empty() {}\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        // Unreadable Rust file fails.
        dir.write("crates/symbiote-sim/src/lib.rs", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        // Unreadable feature file fails.
        dir.write("spec/features/core.feature", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        // Non-directory `crates` and `spec/features` trigger collect_files errors.
        dir.write("spec/features/core.feature", b"Feature: Empty\n").map_err(TestCaseError::fail)?;
        drop(fs::remove_dir_all(dir.path.join("crates")));
        dir.write("crates", b"not a dir").map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        drop(fs::remove_dir_all(dir.path.join("spec/features")));
        dir.write("spec/features", b"not a dir").map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());
    }

    #[test]
    fn check_gherkin_no_implementation_leakage_scans_feature_tree(
        has_leak in any::<bool>(),
    ) {
        let dir = PropTempDir::new("leak").map_err(TestCaseError::fail)?;
        dir.write("spec/features/ignored.txt", b"Given FakeClock::new\n")
            .map_err(TestCaseError::fail)?;
        let content = if has_leak {
            "Feature: Leak\n  Scenario: Bad\n    Given a FakeClock ticks\n"
        } else {
            "Feature: Clean\n  Scenario: Good\n    Given a running session\n"
        };
        dir.write("spec/features/sample.feature", content.as_bytes())
            .map_err(TestCaseError::fail)?;
        let res = check_gherkin_no_implementation_leakage(&dir.path);
        prop_assert_eq!(res.is_ok(), !has_leak);

        // Unreadable feature file fails closed.
        dir.write("spec/features/sample.feature", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_no_implementation_leakage(&dir.path).is_err());

        // Non-directory `spec/features` fails collect_files cleanly.
        drop(fs::remove_dir_all(dir.path.join("spec/features")));
        dir.write("spec/features", b"not a dir").map_err(TestCaseError::fail)?;
        prop_assert!(check_gherkin_no_implementation_leakage(&dir.path).is_err());
    }
}
