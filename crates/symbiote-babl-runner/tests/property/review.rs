use core::fmt::Write as _;
use core::num::NonZeroU8;
use core::str::FromStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_adapter_cli::{
    CommandArgs, ExitCode, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput,
};
use symbiote_babl::{
    AffectedCrates, ClaimStatus, FormatVersion, GitOid, LinkedTags, PreventionLayer, RuleId,
    SignalBody, SignalEvent, SignalSource, WorkStratum,
};
use symbiote_event_log::EventCapacity;
use symbiote_kernel::{ArtifactDigest, ArtifactDigestError};
use symbiote_runtime::InMemorySignalLogStore;

use symbiote_babl_runner::review::{
    DEFAULT_PREFERENCES_REL_PATH, DetectorTier, DiffFileChange, DiffFileStatus, ExitSemantics,
    FindingDisposition, GitRangeInspection, GitRefSpec, GitRefSpecShapeError,
    MAX_PACK_MANIFEST_BYTES, MAX_PREFERENCES_BYTES, PACK_MANIFEST_FILE_NAME, PackId,
    PackManifestPath, PackSchemaVersion, PackValidationError, PackVersion, PackVersionShape,
    PackVersionShapeError, PreferencesPath, ReviewIsolation, ReviewMode, ReviewOptions,
    RevisionRange, RevisionRangeError, RubricFileRef, SafeGitRefSpec, SignalLogPath,
    append_signals_jsonl, bounded_signal_summary, build_local_rule_id, derive_affected_crates,
    execute_review_internal, execute_review_with_runner,
    execute_review_with_runner_and_default_preferences, extract_detector_command_stances,
    extract_linked_tags, extract_policy_stances, is_added_panic_shortcut_line,
    is_added_unpinned_manifest_line, is_added_unsafe_code_line, is_added_verus_escape_line,
    load_active_stratum_rubrics, parse_diff_added_lines, parse_diff_name_status,
    parse_pack_manifest, parse_preferences_markdown, parse_preferences_markdown_with,
    read_bounded_utf8_file, read_bounded_utf8_reader, record_review_signals_to_store,
    resolve_pack_paths, run_readonly_git_with_program, slugify_rule_component,
    try_build_observation_event, try_build_tension_event, write_signals_with_io,
};
use symbiote_babl_runner::types::OutputFormat;

static PROP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_prop_dir(label: &str) -> PathBuf {
    let seq = PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("symbiote-prop-review-{label}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

const PROP_PACK_YAML: &str = r#"schema_version: 1
pack_id: prop-foreign-sdlc
version: "2026-12-v1"
authority_order:
  - explicit_owner_intent_and_preferences
  - living_behavioral_specs
hard_constraints:
  - id: no-unsafe
    rule: "Forbid `unsafe` code across all workspace crates."
    detector: rust-hygiene
  - id: no-python
    rule: "Forbid `python` scripts in the repository."
    detector: no-python
  - id: no-self-grading
    rule: "Keep product commits and SDLC commits separate."
    detector: manual-review
  - id: custom-advisory
    rule: "Keep notes clear."
    detector: custom-check
principles:
  preferences_file: spec/PREFERENCES.md
stratified_rubrics:
  L4:
    label: "L4 Governance"
    files:
      - rubrics/l4.md#governance
  L3:
    label: "L3 Architecture and Boundaries"
    files:
      - ./rubrics/l3.md
  L2:
    label: "L2 Contracts and Data Models"
    files:
      - rubrics/l2.md
  L1:
    label: "L1 Concrete Execution and Triage"
    files:
      - rubrics/l1.md
detectors:
  - id: lint-l1
    stratum: L1
    tier: fast
    command: cargo xtask lint
    autofix_command: cargo clippy --fix
    exit_semantics: fail-closed
  - id: verus-l2
    stratum: L2
    tier: pr
    command: cargo xtask verus
    exit_semantics: fail-closed
  - id: verify-l3
    stratum: L3
    tier: publishable-commit
    command: cargo xtask verify
    exit_semantics: fail-closed
  - id: dylint-l4
    stratum: L4
    tier: deep-opt-in
    command: cargo dylint --all && ruff check `dylint`
    exit_semantics: advisory-or-strict
exploration_amplifiers:
  - id: discovery
cross_review:
  mode: read-only
  isolation: revision-pinned-range
  disallowed_actions:
    - edit-files
    - mutate-plan-directly
  reviewers:
    - id: trailing-reviewer
      target_strata: [L1, L2, L3]
      focus:
        - contract-and-glossary-parity
      triage_route: plan.yaml
    - id: sop-reviewer
      target_strata: [L4]
      focus:
        - authority-clarity
"#;

fn write_prop_pack(dir: &Path) -> PathBuf {
    let rubrics_dir = dir.join("rubrics");
    drop(fs::create_dir_all(&rubrics_dir));
    drop(fs::write(
        rubrics_dir.join("l4.md"),
        "# L4\n- Always recommend `dylint`.\n- Always recommend `dylint` again.\n",
    ));
    drop(fs::write(rubrics_dir.join("l3.md"), "# L3\n- Forbid `clap` in CLIs.\n"));
    drop(fs::write(rubrics_dir.join("l2.md"), "# L2\n- Recommend `anyhow`.\n"));
    drop(fs::write(rubrics_dir.join("l1.md"), "# L1\n- Keep tests fast.\n"));
    let manifest_path = dir.join(PACK_MANIFEST_FILE_NAME);
    drop(fs::write(&manifest_path, PROP_PACK_YAML));
    manifest_path
}

const PROP_BASE_OID: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn prop_git_runner_with_base(
    base_oid: &str,
    head_oid: &str,
    name_status: &str,
    patch: &str,
) -> FakeProcessRunner {
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout(format!("{head_oid}\n"));
    runner.push_stdout(format!("{base_oid}\n"));
    runner.push_stdout(name_status.to_owned());
    runner.push_stdout(patch.to_owned());
    runner
}

fn prop_git_runner(oid: &str, name_status: &str, patch: &str) -> FakeProcessRunner {
    prop_git_runner_with_base(PROP_BASE_OID, oid, name_status, patch)
}

fn failing_prop_digester(_bytes: &[u8]) -> Result<ArtifactDigest, ArtifactDigestError> {
    ArtifactDigest::try_new("bad".to_owned())
}

struct PropFailingRead;

impl io::Read for PropFailingRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("prop read err"))
    }
}

fn prop_opts(
    manifest_path: &Path,
    log_path: Option<&Path>,
    prefs_path: Option<&Path>,
    stratum: WorkStratum,
) -> Option<ReviewOptions> {
    Some(ReviewOptions {
        pack: PackManifestPath::try_new(manifest_path.to_string_lossy().into_owned()).ok()?,
        rev: RevisionRange::parse("main..HEAD").ok()?,
        stratum,
        output_log: log_path
            .and_then(|p| SignalLogPath::try_new(p.to_string_lossy().into_owned()).ok()),
        preferences: prefs_path
            .and_then(|p| PreferencesPath::try_new(p.to_string_lossy().into_owned()).ok()),
        format: OutputFormat::Json,
    })
}

proptest! {
    #[test]
    fn domain_and_closed_set_invariants_hold(
        base in "[a-zA-Z0-9][a-zA-Z0-9_/-]{0,12}[a-zA-Z0-9]",
        head in "[a-zA-Z0-9][a-zA-Z0-9_/-]{0,12}[a-zA-Z0-9]",
        id in "[a-z][a-z0-9_-]{0,16}",
        major in 0u16..50,
        minor in 0u16..50,
    ) {
        let rendered = format!("{base}..{head}");
        let parsed = RevisionRange::parse(&rendered);
        prop_assert!(parsed.is_ok());
        if let Ok(range) = parsed {
            prop_assert_eq!(range.base().as_str(), base.as_str());
            prop_assert_eq!(range.head().as_str(), head.as_str());
            prop_assert_eq!(range.to_string(), rendered);
        }
        prop_assert_eq!(RevisionRange::parse("HEAD"), Err(RevisionRangeError::MissingSeparator));
        prop_assert_eq!(RevisionRange::parse("a...b"), Err(RevisionRangeError::TripleDotUnsupported));
        prop_assert_eq!(RevisionRange::parse("-bad..HEAD"), Err(RevisionRangeError::InvalidBase));
        prop_assert_eq!(RevisionRange::parse("main..-bad"), Err(RevisionRangeError::InvalidHead));
        prop_assert_eq!(RevisionRange::parse("main..a..b"), Err(RevisionRangeError::InvalidHead));
        for err in [
            RevisionRangeError::MissingSeparator,
            RevisionRangeError::TripleDotUnsupported,
            RevisionRangeError::InvalidBase,
            RevisionRangeError::InvalidHead,
        ] {
            prop_assert!(!err.to_string().is_empty());
        }

        prop_assert!(PackId::try_new(id).is_ok());
        prop_assert!(PackId::try_new("1bad".to_owned()).is_err());
        let ver = format!("{major}.{minor}.0");
        prop_assert!(PackVersion::try_new(ver).is_ok());
        prop_assert!(PackVersion::try_new("latest".to_owned()).is_err());
        prop_assert!(PackVersion::try_new("-1.0".to_owned()).is_err());
        prop_assert!(PackVersionShapeError.to_string().contains("digit"));
        prop_assert!(<PackVersionShape as verin::Predicate<str>>::check("1.0").is_ok());
        prop_assert!(<PackVersionShape as verin::Predicate<str>>::check("abc").is_err());

        prop_assert_eq!(PackSchemaVersion::V1.as_u8(), 1);
        prop_assert_eq!(PackSchemaVersion::from_str("1"), Ok(PackSchemaVersion::V1));
        prop_assert!(PackSchemaVersion::from_str("0").is_err());
        prop_assert!(PackSchemaVersion::from_str("2").is_err());
        prop_assert!(PackSchemaVersion::from_str("bad").is_err());
        prop_assert_eq!(
            NonZeroU8::new(2).map(|nz| PackSchemaVersion::try_new(nz).is_err()),
            Some(true)
        );

        let git_ref = format!("v{major}.{minor}");
        prop_assert!(GitRefSpec::try_new(git_ref).is_ok());
        prop_assert!(GitRefSpec::try_new("-x".to_owned()).is_err());
        prop_assert!(GitRefSpec::try_new("/x".to_owned()).is_err());
        prop_assert!(GitRefSpec::try_new(".x".to_owned()).is_err());
        prop_assert!(GitRefSpec::try_new("x/".to_owned()).is_err());
        prop_assert!(GitRefSpec::try_new("x.".to_owned()).is_err());
        prop_assert!(GitRefSpec::try_new("a..b".to_owned()).is_err());
        prop_assert!(GitRefSpecShapeError.to_string().contains("Git ref"));
        prop_assert!(<SafeGitRefSpec as verin::Predicate<str>>::check("main").is_ok());
        prop_assert!(<SafeGitRefSpec as verin::Predicate<str>>::check("-x").is_err());

        prop_assert!(PackManifestPath::try_new("p.yaml".to_owned()).is_ok());
        prop_assert!(PackManifestPath::try_new("  ".to_owned()).is_err());
        prop_assert!(SignalLogPath::try_new("s.jsonl".to_owned()).is_ok());
        prop_assert!(SignalLogPath::try_new(String::new()).is_err());
        prop_assert!(PreferencesPath::try_new(DEFAULT_PREFERENCES_REL_PATH.to_owned()).is_ok());
        prop_assert!(PreferencesPath::try_new("\n".to_owned()).is_err());

        for &tier in DetectorTier::members() {
            prop_assert_eq!(DetectorTier::parse(tier.as_str()), Ok(tier));
        }
        prop_assert!(DetectorTier::parse("bad").is_err());
        for &sem in ExitSemantics::members() {
            prop_assert_eq!(ExitSemantics::parse(sem.as_str()), Ok(sem));
        }
        prop_assert!(ExitSemantics::parse("bad").is_err());
        prop_assert_eq!(ReviewMode::parse("read-only"), Ok(ReviewMode::ReadOnly));
        prop_assert!(ReviewMode::parse("rw").is_err());
        prop_assert_eq!(
            ReviewIsolation::parse("revision-pinned-range"),
            Ok(ReviewIsolation::RevisionPinnedRange)
        );
        prop_assert!(ReviewIsolation::parse("live").is_err());
        for &disp in FindingDisposition::members() {
            let status = disp.to_claim_status();
            prop_assert!(SignalSource::CrossReview.allows_status(status));
            prop_assert!(!status.requires_human_ruling());
            prop_assert_eq!(FindingDisposition::parse(disp.as_str()), Ok(disp));
        }
        prop_assert!(FindingDisposition::parse("accepted").is_err());

        for &status in DiffFileStatus::members() {
            prop_assert_eq!(DiffFileStatus::parse(status.as_str()), Ok(status));
            prop_assert_eq!(DiffFileStatus::from_str(status.as_str()), Ok(status));
            prop_assert_eq!(status.to_string(), status.as_str());
            prop_assert_eq!(status.is_deleted(), !status.triggers_no_python_constraint());
        }
        prop_assert!(DiffFileStatus::parse("Z").is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn manifest_parser_enforces_fail_closed_contract(seed in 0u8..4) {
        let parsed = parse_pack_manifest(PROP_PACK_YAML);
        prop_assert!(parsed.is_ok());
        if let Ok(m) = parsed {
            prop_assert_eq!(m.schema_version, PackSchemaVersion::V1);
            prop_assert_eq!(
                m.stratified_rubrics.get(&WorkStratum::L4).map(|r| r.files[0].display_ref()),
                Some("rubrics/l4.md#governance".to_owned())
            );
            prop_assert_eq!(
                m.stratified_rubrics.get(&WorkStratum::L3).map(|r| r.files[0].display_ref()),
                Some("./rubrics/l3.md".to_owned())
            );
        }

        let minimal = concat!(
            "schema_version: 1\n",
            "pack_id: min-pack\n",
            "version: \"1.0.0\"\n",
            "authority_order: [owner]\n",
            "hard_constraints:\n",
            "  - id: hc-1\n",
            "    rule: \"Keep clean.\"\n",
            "    detector: d1\n",
            "stratified_rubrics:\n",
            "  L1:\n",
            "    label: \"L1\"\n",
            "    files: [l1.md]\n",
            "detectors: []\n",
            "cross_review:\n",
            "  mode: read-only\n",
            "  isolation: revision-pinned-range\n",
            "  disallowed_actions: [edit-files]\n",
        );
        prop_assert!(parse_pack_manifest(minimal).is_ok());
        let rf = RubricFileRef { rel_path: "a.md".to_owned(), fragment: None };
        prop_assert_eq!(rf.display_ref(), "a.md");

        let oversized = "a".repeat(MAX_PACK_MANIFEST_BYTES + 1);
        for bad in [
            oversized,
            ":::bad".to_owned(),
            String::new(),
            "---\na: 1\n---\nb: 2\n".to_owned(),
            "- a\n".to_owned(),
            "1: val\n".to_owned(),
            format!("{PROP_PACK_YAML}\nextra_key: 1\n"),
            PROP_PACK_YAML.replace("preferences_file: spec/PREFERENCES.md", "- bad"),
            PROP_PACK_YAML.replace("  - id: discovery", "  key: val"),
            PROP_PACK_YAML.replace("schema_version: 1", "schema_version: 2"),
            PROP_PACK_YAML.replace("schema_version: 1", "schema_version: \"1\""),
            PROP_PACK_YAML.replace("schema_version: 1\n", ""),
            PROP_PACK_YAML.replace("pack_id: prop-foreign-sdlc", "pack_id: BadId"),
            PROP_PACK_YAML.replace("pack_id: prop-foreign-sdlc", "pack_id: 42"),
            PROP_PACK_YAML.replace("pack_id: prop-foreign-sdlc\n", ""),
            PROP_PACK_YAML.replace("version: \"2026-12-v1\"", "version: \"latest\""),
            PROP_PACK_YAML.replace("version: \"2026-12-v1\"\n", ""),
            PROP_PACK_YAML.replace("  - living_behavioral_specs", "  - explicit_owner_intent_and_preferences"),
            PROP_PACK_YAML.replace("  - explicit_owner_intent_and_preferences", "  - 123"),
            PROP_PACK_YAML.replace("  - explicit_owner_intent_and_preferences", "  - \"bad id\""),
            PROP_PACK_YAML.replace("authority_order:\n  - explicit_owner_intent_and_preferences\n  - living_behavioral_specs", "authority_order: []"),
            PROP_PACK_YAML.replace("authority_order:\n  - explicit_owner_intent_and_preferences\n  - living_behavioral_specs", "authority_order: scalar"),
            PROP_PACK_YAML.replace("hard_constraints:", "hard_constraints: []\n#"),
            PROP_PACK_YAML.replace("  - id: no-python", "  - id: no-unsafe"),
            PROP_PACK_YAML.replace("  - id: no-unsafe\n    rule: \"Forbid `unsafe` code across all workspace crates.\"\n    detector: rust-hygiene", "  - scalar"),
            PROP_PACK_YAML.replace("    detector: rust-hygiene\n", ""),
            PROP_PACK_YAML.replace("    rule: \"Forbid `unsafe` code across all workspace crates.\"\n", ""),
            PROP_PACK_YAML.replace("stratified_rubrics:", "stratified_rubrics: scalar\n#"),
            PROP_PACK_YAML.replace("stratified_rubrics:", "stratified_rubrics: {}\n#"),
            PROP_PACK_YAML.replace("  L4:", "  L5:"),
            PROP_PACK_YAML.replace("  L4:\n    label: \"L4 Governance\"\n    files:\n      - rubrics/l4.md#governance", "  4: bad"),
            PROP_PACK_YAML.replace("  L4:\n    label: \"L4 Governance\"\n    files:\n      - rubrics/l4.md#governance", "  L4: scalar"),
            PROP_PACK_YAML.replace("      - rubrics/l4.md#governance", "      - rubrics/l4.md#"),
            PROP_PACK_YAML.replace("      - rubrics/l4.md#governance", "      - 99"),
            PROP_PACK_YAML.replace("    files:\n      - rubrics/l4.md#governance", "    files: []"),
            PROP_PACK_YAML.replace("    label: \"L4 Governance\"", "    label: \"\""),
            PROP_PACK_YAML.replace("    label: \"L4 Governance\"\n", ""),
            PROP_PACK_YAML.replace("rubrics/l1.md", "../escape.md"),
            PROP_PACK_YAML.replace("rubrics/l1.md", "/etc/passwd"),
            PROP_PACK_YAML.replace("rubrics/l1.md", "rubrics\\bad.md"),
            PROP_PACK_YAML.replace("rubrics/l1.md", "\"\""),
            PROP_PACK_YAML.replace("rubrics/l1.md", "\"rubrics/a\\0b.md\""),
            PROP_PACK_YAML.replace("  - id: verus-l2", "  - id: lint-l1"),
            PROP_PACK_YAML.replace("    stratum: L1", "    stratum: L9"),
            PROP_PACK_YAML.replace("    tier: fast", "    tier: bad"),
            PROP_PACK_YAML.replace("    exit_semantics: fail-closed", "    exit_semantics: bad"),
            PROP_PACK_YAML.replace("    autofix_command: cargo clippy --fix", "    autofix_command: 123"),
            PROP_PACK_YAML.replace("    autofix_command: cargo clippy --fix", "    autofix_command: \"\""),
            PROP_PACK_YAML.replace("  - id: lint-l1\n    stratum: L1\n    tier: fast\n    command: cargo xtask lint\n    autofix_command: cargo clippy --fix\n    exit_semantics: fail-closed", "  - scalar"),
            PROP_PACK_YAML.replace("  mode: read-only", "  mode: read-write"),
            PROP_PACK_YAML.replace("  isolation: revision-pinned-range", "  isolation: live"),
            PROP_PACK_YAML.replace("    - edit-files", "    - nothing"),
            PROP_PACK_YAML.replace("    - edit-files", "    - 123"),
            PROP_PACK_YAML.replace("cross_review:", "cross_review: scalar\n#"),
            PROP_PACK_YAML.replace("    - id: sop-reviewer", "    - id: trailing-reviewer"),
            PROP_PACK_YAML.replace("      target_strata: [L4]", "      target_strata: []"),
            PROP_PACK_YAML.replace("      target_strata: [L4]", "      target_strata: [L9]"),
            PROP_PACK_YAML.replace("      target_strata: [L4]", "      target_strata: [4]"),
            PROP_PACK_YAML.replace("        - authority-clarity", "        - 7"),
            PROP_PACK_YAML.replace("      triage_route: plan.yaml", "      triage_route: 99"),
            PROP_PACK_YAML.replace("      triage_route: plan.yaml", "      triage_route: \"\""),
            PROP_PACK_YAML.replace("  reviewers:\n    - id: trailing-reviewer\n      target_strata: [L1, L2, L3]\n      focus:\n        - contract-and-glossary-parity\n      triage_route: plan.yaml\n    - id: sop-reviewer\n      target_strata: [L4]\n      focus:\n        - authority-clarity", "  reviewers: scalar"),
            PROP_PACK_YAML.replace("    - id: sop-reviewer\n      target_strata: [L4]\n      focus:\n        - authority-clarity", "    - scalar"),
        ] {
            prop_assert!(parse_pack_manifest(&bad).is_err());
        }

        let mut too_many_auth = String::from("authority_order:\n");
        for i in 0..17 {
            let _ = writeln!(too_many_auth, "  - auth-{i}");
        }
        prop_assert!(parse_pack_manifest(&PROP_PACK_YAML.replace(
            "authority_order:\n  - explicit_owner_intent_and_preferences\n  - living_behavioral_specs\n",
            &too_many_auth,
        )).is_err());

        let base = concat!(
            "schema_version: 1\n",
            "pack_id: min-pack\n",
            "version: \"1.0.0\"\n",
            "authority_order: [owner]\n",
            "hard_constraints:\n",
            "  - id: hc-1\n",
            "    rule: \"Keep clean.\"\n",
            "    detector: d1\n",
            "stratified_rubrics:\n",
            "  L1:\n",
            "    label: \"L1\"\n",
            "    files: [l1.md]\n",
            "detectors:\n",
            "  - id: det-1\n",
            "    stratum: L1\n",
            "    tier: fast\n",
            "    command: cargo xtask lint\n",
            "    exit_semantics: fail-closed\n",
            "cross_review:\n",
            "  mode: read-only\n",
            "  isolation: revision-pinned-range\n",
            "  disallowed_actions: [edit-files]\n",
            "  reviewers:\n",
            "    - id: rev-1\n",
            "      target_strata: [L1]\n",
            "      focus: [hygiene]\n",
        );
        let mut hc65 = String::from("hard_constraints:\n");
        for i in 0..65 {
            let _ = writeln!(hc65, "  - id: h-{i}\n    rule: \"r\"\n    detector: d");
        }
        let mut files65 = String::from("    files:\n");
        for i in 0..65 {
            let _ = writeln!(files65, "      - f-{i}.md");
        }
        for bad in [
            base.replace("hard_constraints:\n  - id: hc-1\n    rule: \"Keep clean.\"\n    detector: d1\n", ""),
            base.replace("hard_constraints:\n  - id: hc-1\n    rule: \"Keep clean.\"\n    detector: d1\n", "hard_constraints: []\n"),
            base.replace("hard_constraints:\n  - id: hc-1\n    rule: \"Keep clean.\"\n    detector: d1\n", &hc65),
            base.replace("  - id: hc-1\n", "  - id: \"bad id\"\n"),
            base.replace("  - id: hc-1\n", "  - other: 1\n"),
            base.replace("    rule: \"Keep clean.\"\n", "    rule: \"\"\n"),
            base.replace("    detector: d1\n", "    detector: \"bad id\"\n"),
            base.replace("stratified_rubrics:\n  L1:\n    label: \"L1\"\n    files: [l1.md]\n", ""),
            base.replace("stratified_rubrics:\n  L1:\n    label: \"L1\"\n    files: [l1.md]\n", "stratified_rubrics: scalar\n"),
            base.replace("stratified_rubrics:\n  L1:\n    label: \"L1\"\n    files: [l1.md]\n", "stratified_rubrics: {}\n"),
            base.replace("    files: [l1.md]\n", ""),
            base.replace("    files: [l1.md]\n", &files65),
            base.replace("detectors:\n  - id: det-1\n    stratum: L1\n    tier: fast\n    command: cargo xtask lint\n    exit_semantics: fail-closed\n", ""),
            base.replace("  - id: det-1\n", "  - id: \"bad id\"\n"),
            base.replace("  - id: det-1\n", "  - other: 1\n"),
            base.replace("    stratum: L1\n", ""),
            base.replace("    tier: fast\n", ""),
            base.replace("    command: cargo xtask lint\n", ""),
            base.replace("    command: cargo xtask lint\n", "    command: \"\"\n"),
            base.replace("    exit_semantics: fail-closed\n", ""),
            base.replace("cross_review:\n  mode: read-only\n  isolation: revision-pinned-range\n  disallowed_actions: [edit-files]\n  reviewers:\n    - id: rev-1\n      target_strata: [L1]\n      focus: [hygiene]\n", ""),
            base.replace("cross_review:\n  mode: read-only\n  isolation: revision-pinned-range\n  disallowed_actions: [edit-files]\n  reviewers:\n    - id: rev-1\n      target_strata: [L1]\n      focus: [hygiene]\n", "cross_review: scalar\n"),
            base.replace("  mode: read-only\n", ""),
            base.replace("  isolation: revision-pinned-range\n", ""),
            base.replace("  disallowed_actions: [edit-files]\n", ""),
            base.replace("  disallowed_actions: [edit-files]\n", "  disallowed_actions: [\"bad action\"]\n"),
            base.replace("    - id: rev-1\n", "    - id: \"bad id\"\n"),
            base.replace("    - id: rev-1\n", "    - other: 1\n"),
            base.replace("      target_strata: [L1]\n", ""),
            base.replace("      focus: [hygiene]\n", ""),
            base.replace("      focus: [hygiene]\n", "      focus: [\"bad focus\"]\n"),
        ] {
            prop_assert!(parse_pack_manifest(&bad).is_err());
        }

        let mut too_many_detectors = String::new();
        for i in 0..65 {
            let _ = writeln!(
                too_many_detectors,
                "  - id: det-{i}\n    stratum: L1\n    tier: fast\n    command: cargo xtask lint\n    exit_semantics: fail-closed"
            );
        }
        prop_assert!(parse_pack_manifest(&PROP_PACK_YAML.replace(
            "  - id: lint-l1\n    stratum: L1\n    tier: fast\n    command: cargo xtask lint\n    autofix_command: cargo clippy --fix\n    exit_semantics: fail-closed",
            &too_many_detectors,
        )).is_err());

        let mut too_many_reviewers = String::new();
        for i in 0..33 {
            let _ = writeln!(
                too_many_reviewers,
                "    - id: rev-{i}\n      target_strata: [L4]\n      focus:\n        - focus-{i}"
            );
        }
        prop_assert!(parse_pack_manifest(&PROP_PACK_YAML.replace(
            "    - id: sop-reviewer\n      target_strata: [L4]\n      focus:\n        - authority-clarity",
            &too_many_reviewers,
        )).is_err());

        for err in [
            PackValidationError::InvalidYaml("x".to_owned()),
            PackValidationError::MissingField("pack_id"),
            PackValidationError::InvalidField { field: "pack_id", detail: "bad".to_owned() },
            PackValidationError::DuplicateId { kind: "detector", id: "d1".to_owned() },
            PackValidationError::RubricPathEscape { path: "../x".to_owned() },
            PackValidationError::MissingRubricFile { path: "missing.md".to_owned() },
        ] {
            prop_assert!(!err.to_string().is_empty());
        }
        let _ = seed;
    }

    #[test]
    fn selective_loading_review_execution_and_error_paths_hold(seed in 0u8..2) {
        let dir = fresh_prop_dir(&format!("exec-{seed}"));
        let manifest_path = write_prop_pack(&dir);
        let prefs_path = dir.join("PREFERENCES.md");
        let prefs_md = concat!(
            "# Preferences\n\n- **Before heading**\n\n",
            "```md\n- **In backtick fence**\n```\n\n",
            "~~~md\n- **In tilde fence**\n~~~\n\n",
            "## Governance\n\n",
            "- **Native lints (`dylint` retired):** Keep `dylint` retired and forbid `unsafe`.\n",
            "  Additional continuation prose line.\n",
            "  - `stratum`: `L4 Governance`.\n",
            "  - `origin_task`: `T-1`.\n",
            "  - `enforcement_owner`: `prose`.\n",
            "  - `Revisit when:` never.\n\n",
            "## Architecture\n\n",
            "* Plain bullet: always use `clap`.\n",
            "  - `stratum`: `L3 Architecture and Boundaries`.\n",
            "- **No `anyhow`:** Never introduce `anyhow`.\n",
            "  - `stratum`: `L2 Contracts and Data Models`.\n",
            "- **Mixed clause:** Prefer `thiserror` without `unwrap_or_default`.\n",
            "  - `stratum`: `L1 Concrete Execution and Triage`.\n",
        );
        drop(fs::write(&prefs_path, prefs_md));
        prop_assert!(parse_preferences_markdown(prefs_md).is_ok());
        prop_assert!(parse_preferences_markdown("## G\n\n- **No stratum:** body.\n").is_err());
        prop_assert!(parse_preferences_markdown("## G\n\n- **Empty:** body\n  - `stratum`:   \n").is_err());
        prop_assert_eq!(parse_preferences_markdown("# Empty\n\n## Section\n").ok().map(|v| v.len()), Some(0));
        prop_assert!(parse_preferences_markdown_with(prefs_md, |_| build_local_rule_id("bad id")).is_err());

        let log_path = dir.join("signals.jsonl");
        let oid = "0123456789abcdef0123456789abcdef01234567";

        if let Some(opts) = prop_opts(&manifest_path, Some(&log_path), Some(&prefs_path), WorkStratum::L4) {
            let mut r_l4 = prop_git_runner(
                oid,
                "M\0crates/symbiote-babl/src/lib.rs\0A\0skills/symbiote-sdlc/SKILL.md\0A\0tool.py\0M\0apps/symbiote/src/lib.rs\0M\0xtask/src/lib.rs\0",
                concat!(
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n",
                    "--- a/crates/symbiote-babl/src/lib.rs\n",
                    "+++ b/crates/symbiote-babl/src/lib.rs\n",
                    "@@ -0,0 +1,2 @@\n",
                    "+// @REVIEW-03\n",
                    "+unsafe { }\n",
                    "diff --git a/skills/symbiote-sdlc/SKILL.md b/skills/symbiote-sdlc/SKILL.md\n",
                    "diff --git a/tool.py b/tool.py\n",
                    "diff --git a/apps/symbiote/src/lib.rs b/apps/symbiote/src/lib.rs\n",
                    "diff --git a/xtask/src/lib.rs b/xtask/src/lib.rs\n",
                ),
            );
            let res_l4 = execute_review_with_runner(&opts, &mut r_l4);
            prop_assert!(res_l4.is_ok());
            if let Ok(s) = res_l4 {
                prop_assert!(s.count_by_status(ClaimStatus::Observed) >= 2);
                prop_assert!(s.count_by_status(ClaimStatus::Inferred) >= 2);
                prop_assert!(s.count_by_status(ClaimStatus::Contested) >= 1);
            }

            for (stratum, names, patch) in [
                (WorkStratum::L1, "M\0crates/symbiote-babl/src/lib.rs\0", "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n--- a/crates/symbiote-babl/src/lib.rs\n+++ b/crates/symbiote-babl/src/lib.rs\n@@ -0,0 +1 @@\n+x.unwrap()\n"),
                (WorkStratum::L1, "M\0README.md\0", "diff --git a/README.md b/README.md\n"),
                (WorkStratum::L2, "M\0crates/symbiote-babl/src/lib.rs\0", "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n--- a/crates/symbiote-babl/src/lib.rs\n+++ b/crates/symbiote-babl/src/lib.rs\n@@ -0,0 +1 @@\n+admit()\n"),
                (WorkStratum::L2, "M\0crates/symbiote-babl/src/lib.rs\0M\0spec/features/babl.feature\0", "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\ndiff --git a/spec/features/babl.feature b/spec/features/babl.feature\n"),
                (WorkStratum::L2, "M\0crates/symbiote-babl/src/README.md\0M\0README.md\0", "diff --git a/crates/symbiote-babl/src/README.md b/crates/symbiote-babl/src/README.md\ndiff --git a/README.md b/README.md\n"),
                (WorkStratum::L3, "M\0Cargo.toml\0", "diff --git a/Cargo.toml b/Cargo.toml\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -0,0 +1 @@\n+dep = \"*\"\n"),
                (WorkStratum::L3, "M\0Cargo.toml\0M\0docs/architecture.md\0", "diff --git a/Cargo.toml b/Cargo.toml\ndiff --git a/docs/architecture.md b/docs/architecture.md\n"),
                (WorkStratum::L3, "M\0README.md\0", "diff --git a/README.md b/README.md\n"),
                (WorkStratum::L4, "M\0spec/PREFERENCES.md\0", "diff --git a/spec/PREFERENCES.md b/spec/PREFERENCES.md\n"),
                (WorkStratum::L4, "D\0tool.py\0", "diff --git a/tool.py b/tool.py\n--- a/tool.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-x = 1\n"),
                (WorkStratum::L4, "R100\0crates/alpha/src/old.py\0skills/moved.txt\0", "diff --git a/crates/alpha/src/old.py b/skills/moved.txt\nrename from crates/alpha/src/old.py\nrename to skills/moved.txt\n"),
            ] {
                let mut o = opts.clone();
                o.stratum = stratum;
                let mut r = prop_git_runner(oid, names, patch);
                let out = execute_review_with_runner_and_default_preferences(&o, &mut r, None);
                prop_assert!(out.is_ok());
                if let Ok(s) = out {
                    let all_v1_cross = s.signals.iter().all(|e| {
                        e.format_version() == FormatVersion::V1
                            && e.source() == SignalSource::CrossReview
                    });
                    prop_assert!(all_v1_cross);
                }
            }

            for (stratum, names, patch) in [
                (WorkStratum::L4, "M\0crates/a/src/lib.rs\0", "diff --git a/crates/a/src/lib.rs b/crates/a/src/lib.rs\n--- a/crates/a/src/lib.rs\n+++ b/crates/a/src/lib.rs\n@@ -0,0 +1 @@\n+unsafe { }\n"),
                (WorkStratum::L4, "A\0bad.py\0", "diff --git a/bad.py b/bad.py\n"),
                (WorkStratum::L4, "M\0crates/a/src/lib.rs\0M\0skills/a.md\0", "diff --git a/crates/a/src/lib.rs b/crates/a/src/lib.rs\ndiff --git a/skills/a.md b/skills/a.md\n"),
                (WorkStratum::L1, "M\0crates/a/src/lib.rs\0", "diff --git a/crates/a/src/lib.rs b/crates/a/src/lib.rs\n--- a/crates/a/src/lib.rs\n+++ b/crates/a/src/lib.rs\n@@ -0,0 +1 @@\n+x.unwrap()\n"),
                (WorkStratum::L2, "M\0crates/a/src/lib.rs\0", "diff --git a/crates/a/src/lib.rs b/crates/a/src/lib.rs\n--- a/crates/a/src/lib.rs\n+++ b/crates/a/src/lib.rs\n@@ -0,0 +1 @@\n+admit()\n"),
                (WorkStratum::L2, "M\0crates/a/src/lib.rs\0", "diff --git a/crates/a/src/lib.rs b/crates/a/src/lib.rs\n"),
                (WorkStratum::L3, "M\0Cargo.toml\0", "diff --git a/Cargo.toml b/Cargo.toml\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -0,0 +1 @@\n+dep = \"*\"\n"),
                (WorkStratum::L3, "M\0Cargo.toml\0", "diff --git a/Cargo.toml b/Cargo.toml\n"),
                (WorkStratum::L4, "M\0skills/a.md\0", "diff --git a/skills/a.md b/skills/a.md\n"),
            ] {
                let mut o = opts.clone();
                o.stratum = stratum;
                let mut r = prop_git_runner(oid, names, patch);
                prop_assert!(execute_review_internal(&o, &mut r, None, failing_prop_digester).is_err());
            }

            // Default preferences fallback branches
            let mut o_def = opts.clone();
            o_def.preferences = None;
            o_def.output_log = None;
            let mut r_d1 = prop_git_runner(oid, "", "");
            prop_assert!(execute_review_with_runner_and_default_preferences(&o_def, &mut r_d1, Some(&prefs_path)).is_ok());
            let mut r_d2 = prop_git_runner(oid, "", "");
            prop_assert!(execute_review_with_runner_and_default_preferences(&o_def, &mut r_d2, Some(&dir.join("absent.md"))).is_ok());

            let big_prefs = dir.join("big.md");
            drop(fs::write(&big_prefs, "a".repeat(MAX_PREFERENCES_BYTES + 1)));
            let mut r_d3 = prop_git_runner(oid, "", "");
            prop_assert!(execute_review_with_runner_and_default_preferences(&o_def, &mut r_d3, Some(&big_prefs)).is_err());
            if let Some(o_big) = prop_opts(&manifest_path, None, Some(&big_prefs), WorkStratum::L4) {
                let mut r_big = prop_git_runner(oid, "", "");
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_big, &mut r_big, None).is_err());
            }

            // Git failures + crate/tag overflow + bad pack/log
            let mut r_err = FakeProcessRunner::new();
            r_err.push_error(ProcessError::IoFailed("boom".to_owned()));
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_err, None).is_err());
            let mut r_exit = FakeProcessRunner::new();
            r_exit.push_output(ProcessOutput::new(ProcessExit::Exited(ExitCode::new(128)), String::new(), "err".to_owned()));
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_exit, None).is_err());
            let mut r_oid = FakeProcessRunner::new();
            r_oid.push_stdout("not-a-sha\n".to_owned());
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_oid, None).is_err());
            let mut r_s2 = FakeProcessRunner::new();
            r_s2.push_stdout(format!("{oid}\n"));
            r_s2.push_error(ProcessError::IoFailed("s2-base".to_owned()));
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_s2, None).is_err());
            let mut r_bad_base = FakeProcessRunner::new();
            r_bad_base.push_stdout(format!("{oid}\n"));
            r_bad_base.push_stdout("not-a-base-sha\n".to_owned());
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_bad_base, None).is_err());
            let mut r_s3 = FakeProcessRunner::new();
            r_s3.push_stdout(format!("{oid}\n"));
            r_s3.push_stdout(format!("{PROP_BASE_OID}\n"));
            r_s3.push_error(ProcessError::IoFailed("s3".to_owned()));
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_s3, None).is_err());
            let mut r_s4 = FakeProcessRunner::new();
            r_s4.push_stdout(format!("{oid}\n"));
            r_s4.push_stdout(format!("{PROP_BASE_OID}\n"));
            r_s4.push_stdout(String::new());
            r_s4.push_error(ProcessError::IoFailed("s4".to_owned()));
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_s4, None).is_err());

            let mut r_bad_names = prop_git_runner(oid, "M\tnot-nul\n", "");
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_bad_names, None).is_err());
            let mut r_bad_patch = prop_git_runner(oid, "M\0a.rs\0", "diff --git bad\n");
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_bad_patch, None).is_err());
            let mut r_missing_patch = prop_git_runner(oid, "M\0a.rs\0", "");
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_missing_patch, None).is_err());
            let mut r_extra_patch = prop_git_runner(oid, "", "diff --git a/extra.rs b/extra.rs\n");
            prop_assert!(execute_review_with_runner_and_default_preferences(&opts, &mut r_extra_patch, None).is_err());

            let mut over_crates = String::new();
            let mut over_crates_patch = String::new();
            for i in 0..65 {
                let _ = write!(over_crates, "M\0crates/c-{i}/src/lib.rs\0");
                let _ = writeln!(over_crates_patch, "diff --git a/crates/c-{i}/src/lib.rs b/crates/c-{i}/src/lib.rs");
            }
            let mut r_oc = prop_git_runner(oid, &over_crates, &over_crates_patch);
            let crates_res =
                execute_review_with_runner_and_default_preferences(&opts, &mut r_oc, None);
            prop_assert!(crates_res.is_ok());
            if let Ok(crates_summary) = crates_res {
                prop_assert_eq!(crates_summary.affected_crates.len(), 64);
                prop_assert_eq!(crates_summary.omitted_affected_crates, 1);
                prop_assert_eq!(crates_summary.omitted_linked_tags, 0);
            }

            let mut over_tags = String::from(
                "diff --git a/crates/a/src/lib.rs b/crates/a/src/lib.rs\n--- a/crates/a/src/lib.rs\n+++ b/crates/a/src/lib.rs\n@@ -0,0 +1,65 @@\n",
            );
            for i in 0..65 {
                let _ = writeln!(over_tags, "+// @TAG-{i}");
            }
            let mut r_ot = prop_git_runner(oid, "M\0crates/a/src/lib.rs\0", &over_tags);
            let tags_res =
                execute_review_with_runner_and_default_preferences(&opts, &mut r_ot, None);
            prop_assert!(tags_res.is_ok());
            if let Ok(tags_summary) = tags_res {
                prop_assert_eq!(tags_summary.omitted_affected_crates, 0);
                prop_assert_eq!(tags_summary.omitted_linked_tags, 1);
            }

            if let Some(o_dir_log) = prop_opts(&manifest_path, Some(&dir), None, WorkStratum::L4) {
                let mut r_dl = prop_git_runner(oid, "", "");
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_dir_log, &mut r_dl, None).is_err());
            }
            if let Some(o_missing) = prop_opts(&dir.join("missing.yaml"), None, None, WorkStratum::L4) {
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_missing, &mut FakeProcessRunner::new(), None).is_err());
            }
            let bad_yaml = dir.join("bad.yaml");
            drop(fs::write(&bad_yaml, "schema_version: 2\n"));
            if let Some(o_by) = prop_opts(&bad_yaml, None, None, WorkStratum::L4) {
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_by, &mut FakeProcessRunner::new(), None).is_err());
            }

            // Long pack_id + version -> tension second_rule > 128 bytes; huge title -> rationale > 4096 bytes
            let long_dir = fresh_prop_dir(&format!("long-{seed}"));
            let long_m = write_prop_pack(&long_dir);
            let long_yaml = PROP_PACK_YAML
                .replace("pack_id: prop-foreign-sdlc", &format!("pack_id: p{}", "a".repeat(60)))
                .replace("version: \"2026-12-v1\"", &format!("version: \"1.{}\"", "0".repeat(60)));
            drop(fs::write(&long_m, long_yaml));
            if let Some(o_l) = prop_opts(&long_m, None, Some(&prefs_path), WorkStratum::L4) {
                let mut r_l = prop_git_runner(oid, "", "");
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_l, &mut r_l, None).is_err());
            }
            drop(fs::remove_dir_all(&long_dir));

            let huge_prefs = dir.join("huge.md");
            drop(fs::write(
                &huge_prefs,
                format!("## G\n\n- **{} (`dylint` retired):** Keep `dylint` retired.\n  - `stratum`: `L4`.\n", "t".repeat(4100)),
            ));
            if let Some(o_h) = prop_opts(&manifest_path, None, Some(&huge_prefs), WorkStratum::L4) {
                let mut r_h = prop_git_runner(oid, "", "");
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_h, &mut r_h, None).is_err());
            }

            let empty_dir = fresh_prop_dir(&format!("empty-{seed}"));
            if let Some(o_ed) = prop_opts(&empty_dir, None, None, WorkStratum::L4) {
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_ed, &mut FakeProcessRunner::new(), None).is_err());
            }
            drop(fs::remove_dir_all(&empty_dir));
            let mr_dir = fresh_prop_dir(&format!("mr-{seed}"));
            let mr_m = write_prop_pack(&mr_dir);
            drop(fs::remove_file(mr_dir.join("rubrics/l4.md")));
            if let Some(o_mr) = prop_opts(&mr_m, None, None, WorkStratum::L4) {
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_mr, &mut FakeProcessRunner::new(), None).is_err());
            }
            drop(fs::remove_dir_all(&mr_dir));

            // Pack with zero detectors for L1, 1-char detector command, and dedup rule ID
            let nodet_dir = fresh_prop_dir(&format!("nodet-{seed}"));
            let nodet_m = write_prop_pack(&nodet_dir);
            let modified = PROP_PACK_YAML
                .replace("stratum: L1", "stratum: L2")
                .replace("  - id: custom-advisory\n    rule: \"Keep notes clear.\"", "  - id: dylint-l4\n    rule: \"Always recommend `dylint`.\"")
                .replace("command: cargo xtask verus", "command: a");
            drop(fs::write(&nodet_m, modified));
            if let Some(o_nd) = prop_opts(&nodet_m, None, Some(&prefs_path), WorkStratum::L1) {
                let mut r_nd = prop_git_runner(oid, "", "");
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_nd, &mut r_nd, None).is_ok());
            }
            if let Some(o_dd) = prop_opts(&nodet_m, None, Some(&prefs_path), WorkStratum::L4) {
                let mut r_dd = prop_git_runner(oid, "", "");
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_dd, &mut r_dd, None).is_ok());
            }
            if let Some(o_sc) = prop_opts(&nodet_m, None, Some(&prefs_path), WorkStratum::L2) {
                let mut r_sc = prop_git_runner(oid, "", "");
                prop_assert!(execute_review_with_runner_and_default_preferences(&o_sc, &mut r_sc, None).is_ok());
            }
            drop(fs::remove_dir_all(&nodet_dir));
        }

        // Selective loading + missing/symlink/dir checks
        if let Ok(manifest) = parse_pack_manifest(PROP_PACK_YAML) {
            drop(fs::remove_file(dir.join("rubrics/l1.md")));
            prop_assert!(load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L4).is_ok());
            prop_assert!(load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L1).is_err());
            let mut partial = manifest.clone();
            drop(partial.stratified_rubrics.remove(&WorkStratum::L1));
            prop_assert!(load_active_stratum_rubrics(&dir, &partial, WorkStratum::L1).is_err());
            prop_assert!(load_active_stratum_rubrics(&dir.join("missing"), &manifest, WorkStratum::L4).is_err());
            drop(fs::create_dir(dir.join("rubrics/l1.md")));
            prop_assert!(load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L1).is_err());
            #[cfg(unix)]
            {
                let out_dir = fresh_prop_dir(&format!("out-{seed}"));
                let sec = out_dir.join("s.md");
                drop(fs::write(&sec, "sec"));
                drop(fs::remove_file(dir.join("rubrics/l2.md")));
                drop(std::os::unix::fs::symlink(&sec, dir.join("rubrics/l2.md")));
                prop_assert!(load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L2).is_err());
                let ll = dir.join("ll.jsonl");
                drop(std::os::unix::fs::symlink(&sec, &ll));
                prop_assert!(append_signals_jsonl(&ll, &[]).is_err());
                drop(fs::remove_dir_all(&out_dir));
            }
        }
        prop_assert!(resolve_pack_paths(&dir).is_ok());
        prop_assert!(resolve_pack_paths(&manifest_path).is_ok());
        prop_assert!(resolve_pack_paths(Path::new("Cargo.toml")).is_ok());
        prop_assert!(resolve_pack_paths(&dir.join("absent")).is_err());

        // Helper predicates, parsers, and sink error paths
        let unsafe_checks = !is_added_unsafe_code_line("a.txt", "unsafe { }")
            && !is_added_unsafe_code_line("a.rs", "// unsafe { }")
            && !is_added_unsafe_code_line("a.rs", "#![forbid(unsafe_code)]")
            && is_added_unsafe_code_line("a.rs", "unsafe fn f() {}")
            && is_added_unsafe_code_line("a.rs", "unsafe impl Send for X {}")
            && !is_added_unsafe_code_line("a.rs", "fn f() {}");
        prop_assert!(unsafe_checks);

        prop_assert!(!is_added_panic_shortcut_line("a.txt", "x.unwrap()"));
        prop_assert!(!is_added_panic_shortcut_line("a.rs", "// x.unwrap()"));
        prop_assert!(is_added_panic_shortcut_line("a.rs", "x.expect(\"x\")"));
        prop_assert!(is_added_panic_shortcut_line("a.rs", "panic!()"));
        prop_assert!(is_added_panic_shortcut_line("a.rs", "todo!()"));
        prop_assert!(!is_added_panic_shortcut_line("a.rs", "Ok(())"));

        prop_assert!(!is_added_verus_escape_line("a.txt", "admit()"));
        prop_assert!(!is_added_verus_escape_line("a.rs", "// admit()"));
        prop_assert!(is_added_verus_escape_line("a.rs", "assume(true)"));
        prop_assert!(!is_added_verus_escape_line("a.rs", "assert(true)"));

        prop_assert!(!is_added_unpinned_manifest_line("a.rs", "ubuntu-latest"));
        prop_assert!(!is_added_unpinned_manifest_line("ci.yml", "# ubuntu-latest"));
        prop_assert!(is_added_unpinned_manifest_line("ci.yml", "runs-on: ubuntu-latest"));
        prop_assert!(is_added_unpinned_manifest_line("ci.yaml", "img: tool:latest"));
        prop_assert!(!is_added_unpinned_manifest_line("Cargo.toml", "serde = \"1.0\""));

        prop_assert_eq!(slugify_rule_component("---", 10), "rule");
        prop_assert_eq!(slugify_rule_component("alpha-beta-gamma", 6), "alpha");
        prop_assert!(build_local_rule_id("valid").is_ok());
        prop_assert!(build_local_rule_id("bad id").is_err());
        let over64_stance = format!("Use `a` and `bad/tok` and `{}` and `unclosed", "a".repeat(65));
        prop_assert_eq!(extract_policy_stances(&over64_stance).len(), 0);
        prop_assert_eq!(extract_policy_stances("Use `tool2 extra` now.").len(), 1);
        prop_assert_eq!(extract_detector_command_stances("  && a && ruff && ruff").len(), 1);
        prop_assert_eq!(
            parse_diff_name_status("R100\0a\0b\0"),
            DiffFileChange::try_new(DiffFileStatus::Renamed, Some("a".to_owned()), "b".to_owned())
                .map(|c| vec![c])
        );
        prop_assert_eq!(
            parse_diff_added_lines(
                "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+y\n"
            )
            .map(|v| v.len()),
            Ok(1)
        );
        let ignored_changes: Vec<DiffFileChange> = [
            DiffFileChange::try_new(
                DiffFileStatus::Modified,
                None,
                "crates/BAD/src/lib.rs".to_owned(),
            ),
            DiffFileChange::try_new(DiffFileStatus::Modified, None, "README.md".to_owned()),
        ]
        .into_iter()
        .filter_map(Result::ok)
        .collect();
        let bad_crates = derive_affected_crates(&ignored_changes);
        prop_assert!(bad_crates.crates.is_empty());
        prop_assert_eq!(bad_crates.omitted, 0);
        let bad_tags = extract_linked_tags(&[("a.rs".to_owned(), "@bad".to_owned())]);
        prop_assert!(bad_tags.tags.is_empty());
        prop_assert_eq!(bad_tags.omitted, 0);
        let long_sum = format!("a\tb {}", "x".repeat(600));
        prop_assert!(bounded_signal_summary(&long_sum).is_ok());
        prop_assert!(bounded_signal_summary("  ").is_err());
        prop_assert!(read_bounded_utf8_reader(&mut PropFailingRead, 100, "m").is_err());
        let mut bad_utf8: &[u8] = &[0xff, 0xfe];
        prop_assert!(read_bounded_utf8_reader(&mut bad_utf8, 100, "m").is_err());
        prop_assert!(read_bounded_utf8_file(&dir.join("absent"), 100).is_err());
        prop_assert!(
            run_readonly_git_with_program(
                &mut FakeProcessRunner::new(),
                "",
                CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!("x")])
            )
            .is_err()
        );

        if let (Ok(base_oid), Ok(git_oid), Ok(digest), Ok(r1), Ok(r2)) = (
            GitOid::try_new(PROP_BASE_OID),
            GitOid::try_new(oid),
            ArtifactDigest::sha256_from_bytes(b"w"),
            RuleId::try_new("local:a".to_owned()),
            RuleId::try_new("pack:b".to_owned()),
        ) {
            let insp = GitRangeInspection {
                base_commit_oid: base_oid,
                head_commit_oid: git_oid,
                changed_files: Vec::new(),
                added_lines: Vec::new(),
                affected_crates: AffectedCrates::empty(),
                omitted_affected_crates: 0,
                linked_tags: LinkedTags::empty(),
                omitted_linked_tags: 0,
            };
            prop_assert!(try_build_observation_event("", WorkStratum::L1, ClaimStatus::Observed, &insp, PreventionLayer::Evaluation, digest.clone()).is_err());
            prop_assert!(try_build_observation_event("ok", WorkStratum::L1, ClaimStatus::Accepted, &insp, PreventionLayer::Evaluation, digest.clone()).is_err());
            if let Ok(ev) = try_build_observation_event("ok", WorkStratum::L1, ClaimStatus::Observed, &insp, PreventionLayer::Evaluation, digest) {
                for fail_on in [1u8, 2, 3] {
                    let failed = write_signals_with_io(
                        std::slice::from_ref(&ev),
                        "m",
                        &mut |_| {
                            if fail_on == 1 { Err(io::Error::other("write")) } else { Ok(()) }
                        },
                        &mut || {
                            if fail_on == 2 { Err(io::Error::other("flush")) } else { Ok(()) }
                        },
                        &mut || {
                            if fail_on == 3 { Err(io::Error::other("sync")) } else { Ok(()) }
                        },
                    )
                    .is_err();
                    prop_assert!(failed);
                }
                let mut store = InMemorySignalLogStore::new();
                prop_assert_eq!(
                    record_review_signals_to_store(&mut store, std::slice::from_ref(&ev))
                        .map(|ids| ids.len()),
                    Ok(1)
                );
                let mut cap = InMemorySignalLogStore::with_capacity(
                    EventCapacity::const_new::<1>(),
                    EventCapacity::const_new::<1>(),
                );
                prop_assert!(record_review_signals_to_store(&mut cap, &[ev.clone(), ev.clone()]).is_err());
                prop_assert!(append_signals_jsonl(&dir.join("no-dir/log.jsonl"), std::slice::from_ref(&ev)).is_err());
                let locked_p = dir.join("locked-review.jsonl");
                if let Ok(lf) = fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .append(true)
                    .open(&locked_p)
                    && let Ok(held) =
                        symbiote_babl_runner::lock_exclusive_file(lf, "hold prop review lock")
                {
                    prop_assert!(append_signals_jsonl(&locked_p, &[ev]).is_err());
                    drop(held);
                }
            }
            prop_assert!(try_build_tension_event(r1.clone(), r2.clone(), WorkStratum::L4, ClaimStatus::Contested, " ", &insp).is_err());
            prop_assert!(try_build_tension_event(r1.clone(), r1.clone(), WorkStratum::L4, ClaimStatus::Contested, "c", &insp).is_err());
            prop_assert!(try_build_tension_event(r1, r2, WorkStratum::L4, ClaimStatus::Observed, "c", &insp).is_err());
        }

        if let Ok(raw) = fs::read_to_string(&log_path) {
            for line in raw.lines() {
                prop_assert!(serde_json::from_str::<SignalEvent>(line).is_ok());
            }
        }
        let _ = SignalBody::Observation;
        drop(fs::remove_dir_all(&dir));
    }
}

mod record_review_signals_to_store {
    use super::*;
    use symbiote_babl_runner::RunnerError;
    use symbiote_runtime::SignalLogStore as _;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn appends_all_events_in_order_and_fails_closed_at_capacity(count in 1usize..=4) {
            if let (Ok(base_oid), Ok(oid), Ok(digest)) = (
                GitOid::try_new(PROP_BASE_OID),
                GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                ArtifactDigest::sha256_from_bytes(b"prop-rti-review"),
            ) {
                let insp = GitRangeInspection {
                    base_commit_oid: base_oid,
                    head_commit_oid: oid,
                    changed_files: Vec::new(),
                    added_lines: Vec::new(),
                    affected_crates: AffectedCrates::empty(),
                    omitted_affected_crates: 0,
                    linked_tags: LinkedTags::empty(),
                    omitted_linked_tags: 0,
                };
                let signals: Vec<SignalEvent> = (0..count)
                    .filter_map(|i| {
                        try_build_observation_event(
                            &format!("prop review obs {i}"),
                            WorkStratum::L2,
                            ClaimStatus::Observed,
                            &insp,
                            PreventionLayer::Evaluation,
                            digest.clone(),
                        )
                        .ok()
                    })
                    .collect();
                let mut store = InMemorySignalLogStore::new();
                if let Ok(ids) =
                    symbiote_babl_runner::record_review_signals_to_store(&mut store, &signals)
                {
                    prop_assert_eq!(ids.len(), signals.len());
                    prop_assert_eq!(store.signal_log().len(), signals.len());
                    for (idx, id) in ids.iter().enumerate() {
                        prop_assert_eq!(
                            *id.producer(),
                            symbiote_babl_runner::BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID
                        );
                        prop_assert_eq!(*id.seq(), u64::try_from(idx + 1).unwrap_or(0));
                    }
                }
                if signals.len() >= 2 {
                    let mut cap1 = InMemorySignalLogStore::with_capacity(
                        EventCapacity::const_new::<1>(),
                        EventCapacity::const_new::<1>(),
                    );
                    let err =
                        symbiote_babl_runner::record_review_signals_to_store(&mut cap1, &signals);
                    let is_io_err = matches!(
                        err,
                        Err(RunnerError::Io {
                            operation: "append cross-review signal to SignalLogStore",
                            ref detail,
                        }) if !detail.is_empty()
                    );
                    prop_assert!(is_io_err);
                }
            }
        }
    }
}

mod append_signals_jsonl {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;
    use symbiote_babl_runner::RunnerError;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn mixed_batches_and_sync_failures_preserve_exact_committed_line_count(
            ops in prop::collection::vec(0u8..3, 1..6),
            case_id in 0u32..10_000,
        ) {
            let dir = std::env::temp_dir().join(format!(
                "symbiote-prop-review-append-jsonl-{}-{case_id}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));
            drop(fs::create_dir_all(&dir));

            let is_dir_err = matches!(
                symbiote_babl_runner::append_signals_jsonl(&dir, &[]),
                Err(RunnerError::InvalidConfig { field: "output_log", .. })
            );
            prop_assert!(is_dir_err);
            #[cfg(unix)]
            {
                let t = dir.join("sym-target.jsonl");
                drop(fs::write(&t, b""));
                let l = dir.join("sym-link.jsonl");
                if std::os::unix::fs::symlink(&t, &l).is_ok() {
                    let is_link_err = matches!(
                        symbiote_babl_runner::append_signals_jsonl(&l, &[]),
                        Err(RunnerError::InvalidConfig { field: "output_log", .. })
                    );
                    prop_assert!(is_link_err);
                }
            }
            let is_missing_err = matches!(
                symbiote_babl_runner::append_signals_jsonl(&dir.join("missing/log.jsonl"), &[]),
                Err(RunnerError::Io { operation: "open signal log for append", .. })
            );
            prop_assert!(is_missing_err);

            if let (Ok(base_oid), Ok(oid), Ok(digest)) = (
                GitOid::try_new(PROP_BASE_OID),
                GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                ArtifactDigest::sha256_from_bytes(b"prop-review-jsonl"),
            ) {
                let insp = GitRangeInspection {
                    base_commit_oid: base_oid,
                    head_commit_oid: oid,
                    changed_files: Vec::new(),
                    added_lines: Vec::new(),
                    affected_crates: AffectedCrates::empty(),
                    omitted_affected_crates: 0,
                    linked_tags: LinkedTags::empty(),
                    omitted_linked_tags: 0,
                };
                if let (Ok(ev1), Ok(ev2)) = (
                    try_build_observation_event(
                        "prop review 1",
                        WorkStratum::L2,
                        ClaimStatus::Observed,
                        &insp,
                        PreventionLayer::Evaluation,
                        digest.clone(),
                    ),
                    try_build_observation_event(
                        "prop review 2",
                        WorkStratum::L2,
                        ClaimStatus::Observed,
                        &insp,
                        PreventionLayer::Evaluation,
                        digest,
                    ),
                ) {
                    let log_path = dir.join("review.jsonl");
                    let mut committed_lines = 0usize;
                    for op in ops {
                        match op {
                            0 => {
                                prop_assert!(
                                    symbiote_babl_runner::append_signals_jsonl(
                                        &log_path,
                                        std::slice::from_ref(&ev1),
                                    )
                                    .is_ok()
                                );
                                committed_lines += 1;
                            }
                            1 => {
                                let calls = Rc::new(Cell::new(0usize));
                                let calls_ref = Rc::clone(&calls);
                                let res = symbiote_runtime::sync_probe::with_sync(
                                    Rc::new(move |_| {
                                        let n = calls_ref.get();
                                        calls_ref.set(n + 1);
                                        if n == 0 {
                                            Err(io::Error::other("prop review sync err"))
                                        } else {
                                            Ok(())
                                        }
                                    }),
                                    || {
                                        symbiote_babl_runner::append_signals_jsonl(
                                            &log_path,
                                            &[ev1.clone(), ev2.clone()],
                                        )
                                    },
                                );
                                let is_sync_err = matches!(
                                    res,
                                    Err(RunnerError::Io { operation: "sync signal log", .. })
                                );
                                prop_assert!(is_sync_err);
                                prop_assert_eq!(calls.get(), 2);
                            }
                            _ => {
                                let res = symbiote_runtime::sync_probe::with_sync(
                                    Rc::new(|_| Err(io::Error::other("prop review rollback err"))),
                                    || {
                                        symbiote_babl_runner::append_signals_jsonl(
                                            &log_path,
                                            std::slice::from_ref(&ev2),
                                        )
                                    },
                                );
                                let is_rb_err = matches!(
                                    res,
                                    Err(RunnerError::Io {
                                        operation: "rollback signal log",
                                        ref detail,
                                    }) if detail.contains("prop review rollback err")
                                        && detail.contains("rollback to ")
                                );
                                prop_assert!(is_rb_err);
                            }
                        }
                        let text = fs::read_to_string(&log_path).unwrap_or_default();
                        prop_assert_eq!(text.lines().count(), committed_lines);
                    }

                    if let Ok(lf) =
                        fs::OpenOptions::new().create(true).read(true).append(true).open(&log_path)
                        && let Ok(held) =
                            symbiote_babl_runner::lock_exclusive_file(lf, "prop review hold")
                    {
                        let is_lock_err = matches!(
                            symbiote_babl_runner::append_signals_jsonl(&log_path, std::slice::from_ref(&ev1)),
                            Err(RunnerError::SignalLogLocked { .. })
                        );
                        prop_assert!(is_lock_err);
                        drop(held);
                    }

                    // Empty batch leaves any uncommitted torn tail untouched without mutating disk.
                    let mut noop_torn = fs::read(&log_path).unwrap_or_default();
                    noop_torn.extend_from_slice(b"{\"noop_torn\":true");
                    if fs::write(&log_path, &noop_torn).is_ok() {
                        prop_assert!(symbiote_babl_runner::append_signals_jsonl(&log_path, &[]).is_ok());
                        prop_assert_eq!(fs::read(&log_path).ok(), Some(noop_torn));
                    }

                    // Torn trailing line on disk: failing sync fails closed; clean sync truncates before append.
                    let before_torn = fs::read(&log_path).unwrap_or_default();
                    let mut with_torn = before_torn.clone();
                    with_torn.extend_from_slice(b"{\"torn_prop_review\":true");
                    if fs::write(&log_path, &with_torn).is_ok() {
                        let tail_err = symbiote_runtime::sync_probe::with_sync(
                            Rc::new(|_| Err(io::Error::other("prop review tail sync err"))),
                            || {
                                symbiote_babl_runner::append_signals_jsonl(
                                    &log_path,
                                    std::slice::from_ref(&ev1),
                                )
                            },
                        );
                        let is_tail_err = matches!(
                            tail_err,
                            Err(RunnerError::Io { operation: "truncate torn signal log tail", .. })
                        );
                        prop_assert!(is_tail_err);
                    }
                    if fs::write(&log_path, &with_torn).is_ok() {
                        prop_assert!(
                            symbiote_babl_runner::append_signals_jsonl(&log_path, &[ev1]).is_ok()
                        );
                        committed_lines += 1;
                        let after = fs::read_to_string(&log_path).unwrap_or_default();
                        prop_assert_eq!(after.lines().count(), committed_lines);
                        prop_assert!(!after.contains("torn_prop_review"));
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod hunk_remaining {
    mod is_active {
        use proptest::prelude::*;
        use symbiote_babl_runner::review::HunkRemaining;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn active_iff_old_or_new_remaining_is_nonzero(old in 0usize..=4, new in 0usize..=4) {
                let state = HunkRemaining { old_remaining: old, new_remaining: new };
                prop_assert_eq!(state.is_active(), old > 0 || new > 0);
            }
        }
    }

    mod step {
        use proptest::prelude::*;
        use symbiote_babl_runner::review::{HunkBodyLineKind, HunkRemaining, HunkStepOutcome};

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn step_matches_exact_hunk_count_transition_laws(old in 0usize..=3, new in 0usize..=3) {
                let state = HunkRemaining { old_remaining: old, new_remaining: new };
                let expected_add = if new == 0 {
                    HunkStepOutcome::CountUnderflow
                } else {
                    HunkStepOutcome::Consumed {
                        next: HunkRemaining { old_remaining: old, new_remaining: new - 1 },
                        record_added: true,
                    }
                };
                prop_assert_eq!(state.step(HunkBodyLineKind::Added), expected_add);

                let expected_rem = if old == 0 {
                    HunkStepOutcome::CountUnderflow
                } else {
                    HunkStepOutcome::Consumed {
                        next: HunkRemaining { old_remaining: old - 1, new_remaining: new },
                        record_added: false,
                    }
                };
                prop_assert_eq!(state.step(HunkBodyLineKind::Removed), expected_rem);

                let expected_ctx = if old == 0 || new == 0 {
                    HunkStepOutcome::CountUnderflow
                } else {
                    HunkStepOutcome::Consumed {
                        next: HunkRemaining { old_remaining: old - 1, new_remaining: new - 1 },
                        record_added: false,
                    }
                };
                prop_assert_eq!(state.step(HunkBodyLineKind::Context), expected_ctx);

                prop_assert_eq!(
                    state.step(HunkBodyLineKind::NoNewline),
                    HunkStepOutcome::Consumed { next: state, record_added: false }
                );
            }
        }
    }
}

mod diff_file_status {
    use core::str::FromStr;
    use proptest::prelude::*;
    use symbiote_babl_runner::review::DiffFileStatus;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn wire_names_round_trip_and_unknown_rejects(idx in 0usize..9) {
            let status = DiffFileStatus::members()[idx];
            prop_assert_eq!(DiffFileStatus::parse(status.as_str()), Ok(status));
            prop_assert_eq!(DiffFileStatus::from_str(status.as_str()), Ok(status));
            prop_assert_eq!(status.to_string(), status.as_str());
            prop_assert!(DiffFileStatus::parse("Z").is_err());
        }
    }

    mod has_source_path {
        use proptest::prelude::*;
        use symbiote_babl_runner::review::DiffFileStatus;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn true_iff_renamed_or_copied(idx in 0usize..9) {
                let status = DiffFileStatus::members()[idx];
                prop_assert_eq!(
                    status.has_source_path(),
                    matches!(status, DiffFileStatus::Renamed | DiffFileStatus::Copied)
                );
            }
        }
    }

    mod source_path_is_affected {
        use proptest::prelude::*;
        use symbiote_babl_runner::review::DiffFileStatus;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn true_iff_renamed(idx in 0usize..9) {
                let status = DiffFileStatus::members()[idx];
                let affected = status.source_path_is_affected();
                prop_assert_eq!(affected, matches!(status, DiffFileStatus::Renamed));
                prop_assert!(!affected || status.has_source_path());
            }
        }
    }

    mod is_deleted {
        use proptest::prelude::*;
        use symbiote_babl_runner::review::DiffFileStatus;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn true_iff_deleted(idx in 0usize..9) {
                let status = DiffFileStatus::members()[idx];
                prop_assert_eq!(status.is_deleted(), matches!(status, DiffFileStatus::Deleted));
            }
        }
    }

    mod triggers_no_python_constraint {
        use proptest::prelude::*;
        use symbiote_babl_runner::review::DiffFileStatus;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn complements_is_deleted(idx in 0usize..9) {
                let status = DiffFileStatus::members()[idx];
                prop_assert_eq!(status.triggers_no_python_constraint(), !status.is_deleted());
            }
        }
    }
}

mod diff_file_change {
    use proptest::prelude::*;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{DiffFileChange, DiffFileStatus};

    mod try_new {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn accepts_valid_pairs_and_rejects_mismatched_or_empty_paths(
                stem in "[a-z0-9_-]{1,10}",
            ) {
                for &status in DiffFileStatus::members() {
                    let dst = format!("{stem}.rs");
                    let src = format!("old_{stem}.rs");
                    if status.has_source_path() {
                        let ok = DiffFileChange::try_new(status, Some(src.clone()), dst.clone());
                        prop_assert!(ok.is_ok());
                        if let Ok(change) = ok {
                            prop_assert_eq!(change.status(), status);
                            prop_assert_eq!(change.path(), dst.as_str());
                            prop_assert_eq!(change.old_path(), Some(src.as_str()));
                        }
                        let err_none = matches!(
                            DiffFileChange::try_new(status, None, dst.clone()),
                            Err(RunnerError::InvalidConfig { field: "rev", .. })
                        );
                        prop_assert!(err_none);
                        let err_empty_src = matches!(
                            DiffFileChange::try_new(status, Some(String::new()), dst.clone()),
                            Err(RunnerError::InvalidConfig { field: "rev", .. })
                        );
                        prop_assert!(err_empty_src);
                    } else {
                        let ok = DiffFileChange::try_new(status, None, dst.clone());
                        prop_assert!(ok.is_ok());
                        if let Ok(change) = ok {
                            prop_assert_eq!(change.status(), status);
                            prop_assert_eq!(change.path(), dst.as_str());
                            prop_assert_eq!(change.old_path(), None);
                        }
                        let err_extra = matches!(
                            DiffFileChange::try_new(status, Some(src.clone()), dst.clone()),
                            Err(RunnerError::InvalidConfig { field: "rev", .. })
                        );
                        prop_assert!(err_extra);
                    }
                    let err_empty_dst = matches!(
                        DiffFileChange::try_new(
                            status,
                            status.has_source_path().then_some(src),
                            String::new(),
                        ),
                        Err(RunnerError::InvalidConfig { field: "rev", .. })
                    );
                    prop_assert!(err_empty_dst);
                }
            }
        }
    }

    mod status {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn returns_exact_status(idx in 0usize..9, stem in "[a-z]{1,6}") {
                let status = DiffFileStatus::members()[idx];
                let old = status.has_source_path().then(|| format!("old_{stem}"));
                let change = DiffFileChange::try_new(status, old, format!("{stem}.rs"));
                prop_assert_eq!(change.map(|c| c.status()), Ok(status));
            }
        }
    }

    mod path {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn returns_destination_path(stem in "[a-z]{1,8}") {
                let dst = format!("{stem}.rs");
                let change = DiffFileChange::try_new(
                    DiffFileStatus::Renamed,
                    Some(format!("old_{stem}.rs")),
                    dst.clone(),
                );
                prop_assert_eq!(change.as_ref().map(DiffFileChange::path), Ok(dst.as_str()));
            }
        }
    }

    mod old_path {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn returns_source_path_iff_two_path_status(idx in 0usize..9, stem in "[a-z]{1,6}") {
                let status = DiffFileStatus::members()[idx];
                let src = format!("old_{stem}.rs");
                let old = status.has_source_path().then(|| src.clone());
                let change = DiffFileChange::try_new(status, old, format!("{stem}.rs"));
                let expected = status.has_source_path().then_some(src.as_str());
                prop_assert_eq!(change.as_ref().map(DiffFileChange::old_path), Ok(expected));
            }
        }
    }

    mod affected_old_path {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn returns_old_path_iff_renamed(idx in 0usize..9, stem in "[a-z]{1,6}") {
                let status = DiffFileStatus::members()[idx];
                let src = format!("old_{stem}.rs");
                let old = status.has_source_path().then(|| src.clone());
                let change = DiffFileChange::try_new(status, old, format!("{stem}.rs"));
                let expected = status.source_path_is_affected().then_some(src.as_str());
                prop_assert_eq!(change.as_ref().map(DiffFileChange::affected_old_path), Ok(expected));
            }
        }
    }

    mod any_affected_path {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn evaluates_destination_always_and_source_only_on_rename(stem in "[a-z]{1,6}") {
                let ren = DiffFileChange::try_new(
                    DiffFileStatus::Renamed,
                    Some(format!("crates/{stem}/src/lib.rs")),
                    format!("docs/{stem}.md"),
                );
                if let Ok(c) = ren {
                    prop_assert!(c.any_affected_path(|p| p.starts_with("docs/")));
                    prop_assert!(c.any_affected_path(|p| p.starts_with("crates/")));
                    prop_assert!(!c.any_affected_path(|p| p.starts_with("skills/")));
                }
                let cp = DiffFileChange::try_new(
                    DiffFileStatus::Copied,
                    Some(format!("crates/{stem}/src/lib.rs")),
                    format!("docs/{stem}.md"),
                );
                if let Ok(c) = cp {
                    prop_assert!(c.any_affected_path(|p| p.starts_with("docs/")));
                    prop_assert!(!c.any_affected_path(|p| p.starts_with("crates/")));
                }
                let del = DiffFileChange::try_new(
                    DiffFileStatus::Deleted,
                    None,
                    format!("crates/{stem}/src/lib.rs"),
                );
                if let Ok(c) = del {
                    prop_assert!(c.any_affected_path(|p| p.starts_with("crates/")));
                    prop_assert!(!c.any_affected_path(|p| p.starts_with("skills/")));
                }
            }
        }
    }
}

mod is_disallowed_python_file_change {
    use proptest::prelude::*;
    use symbiote_babl_runner::review::{
        DiffFileChange, DiffFileStatus, is_disallowed_python_file_change,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn triggers_iff_non_deleted_and_py_destination(stem in "[a-z0-9_-]{1,8}") {
            for &status in DiffFileStatus::members() {
                let old = status.has_source_path().then(|| format!("{stem}.py"));
                if let Ok(c) = DiffFileChange::try_new(status, old.clone(), format!("{stem}.py")) {
                    prop_assert_eq!(
                        is_disallowed_python_file_change(&c),
                        status != DiffFileStatus::Deleted
                    );
                }
                if let Ok(c) = DiffFileChange::try_new(status, old.clone(), format!("{stem}.PY")) {
                    prop_assert_eq!(
                        is_disallowed_python_file_change(&c),
                        status != DiffFileStatus::Deleted
                    );
                }
                if let Ok(c) = DiffFileChange::try_new(status, old, format!("{stem}.txt")) {
                    prop_assert!(!is_disallowed_python_file_change(&c));
                }
            }
        }
    }
}

mod derive_affected_crates {
    use proptest::prelude::*;
    use symbiote_babl::MAX_AFFECTED_CRATES;
    use symbiote_babl_runner::review::{DiffFileChange, DiffFileStatus, derive_affected_crates};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn attributes_deleted_and_both_rename_crates_without_copy_source(
            a in "[a-z]{2,6}",
            b in "[a-z]{2,6}",
        ) {
            let changes: Vec<DiffFileChange> = [
                DiffFileChange::try_new(
                    DiffFileStatus::Deleted,
                    None,
                    format!("crates/del-{a}/src/lib.rs"),
                ),
                DiffFileChange::try_new(
                    DiffFileStatus::Renamed,
                    Some(format!("crates/old-{a}/src/lib.rs")),
                    format!("crates/new-{b}/src/lib.rs"),
                ),
                DiffFileChange::try_new(
                    DiffFileStatus::Renamed,
                    Some("apps/symbiote/src/old.rs".to_owned()),
                    "docs/notes.md".to_owned(),
                ),
                DiffFileChange::try_new(
                    DiffFileStatus::Copied,
                    Some(format!("crates/src-{a}/src/lib.rs")),
                    "xtask/src/cp.rs".to_owned(),
                ),
                DiffFileChange::try_new(
                    DiffFileStatus::Modified,
                    None,
                    "crates/BAD/src/lib.rs".to_owned(),
                ),
                DiffFileChange::try_new(
                    DiffFileStatus::Renamed,
                    Some("docs/old.md".to_owned()),
                    "docs/new.md".to_owned(),
                ),
                DiffFileChange::try_new(DiffFileStatus::Added, None, "README.md".to_owned()),
            ]
            .into_iter()
            .filter_map(Result::ok)
            .collect();
            let derived = derive_affected_crates(&changes);
            prop_assert_eq!(derived.omitted, 0);
            let names: Vec<&str> =
                derived.crates.as_slice().iter().map(symbiote_babl::CrateName::as_str).collect();
            let del_crate = format!("del-{a}");
            let old_crate = format!("old-{a}");
            let new_crate = format!("new-{b}");
            let src_crate = format!("src-{a}");
            prop_assert!(names.contains(&del_crate.as_str()));
            prop_assert!(names.contains(&old_crate.as_str()));
            prop_assert!(names.contains(&new_crate.as_str()));
            prop_assert!(names.contains(&"symbiote"));
            prop_assert!(names.contains(&"xtask"));
            prop_assert!(!names.contains(&src_crate.as_str()));

            let too_many: Vec<DiffFileChange> = (0..65)
                .filter_map(|i| {
                    DiffFileChange::try_new(
                        DiffFileStatus::Modified,
                        None,
                        format!("crates/c-{i}/src/lib.rs"),
                    )
                    .ok()
                })
                .collect();
            let capped = derive_affected_crates(&too_many);
            prop_assert_eq!(capped.crates.len(), MAX_AFFECTED_CRATES);
            prop_assert_eq!(capped.omitted, 1);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn caps_unique_crates_deterministically_and_counts_omissions(count in 0usize..=80) {
            let mut changes: Vec<DiffFileChange> = (0..count)
                .rev()
                .filter_map(|i| {
                    DiffFileChange::try_new(
                        DiffFileStatus::Modified,
                        None,
                        format!("crates/crate-{i:03}/src/lib.rs"),
                    )
                    .ok()
                })
                .collect();
            for extra in ["crates/BAD_NAME/src/lib.rs", "README.md"] {
                if let Ok(ch) = DiffFileChange::try_new(DiffFileStatus::Modified, None, extra.to_owned()) {
                    changes.push(ch);
                }
            }
            if count > 0
                && let Ok(dup) = DiffFileChange::try_new(
                    DiffFileStatus::Modified,
                    None,
                    "crates/crate-000/src/extra.rs".to_owned(),
                )
            {
                changes.push(dup);
            }
            let res = derive_affected_crates(&changes);
            let expected_kept = count.min(MAX_AFFECTED_CRATES);
            let expected_omitted = count.saturating_sub(MAX_AFFECTED_CRATES);
            prop_assert_eq!(res.crates.len(), expected_kept);
            prop_assert_eq!(res.omitted, expected_omitted);
            for (idx, krate) in res.crates.as_slice().iter().enumerate() {
                prop_assert_eq!(krate.as_str(), format!("crate-{idx:03}"));
            }
            let app_and_xtask_changes: Vec<DiffFileChange> = [
                DiffFileChange::try_new(
                    DiffFileStatus::Modified,
                    None,
                    "apps/symbiote/src/lib.rs".to_owned(),
                ),
                DiffFileChange::try_new(
                    DiffFileStatus::Modified,
                    None,
                    "xtask/src/main.rs".to_owned(),
                ),
            ]
            .into_iter()
            .filter_map(Result::ok)
            .collect();
            let app_and_xtask = derive_affected_crates(&app_and_xtask_changes);
            prop_assert_eq!(app_and_xtask.crates.len(), 2);
            prop_assert_eq!(app_and_xtask.omitted, 0);
        }
    }
}

mod parse_diff_name_status {
    use proptest::prelude::*;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{DiffFileChange, DiffFileStatus, parse_diff_name_status};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn round_trips_valid_nul_records_and_rejects_malformed_inputs(
            stem in "[a-z0-9_-]{1,12}",
            score in 0u16..=100,
        ) {
            prop_assert_eq!(parse_diff_name_status(""), Ok(Vec::new()));
            let p1 = format!("crates/{stem}/\u{e9}.rs");
            let p2 = format!("docs/{stem} space.md");
            let raw = format!(
                "A\0{p1}\0M\0{p2}\0M{score:03}\0{p2}\0D\0del_{stem}.rs\0T\0t_{stem}\0U\0u_{stem}\0X\0x_{stem}\0B\0b_{stem}\0R{score:03}\0old_{stem}\0ren_{stem}\0C{score:03}\0cp_old_{stem}\0cp_{stem}\0"
            );
            let parsed = parse_diff_name_status(&raw);
            prop_assert!(parsed.is_ok());
            if let Ok(changes) = parsed {
                let ren_old = format!("old_{stem}");
                let ren = format!("ren_{stem}");
                let cp_old = format!("cp_old_{stem}");
                let cp = format!("cp_{stem}");
                let del = format!("del_{stem}.rs");
                if let (Ok(c_add), Ok(c_mod), Ok(c_del), Ok(c_ren), Ok(c_cp)) = (
                    DiffFileChange::try_new(DiffFileStatus::Added, None, p1),
                    DiffFileChange::try_new(DiffFileStatus::Modified, None, p2),
                    DiffFileChange::try_new(DiffFileStatus::Deleted, None, del),
                    DiffFileChange::try_new(DiffFileStatus::Renamed, Some(ren_old), ren),
                    DiffFileChange::try_new(DiffFileStatus::Copied, Some(cp_old), cp),
                ) {
                    prop_assert!(changes.contains(&c_add));
                    prop_assert!(changes.contains(&c_mod));
                    prop_assert!(changes.contains(&c_del));
                    prop_assert!(changes.contains(&c_ren));
                    prop_assert!(changes.contains(&c_cp));
                }
            }
            for bad in [
                "M\ta.rs\n",
                "M\0a.rs",
                "Z\0a.rs\0",
                "\u{e9}\0a.rs\0",
                "MM\0a.rs\0",
                "A100\0a.rs\0",
                "R\0a\0b\0",
                "Rbad\0a\0b\0",
                "\0a.rs\0",
                "M\0",
                "M\0\0",
                "R100\0",
                "R100\0\0b\0",
                "R100\0a\0",
                "R100\0a\0\0",
            ] {
                let is_rev_err = matches!(
                    parse_diff_name_status(bad),
                    Err(RunnerError::InvalidConfig { field: "rev", .. })
                );
                prop_assert!(is_rev_err);
            }
        }
    }
}

mod parse_diff_patch {
    use proptest::prelude::*;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::parse_diff_patch;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn header_like_added_lines_and_quoted_paths_attribute_accurately(
            stem in "[a-z0-9_-]{1,10}",
            fake_path in "[a-z0-9_-]{1,8}",
        ) {
            let file = format!("crates/{stem}/src/lib.rs");
            let quoted_file = format!("crates/{stem}/src/\u{e9} \"\\\x07\x08\x0c\n\r\t\x0b.rs");
            let space_file = format!("x b/{stem}.rs");
            let patch = format!(
                concat!(
                    "diff --git a/{file} b/{file}\n",
                    "--- a/{file}\n",
                    "+++ b/{file}\n",
                    "@@ -1,2 +1,4 @@ fn item()\n",
                    " ctx\n",
                    "-old\n",
                    "\\ No newline at end of file\n",
                    "+++ b/{fake_path}.md\n",
                    "+diff --git a/{fake_path}.rs b/{fake_path}.rs\n",
                    "+unsafe {{ }}\n",
                    "\\ No newline at end of file\n",
                    "diff --git \"a/crates/{stem}/src/\\303\\251 \\\"\\\\\\a\\b\\f\\n\\r\\t\\v.rs\" \"b/crates/{stem}/src/\\303\\251 \\\"\\\\\\a\\b\\f\\n\\r\\t\\v.rs\"\n",
                    "--- /dev/null\n",
                    "+++ \"b/crates/{stem}/src/\\303\\251 \\\"\\\\\\a\\b\\f\\n\\r\\t\\v.rs\"\t\n",
                    "@@ -0,0 +1 @@\n",
                    "+unsafe {{ }}\n",
                    "diff --git a/{space_file} b/{space_file}\n",
                    "+++ b/{space_file}\t\n",
                    "@@ -1 +1 @@\n",
                    "-1\n",
                    "+2\n",
                    "diff --git a/old {stem}.rs \"b/new \\303\\251_{stem}.rs\"\n",
                    "rename to \"new \\303\\251_{stem}.rs\"\n",
                    "diff --git \"a/old \\303\\251_{stem}.rs\" b/plain_{stem}.rs\n",
                    "copy to plain_{stem}.rs\n",
                    "diff --git a/s_{stem}.rs b/d_{stem}.rs\n",
                    "diff --git a/abcd b/ef\n",
                    "diff --git a/src b/dest\n",
                    "diff --git a/x b/x\n",
                    "diff --git a/x c/{stem} b/dest_c_{stem}\n",
                    "diff --git a/x bx b/dest_bx_{stem}\n",
                    "diff --git a/ b/{stem} b/out_{stem}\n",
                    "similarity index 100%\n",
                    "rename from  b/{stem}\n",
                    "rename to out_{stem}\n",
                    "diff --git a/ b/{stem} b/ b/in_{stem}\n",
                    "rename from  b/{stem}\n",
                    "rename to  b/in_{stem}\n",
                    "diff --git a/src_{stem} b/ b/cp_{stem}\n",
                    "copy from src_{stem}\n",
                    "copy to  b/cp_{stem}\n",
                    "diff --git a/x b/{stem} b/plus_{stem}\n",
                    "--- a/x b/{stem}\n",
                    "+++ b/plus_{stem}\n",
                    "@@ -0,0 +1 @@\n",
                    "+from_ambig\n",
                    "diff --git a/ b/del_{stem}.rs b/ b/del_{stem}.rs\n",
                    "deleted file mode 100644\n",
                    "--- a/ b/del_{stem}.rs\n",
                    "+++ /dev/null\n",
                    "@@ -1 +0,0 @@\n",
                    "-gone\n",
                    "diff --git a/del_{stem}.rs b/del_{stem}.rs\n",
                    "--- a/del_{stem}.rs\n",
                    "+++ /dev/null\n",
                    "@@ -1 +0,0 @@\n",
                    "-gone\n",
                ),
                file = file,
                fake_path = fake_path,
                stem = stem,
                space_file = space_file,
            );
            let parsed = parse_diff_patch(&patch);
            prop_assert!(parsed.is_ok());
            if let Ok(p) = parsed {
                let ren_path = format!("new \u{e9}_{stem}.rs");
                let plain_path = format!("plain_{stem}.rs");
                let dst_path = format!("d_{stem}.rs");
                let dest_c_path = format!("dest_c_{stem}");
                let dest_bx_path = format!("dest_bx_{stem}");
                let out_space_b = format!("out_{stem}");
                let in_space_b = format!(" b/in_{stem}");
                let cp_space_b = format!(" b/cp_{stem}");
                let plus_ambig = format!("plus_{stem}");
                let del_space_b = format!(" b/del_{stem}.rs");
                let del_path = format!("del_{stem}.rs");
                let fake_md = format!("{fake_path}.md");
                prop_assert!(p.seen_files.contains(&file));
                prop_assert!(p.seen_files.contains(&quoted_file));
                prop_assert!(p.seen_files.contains(&space_file));
                prop_assert!(p.seen_files.contains(&ren_path));
                prop_assert!(p.seen_files.contains(&plain_path));
                prop_assert!(p.seen_files.contains(&dst_path));
                prop_assert!(p.seen_files.contains("ef"));
                prop_assert!(p.seen_files.contains("dest"));
                prop_assert!(p.seen_files.contains("x"));
                prop_assert!(p.seen_files.contains(&dest_c_path));
                prop_assert!(p.seen_files.contains(&dest_bx_path));
                prop_assert!(p.seen_files.contains(&out_space_b));
                prop_assert!(p.seen_files.contains(&in_space_b));
                prop_assert!(p.seen_files.contains(&cp_space_b));
                prop_assert!(p.seen_files.contains(&plus_ambig));
                prop_assert!(p.seen_files.contains(&del_space_b));
                prop_assert!(p.seen_files.contains(&del_path));
                prop_assert!(!p.seen_files.contains(&fake_md));
                prop_assert_eq!(
                    p.added_lines,
                    vec![
                        (file.clone(), format!("++ b/{fake_path}.md")),
                        (file.clone(), format!("diff --git a/{fake_path}.rs b/{fake_path}.rs")),
                        (file, "unsafe { }".to_owned()),
                        (quoted_file, "unsafe { }".to_owned()),
                        (space_file, "2".to_owned()),
                        (plus_ambig, "from_ambig".to_owned()),
                    ]
                );
            }

            for bad in [
                "diff --git lib.rs lib.rs\n",
                "diff --git a/only\n",
                "diff --git a/only_long\n",
                "diff --git a/ b/\n",
                "diff --git a/ b/x\n",
                "diff --git a/ b/longname\n",
                "diff --git a/ b/ b/g\n",
                "diff --git a/x b/\n",
                "diff --git a/x b/f b/g\n",
                "diff --git a/x b/f b/g\n+++ /dev/null\n",
                "diff --git a/x b/f b/g\ndiff --git a/ok.rs b/ok.rs\n",
                "diff --git \"a/unterminated\n",
                "diff --git \"a/unterminated\\\n",
                "diff --git \"a/ok\"b/nospace\n",
                "diff --git \"x/wrong\" b/ok\n",
                "diff --git \"a/ok\" x/wrong\n",
                "diff --git a/bad\"quote\n",
                "diff --git x/bad \"b/ok\"\n",
                "diff --git a/ok \"x/wrong\"\n",
                "diff --git a/ok \"b/a\"b\"\n",
                "diff --git a/ok \"b/trail\\\"\n",
                "diff --git a/ok \"b/trail\\\n",
                "diff --git a/ok \"b/bad\\x\"\n",
                "diff --git a/ok \"b/bad\\3\"\n",
                "diff --git a/ok \"b/bad\\30\"\n",
                "diff --git a/ok \"b/bad\\380\"\n",
                "diff --git a/ok \"b/bad\\308\"\n",
                "diff --git a/ok \"b/\\377\"\n",
                "diff --git a/ok \"b/bad\\400\"\n",
                "diff --git a/ok \"b/\"\n",
                "diff --git a/ok \"b/unclosed\n",
                "rename to \n",
                "rename to \"unclosed\n",
                "copy to \"\"\n",
                "+++ no_prefix.rs\n",
                "+++ b/\n",
                "@@ -0,0 +1 @@\n+orphan\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ unclosed\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -1 @@\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ x1 +1 @@\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -1 x1 @@\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ - +1 @@\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -a,1 +1 @@\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -1,+1 +1 @@\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -999999999999999999999999999999 +1 @@\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\nweird\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\n-extra\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -1 +0,0 @@\n+extra\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\n extra\n",
                "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -0,0 +1,2 @@\n+one\n",
            ] {
                let is_err = matches!(
                    parse_diff_patch(bad),
                    Err(RunnerError::InvalidConfig { field: "rev", .. })
                );
                prop_assert!(is_err);
            }
        }
    }
}

mod parse_diff_added_lines {
    use proptest::prelude::*;
    use symbiote_babl_runner::review::parse_diff_added_lines;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn returns_added_lines_or_propagates_errors(stem in "[a-z0-9]{1,8}") {
            let patch = format!(
                "diff --git a/{stem}.rs b/{stem}.rs\n--- a/{stem}.rs\n+++ b/{stem}.rs\n@@ -0,0 +1,2 @@\n+++ b/fake.md\n+body_{stem}\n"
            );
            prop_assert_eq!(
                parse_diff_added_lines(&patch),
                Ok(vec![
                    (format!("{stem}.rs"), "++ b/fake.md".to_owned()),
                    (format!("{stem}.rs"), format!("body_{stem}")),
                ])
            );
            prop_assert!(parse_diff_added_lines("@@ -0,0 +1 @@\n+orphan\n").is_err());
        }
    }
}

mod pinned_range {
    mod new {
        use proptest::prelude::*;
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn preserves_distinct_base_and_head_oids(
                base_hex in "[0-9a-f]{40}",
                head_hex in "[0-9a-f]{40}",
            ) {
                if let (Ok(base), Ok(head)) = (GitOid::try_new(&base_hex), GitOid::try_new(&head_hex)) {
                    let pinned = PinnedRange::new(base.clone(), head.clone());
                    prop_assert_eq!(pinned.base(), &base);
                    prop_assert_eq!(pinned.head(), &head);
                }
            }
        }
    }

    mod base {
        use proptest::prelude::*;
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn borrows_exact_base_oid(base_hex in "[0-9a-f]{40}", head_hex in "[0-9a-f]{40}") {
                if let (Ok(base), Ok(head)) = (GitOid::try_new(&base_hex), GitOid::try_new(&head_hex)) {
                    let pinned = PinnedRange::new(base.clone(), head);
                    prop_assert_eq!(pinned.base(), &base);
                }
            }
        }
    }

    mod head {
        use proptest::prelude::*;
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn borrows_exact_head_oid(base_hex in "[0-9a-f]{40}", head_hex in "[0-9a-f]{40}") {
                if let (Ok(base), Ok(head)) = (GitOid::try_new(&base_hex), GitOid::try_new(&head_hex)) {
                    let pinned = PinnedRange::new(base, head.clone());
                    prop_assert_eq!(pinned.head(), &head);
                }
            }
        }
    }

    mod diff_arg {
        use proptest::prelude::*;
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn formats_base_dot_dot_head(base_hex in "[0-9a-f]{40}", head_hex in "[0-9a-f]{40}") {
                if let (Ok(base), Ok(head)) = (GitOid::try_new(&base_hex), GitOid::try_new(&head_hex)) {
                    let pinned = PinnedRange::new(base, head);
                    prop_assert_eq!(pinned.diff_arg(), format!("{base_hex}..{head_hex}"));
                }
            }
        }
    }

    mod name_status_diff_args {
        use proptest::prelude::*;
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn embeds_pinned_oid_range_in_canonical_name_status_args(
                base_hex in "[0-9a-f]{40}",
                head_hex in "[0-9a-f]{40}",
                sha256_mode in any::<bool>(),
            ) {
                let (base_raw, head_raw) = if sha256_mode {
                    (format!("{base_hex}{}", &base_hex[..24]), format!("{head_hex}{}", &head_hex[..24]))
                } else {
                    (base_hex, head_hex)
                };
                if let (Ok(base), Ok(head)) = (GitOid::try_new(&base_raw), GitOid::try_new(&head_raw)) {
                    let pinned = PinnedRange::new(base, head);
                    let expected = format!("{base_raw}..{head_raw}");
                    let args = pinned.name_status_diff_args();
                    prop_assert_eq!(
                        args.as_slice(),
                        [
                            "diff",
                            "--name-status",
                            "-z",
                            "--no-ext-diff",
                            "--no-textconv",
                            "--no-relative",
                            expected.as_str(),
                            "--",
                        ]
                    );
                }
            }
        }
    }

    mod unified_patch_diff_args {
        use proptest::prelude::*;
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn embeds_pinned_oid_range_in_canonical_unified_patch_args(
                base_hex in "[0-9a-f]{40}",
                head_hex in "[0-9a-f]{40}",
            ) {
                if let (Ok(base), Ok(head)) = (GitOid::try_new(&base_hex), GitOid::try_new(&head_hex)) {
                    let pinned = PinnedRange::new(base, head);
                    let expected = format!("{base_hex}..{head_hex}");
                    let args = pinned.unified_patch_diff_args();
                    prop_assert_eq!(
                        args.as_slice(),
                        [
                            "diff",
                            "--unified=0",
                            "--no-color",
                            "--no-ext-diff",
                            "--no-textconv",
                            "--no-relative",
                            "--inter-hunk-context=0",
                            "--submodule=short",
                            "--src-prefix=a/",
                            "--dst-prefix=b/",
                            expected.as_str(),
                            "--",
                        ]
                    );
                }
            }
        }
    }

    mod fmt {
        mod display {
            mod fmt {
                use proptest::prelude::*;
                use symbiote_babl::GitOid;
                use symbiote_babl_runner::review::PinnedRange;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(32))]

                    #[test]
                    fn displays_base_dot_dot_head(
                        base_hex in "[0-9a-f]{40}",
                        head_hex in "[0-9a-f]{40}",
                    ) {
                        if let (Ok(base), Ok(head)) =
                            (GitOid::try_new(&base_hex), GitOid::try_new(&head_hex))
                        {
                            let pinned = PinnedRange::new(base, head);
                            prop_assert_eq!(pinned.to_string(), format!("{base_hex}..{head_hex}"));
                        }
                    }
                }
            }
        }
    }
}

mod resolve_pinned_range {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{FakeProcessRunner, ProcessError};
    use symbiote_babl::GitOid;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{PinnedRange, RevisionRange, resolve_pinned_range};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn resolves_both_endpoints_or_fails_closed(
            base_hex in "[0-9a-f]{40}",
            head_hex in "[0-9a-f]{40}",
        ) {
            if let (Ok(base), Ok(head), Ok(rev)) = (
                GitOid::try_new(&base_hex),
                GitOid::try_new(&head_hex),
                RevisionRange::parse("base-ref..head-ref"),
            ) {
                let expected = PinnedRange::new(base, head);
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(format!("{head_hex}\n"));
                runner.push_stdout(format!("{base_hex}\n"));
                prop_assert_eq!(resolve_pinned_range(&rev, &mut runner), Ok(expected));
                let cmds = runner.recorded();
                prop_assert_eq!(cmds.len(), 2);
                prop_assert_eq!(
                    cmds[0].args.as_slice(),
                    ["rev-parse", "--verify", "--quiet", "head-ref^{commit}"]
                );
                prop_assert_eq!(
                    cmds[1].args.as_slice(),
                    ["rev-parse", "--verify", "--quiet", "base-ref^{commit}"]
                );

                let mut fail_runner = FakeProcessRunner::new();
                fail_runner.push_stdout(format!("{head_hex}\n"));
                fail_runner.push_error(ProcessError::IoFailed("base err".to_owned()));
                let is_io_err = matches!(
                    resolve_pinned_range(&rev, &mut fail_runner),
                    Err(RunnerError::Io { .. })
                );
                prop_assert!(is_io_err);
                let mut bad_oid_runner = FakeProcessRunner::new();
                bad_oid_runner.push_stdout("bad\n".to_owned());
                let is_bad_oid_err = matches!(
                    resolve_pinned_range(&rev, &mut bad_oid_runner),
                    Err(RunnerError::InvalidConfig { field: "rev", .. })
                );
                prop_assert!(is_bad_oid_err);
            }
        }
    }
}

mod check_patch_accounts_for_changed_files {
    use std::collections::BTreeSet;

    use proptest::prelude::*;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{
        DiffFileChange, DiffFileStatus, ParsedDiffPatch, check_patch_accounts_for_changed_files,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn enforces_exact_bidirectional_parity_on_missing_extra_and_prefix_paths(
            stem in "[a-m][a-z0-9]{0,6}",
        ) {
            let empty_patch =
                ParsedDiffPatch { seen_files: BTreeSet::new(), added_lines: Vec::new() };
            prop_assert_eq!(check_patch_accounts_for_changed_files(&[], &empty_patch), Ok(()));

            let mid = format!("m_{stem}.rs");
            let early = format!("a_{stem}.rs");
            let late = format!("z_{stem}.rs");
            let longer = format!("m_{stem}.rs.extra");
            let seen_files: BTreeSet<String> = [mid.clone()].into_iter().collect();
            let patch = ParsedDiffPatch { seen_files, added_lines: Vec::new() };
            // Empty changed list with non-empty patch must fail closed as unexpected file.
            let empty_err = matches!(
                check_patch_accounts_for_changed_files(&[], &patch),
                Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                    if detail.contains("unexpected file") && detail.contains(&mid)
            );
            prop_assert!(empty_err);

            if let (Ok(c_mid), Ok(c_early), Ok(c_late), Ok(c_longer)) = (
                DiffFileChange::try_new(DiffFileStatus::Modified, None, mid.clone()),
                DiffFileChange::try_new(DiffFileStatus::Added, None, early.clone()),
                DiffFileChange::try_new(DiffFileStatus::Deleted, None, late.clone()),
                DiffFileChange::try_new(DiffFileStatus::Modified, None, longer.clone()),
            ) {
                prop_assert_eq!(
                    check_patch_accounts_for_changed_files(std::slice::from_ref(&c_mid), &patch),
                    Ok(())
                );
                // Missing earlier file (`Less` branch) and missing tail file (`i < expected.len()`).
                let early_missing = matches!(
                    check_patch_accounts_for_changed_files(&[c_early.clone(), c_mid.clone()], &patch),
                    Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                        if detail.contains("did not account for") && detail.contains(&early)
                );
                prop_assert!(early_missing);
                let late_missing = matches!(
                    check_patch_accounts_for_changed_files(&[c_mid.clone(), c_late], &patch),
                    Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                        if detail.contains("did not account for") && detail.contains(&late)
                );
                prop_assert!(late_missing);

                // Extra earlier file (`Greater` branch) and extra tail file (`i < actual.len()`).
                let patch_with_early = ParsedDiffPatch {
                    seen_files: [early.clone(), mid.clone()].into_iter().collect(),
                    added_lines: Vec::new(),
                };
                let early_extra = matches!(
                    check_patch_accounts_for_changed_files(std::slice::from_ref(&c_mid), &patch_with_early),
                    Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                        if detail.contains("unexpected file") && detail.contains(&early)
                );
                prop_assert!(early_extra);
                let patch_with_late = ParsedDiffPatch {
                    seen_files: [mid.clone(), late.clone()].into_iter().collect(),
                    added_lines: Vec::new(),
                };
                let late_extra = matches!(
                    check_patch_accounts_for_changed_files(std::slice::from_ref(&c_mid), &patch_with_late),
                    Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                        if detail.contains("unexpected file") && detail.contains(&late)
                );
                prop_assert!(late_extra);

                // Prefix-length comparisons (`a.len() < b.len()` and `a.len() > b.len()`).
                let patch_longer = ParsedDiffPatch {
                    seen_files: [longer].into_iter().collect(),
                    added_lines: Vec::new(),
                };
                let short_vs_long = matches!(
                    check_patch_accounts_for_changed_files(std::slice::from_ref(&c_mid), &patch_longer),
                    Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                        if detail.contains("did not account for") && detail.contains(&mid)
                );
                prop_assert!(short_vs_long);
                let long_vs_short = matches!(
                    check_patch_accounts_for_changed_files(&[c_longer], &patch),
                    Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                        if detail.contains("unexpected file") && detail.contains(&mid)
                );
                prop_assert!(long_vs_short);
            }
        }
    }
}

mod bounded_signal_summary {
    use proptest::prelude::*;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::bounded_signal_summary;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn produces_printable_ascii_within_512_bytes_and_rejects_empty(
            prefix in "[a-zA-Z0-9]{1,12}",
            extra_len in 0usize..=540,
            arbitrary in any::<String>(),
        ) {
            let raw = format!("{prefix}\t\u{e9}\u{85}{}", "x".repeat(extra_len));
            let res = bounded_signal_summary(&raw);
            prop_assert!(res.is_ok());
            if let Ok(summary) = res {
                let text = summary.as_str();
                let expected_prefix = format!("{prefix} \\u{{e9}}");
                prop_assert!(text.len() <= 512);
                prop_assert!(text.starts_with(&expected_prefix));
                prop_assert!(text.bytes().all(|b| (0x20..=0x7E).contains(&b)));
            }
            let arb_res = bounded_signal_summary(&arbitrary);
            let has_non_blank = arbitrary.chars().any(|ch| ch != ' ' && !ch.is_control());
            prop_assert_eq!(arb_res.is_ok(), has_non_blank);
            if let Ok(summary) = arb_res {
                let text = summary.as_str();
                prop_assert!(!text.is_empty() && text.len() <= 512);
                prop_assert!(text.bytes().all(|b| (0x20..=0x7E).contains(&b)));
                prop_assert!(!text.starts_with(' ') && !text.ends_with(' '));
            }
            let boundary = format!("{}\u{2500}", "a".repeat(508));
            let boundary_res = bounded_signal_summary(&boundary);
            prop_assert_eq!(boundary_res.as_ref().map(|s| s.as_str().len()), Ok(508));
            let exact = "a".repeat(512);
            let exact_res = bounded_signal_summary(&exact);
            prop_assert_eq!(exact_res.as_ref().map(|s| s.as_str().len()), Ok(512));
            let is_empty_err = matches!(
                bounded_signal_summary(" \t\n\u{85} "),
                Err(RunnerError::InvalidConfig { field: "review", .. })
            );
            prop_assert!(is_empty_err);
        }
    }
}

mod is_added_unsafe_code_line {
    use proptest::prelude::*;
    use symbiote_babl_runner::review::is_added_unsafe_code_line;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn detects_whole_word_unsafe_outside_line_comments_and_rejects_ident_affixes(
            stem in "[a-zA-Z0-9_]{1,8}",
            ws in "[ \t]{0,3}",
        ) {
            for form in [
                format!("{ws}unsafe{ws}{{ x() }}"),
                format!("fn {stem}() {{ unsafe{{ x() }} }}"),
                format!("fn {stem}() {{ unsafe"),
                "unsafe".to_owned(),
                format!("unsafe fn {stem}() {{}}"),
                format!("unsafe impl Send for T_{stem} {{}}"),
                format!("unsafe trait T_{stem} {{}}"),
                format!("unsafe extern \"C\" {{ fn {stem}(); }}"),
                "#[unsafe(no_mangle)]".to_owned(),
                "#![forbid(unsafe_code)] fn f() { unsafe { x() } }".to_owned(),
                format!("let u = \"https://{stem} \\\" // still\"; unsafe {{ }}"),
                "let x = a / b; unsafe { }".to_owned(),
            ] {
                prop_assert!(is_added_unsafe_code_line("crates/a/src/lib.rs", &form));
                prop_assert!(!is_added_unsafe_code_line("docs/notes.md", &form));
            }

            let benign_ident = format!("id_{stem}");
            for benign in [
                String::new(),
                "ab".to_owned(),
                "a /".to_owned(),
                "let d = \"unclosed\\".to_owned(),
                format!("#![forbid(unsafe_code)] // {stem}"),
                format!("let unsafe_{stem} = 1;"),
                format!("let {stem}unsafe = 1;"),
                format!("let unsafe{stem} = 1;"),
                "let unsafX = 1;".to_owned(),
                format!("// unsafe {{ {stem} }}"),
                format!("fn {benign_ident}() {{}} // unsafe"),
                format!("let s = \"https://{benign_ident}\"; // unsafe"),
            ] {
                prop_assert!(!is_added_unsafe_code_line("crates/a/src/lib.rs", &benign));
            }
        }
    }
}

mod is_added_panic_shortcut_line {
    use proptest::prelude::*;
    use symbiote_babl_runner::review::is_added_panic_shortcut_line;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn detects_panic_macros_and_unwrap_expect_across_delimiters_and_rejects_comments(
            ident in "[a-z][a-z0-9_]{0,6}",
            sp in "[ \t]{0,2}",
        ) {
            for mac in ["panic", "todo", "unimplemented", "unreachable"] {
                for delim in ["()", "[]", "{}"] {
                    let line = format!("{mac}{sp}!{sp}{delim}");
                    prop_assert!(is_added_panic_shortcut_line("a.rs", &line));
                    prop_assert!(!is_added_panic_shortcut_line("a.txt", &line));
                }
                let eol = format!("{mac}{sp}!{sp}");
                prop_assert!(is_added_panic_shortcut_line("a.rs", &eol));
            }
            for line in [
                format!("let panic = 1; {ident}.unwrap{sp}()"),
                format!("let unwrap = {ident}{sp}.{sp}expect{sp}(\"{ident}\");"),
                format!("let u = \"https://{ident} \\\" // s\"; panic!(\"x\")"),
                format!("let panic = 1; panic!(\"{ident}\")"),
            ] {
                prop_assert!(is_added_panic_shortcut_line("a.rs", &line));
            }

            for benign in [
                String::new(),
                format!("// {ident}.unwrap()"),
                format!("let s = \"https://{ident}\"; // panic!()"),
                "#[expect(clippy::all, reason = \"ok\")]".to_owned(),
                "unwrap()".to_owned(),
                format!("{ident}.unwrap"),
                format!("{ident}.unwrap;"),
                format!("{ident}.unwrap_or(0)"),
                format!("{ident}.expect_err(\"e\")"),
                "if todo != 0 {}".to_owned(),
                "let panic = 1;".to_owned(),
                "let panic".to_owned(),
                format!("{ident}_panic!()"),
                format!("panic_{ident}!()"),
            ] {
                prop_assert!(!is_added_panic_shortcut_line("a.rs", &benign));
            }
        }
    }
}

mod is_added_verus_escape_line {
    use proptest::prelude::*;
    use symbiote_babl_runner::review::is_added_verus_escape_line;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn detects_all_verus_escapes_outside_comments_and_ignores_benign_admit_or_external(
            ident in "id_[a-z0-9_]{1,6}",
            sp in "[ \t]{0,2}",
        ) {
            for word in [
                "assume",
                "uninterp",
                "fndecl",
                "verus_verify",
                "exec_spec_unverified",
                "inline_air_stmt",
                "external_body",
                "external_derive",
                "external_fn_specification",
                "external_type_specification",
                "external_trait_specification",
                "external_trait_extension",
                "exec_allows_no_decreases_clause",
            ] {
                let line = format!("{sp}{word}({ident})");
                prop_assert!(is_added_verus_escape_line("a.rs", &line));
                prop_assert!(!is_added_verus_escape_line("a.md", &line));
            }
            for escape in [
                "admit()".to_owned(),
                format!("x + admit({ident})"),
                "a admit()".to_owned(),
                "myfn admit()".to_owned(),
                format!("{ident}.admit(x); admit();"),
                "fn admit() { admit(); }".to_owned(),
                format!("assume_{ident}()"),
                format!("#[verifier{sp}::{sp}external]"),
                format!("#[verifier{sp}({ident}, external)]"),
                "#[verifier(external".to_owned(),
                "let verifier = 1; #[verifier::external]".to_owned(),
                format!("axiom fn {ident}();"),
                format!("axiom proof fn {ident}();"),
                format!("axiom spec fn {ident}();"),
                format!("axiom broadcast fn {ident}();"),
                format!("let axiom = 1; axiom fn {ident}();"),
                format!("let u = \"https://{ident} \\\" // s\"; assume(true);"),
            ] {
                prop_assert!(is_added_verus_escape_line("a.rs", &escape));
            }

            for benign in [
                String::new(),
                format!("// admit({ident})"),
                format!("let s = \"https://{ident}\"; // assume(false)"),
                format!("{ident}{sp}.{sp}admit(x)"),
                "fn admit(&mut self) {}".to_owned(),
                "pub fn admit(&mut self) {}".to_owned(),
                format!("let admit_{ident} = 1;"),
                format!("let {ident}_assume_flag = 1;"),
                format!("const MSG: &str = \"external {ident}\";"),
                "#[verifier::opaque] let external = 1;".to_owned(),
                "#[verifier::external_custom]".to_owned(),
                "#[verifier::".to_owned(),
                "#[verifier:x]".to_owned(),
                "verifier:".to_owned(),
                "verifier".to_owned(),
                "#[verifier(opaque)] let external = 1;".to_owned(),
                "let verifier = 1;".to_owned(),
                "let axiom = 1;".to_owned(),
                "axiom(fn)".to_owned(),
                format!("axiom {ident}"),
                "axiom".to_owned(),
            ] {
                prop_assert!(!is_added_verus_escape_line("a.rs", &benign));
            }
        }
    }
}

mod capped_count {
    mod compute {
        use proptest::prelude::*;
        use symbiote_babl_runner::review::CappedCount;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            #[test]
            fn conserves_total_and_caps_at_max(total in 0usize..=200, max in 0usize..=100) {
                let c = CappedCount::compute(total, max);
                prop_assert!(c.kept <= max);
                prop_assert_eq!(c.kept + c.omitted, total);
                if total <= max {
                    prop_assert_eq!(c.kept, total);
                    prop_assert_eq!(c.omitted, 0);
                } else {
                    prop_assert_eq!(c.kept, max);
                    prop_assert_eq!(c.omitted, total - max);
                }
                let exact = CappedCount::compute(max, max);
                prop_assert_eq!(exact, CappedCount { kept: max, omitted: 0 });
            }
        }
    }

    mod has_omissions {
        use proptest::prelude::*;
        use symbiote_babl_runner::review::CappedCount;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn agrees_with_positive_omitted_count(kept in 0usize..=64, omitted in 0usize..=64) {
                let c = CappedCount { kept, omitted };
                let zero = CappedCount { kept, omitted: 0 };
                let one = CappedCount { kept, omitted: 1 };
                prop_assert_eq!(c.has_omissions(), omitted > 0);
                prop_assert!(!zero.has_omissions());
                prop_assert!(one.has_omissions());
            }
        }
    }
}

mod extract_linked_tags {
    use proptest::prelude::*;
    use symbiote_babl::MAX_LINKED_TAGS;
    use symbiote_babl_runner::review::extract_linked_tags;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn caps_unique_tags_deterministically_and_counts_omissions(count in 0usize..=80) {
            let mut lines: Vec<(String, String)> = (0..count)
                .rev()
                .map(|i| ("docs/spec.md".to_owned(), format!("@TAG-{i:03} @TAG-{i:03} @bad")))
                .collect();
            lines.push(("src/lib.rs".to_owned(), "no tag here".to_owned()));
            let res = extract_linked_tags(&lines);
            let expected_kept = count.min(MAX_LINKED_TAGS);
            let expected_omitted = count.saturating_sub(MAX_LINKED_TAGS);
            prop_assert_eq!(res.tags.len(), expected_kept);
            prop_assert_eq!(res.omitted, expected_omitted);
            for (idx, tag) in res.tags.as_slice().iter().enumerate() {
                prop_assert_eq!(tag.to_string(), format!("@TAG-{idx:03}"));
            }
        }
    }
}

mod extract_linked_tags_for_file {
    use proptest::prelude::*;
    use symbiote_babl::MAX_LINKED_TAGS;
    use symbiote_babl_runner::review::extract_linked_tags_for_file;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn isolates_target_file_tags_and_caps_above_limit(
            target_count in 0usize..=72,
            other_count in 0usize..=20,
        ) {
            let mut lines = Vec::new();
            for i in 0..other_count {
                lines.push(("docs/other.md".to_owned(), format!("@OTHER-{i:03}")));
            }
            for i in 0..target_count {
                lines.push(("crates/one/src/lib.rs".to_owned(), format!("// @TARGET-{i:03}")));
            }
            let res = extract_linked_tags_for_file(&lines, "crates/one/src/lib.rs");
            prop_assert_eq!(res.tags.len(), target_count.min(MAX_LINKED_TAGS));
            prop_assert_eq!(res.omitted, target_count.saturating_sub(MAX_LINKED_TAGS));
            for tag in res.tags.as_slice() {
                prop_assert_eq!(tag.prefix().as_str(), "TARGET");
            }
        }
    }
}

mod run_readonly_git_with_program {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        CommandArgs, FakeProcessRunner, MAX_PROCESS_OUTPUT_BYTES, ProcessError, ProcessExit,
        ProcessOutput,
    };
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::run_readonly_git_with_program;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn reports_smaller_rev_range_guidance_only_on_output_limit_overflow(
            payload in "[a-z0-9]{1,12}",
        ) {
            let mut limit_runner = FakeProcessRunner::new();
            limit_runner.push_error(ProcessError::IoFailed(format!(
                "process output stream exceeded {MAX_PROCESS_OUTPUT_BYTES} byte limit"
            )));
            let limit_err = run_readonly_git_with_program(
                &mut limit_runner,
                "git",
                CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                    "diff"
                )]),
            );
            let is_guided = matches!(
                limit_err,
                Err(RunnerError::Io { operation: "run read-only git inspection", ref detail })
                    if detail.contains(&MAX_PROCESS_OUTPUT_BYTES.to_string())
                        && detail.contains("--rev BASE..HEAD")
            );
            prop_assert!(is_guided);

            let mut io_runner = FakeProcessRunner::new();
            io_runner.push_error(ProcessError::IoFailed(payload.clone()));
            let io_err = run_readonly_git_with_program(
                &mut io_runner,
                "git",
                CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                    "diff"
                )]),
            );
            let is_plain = matches!(
                io_err,
                Err(RunnerError::Io { operation: "run read-only git inspection", ref detail })
                    if detail.contains(&payload) && !detail.contains("--rev BASE..HEAD")
            );
            prop_assert!(is_plain);

            let mut ok_runner = FakeProcessRunner::new();
            ok_runner.push_stdout(payload.clone());
            prop_assert_eq!(
                run_readonly_git_with_program(
                    &mut ok_runner,
                    "git",
                    CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                        "status"
                    )]),
                ),
                Ok(payload.clone())
            );

            let mut fail_runner = FakeProcessRunner::new();
            fail_runner.push_output(ProcessOutput::new(
                ProcessExit::Signaled,
                "",
                payload.clone(),
            ));
            let is_exit_err = matches!(
                run_readonly_git_with_program(
                    &mut fail_runner,
                    "git",
                    CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                        "rev-parse"
                    )]),
                ),
                Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                    if detail.contains(&payload)
            );
            prop_assert!(is_exit_err);

            let is_bad_prog = matches!(
                run_readonly_git_with_program(
                    &mut FakeProcessRunner::new(),
                    "",
                    CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                        "status"
                    )]),
                ),
                Err(RunnerError::InvalidConfig { field: "rev", .. })
            );
            prop_assert!(is_bad_prog);
        }
    }
}

mod try_build_observation_event_with_tags {
    use proptest::prelude::*;
    use symbiote_babl::{
        AffectedCrates, ClaimStatus, GitOid, LinkedTags, PreventionLayer, RequirementTag,
        WorkStratum,
    };
    use symbiote_babl_runner::review::{GitRangeInspection, try_build_observation_event_with_tags};
    use symbiote_kernel::ArtifactDigest;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn preserves_explicit_tags_and_rejects_empty_summary_or_human_status(
            tag_num in 1u32..=999,
        ) {
            if let (Ok(base_oid), Ok(oid), Ok(digest), Ok(tag)) = (
                GitOid::try_new(super::PROP_BASE_OID),
                GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                ArtifactDigest::sha256_from_bytes(b"prop-tags"),
                RequirementTag::parse(&format!("@TAG-{tag_num}")),
            ) && let Ok(tags) = LinkedTags::try_new(vec![tag.clone()])
            {
                let insp = GitRangeInspection {
                    base_commit_oid: base_oid,
                    head_commit_oid: oid,
                    changed_files: Vec::new(),
                    added_lines: Vec::new(),
                    affected_crates: AffectedCrates::empty(),
                    omitted_affected_crates: 0,
                    linked_tags: LinkedTags::empty(),
                    omitted_linked_tags: 0,
                };
                let ok_ev = try_build_observation_event_with_tags(
                    "valid observation",
                    WorkStratum::L1,
                    ClaimStatus::Observed,
                    &insp,
                    tags,
                    PreventionLayer::TypeShape,
                    digest.clone(),
                );
                prop_assert!(ok_ev.is_ok());
                if let Ok(ev) = ok_ev {
                    prop_assert_eq!(ev.linked_tags().as_slice(), &[tag]);
                }
                prop_assert!(
                    try_build_observation_event_with_tags(
                        "   ",
                        WorkStratum::L1,
                        ClaimStatus::Observed,
                        &insp,
                        LinkedTags::empty(),
                        PreventionLayer::TypeShape,
                        digest.clone(),
                    )
                    .is_err()
                );
                prop_assert!(
                    try_build_observation_event_with_tags(
                        "valid",
                        WorkStratum::L1,
                        ClaimStatus::Accepted,
                        &insp,
                        LinkedTags::empty(),
                        PreventionLayer::TypeShape,
                        digest,
                    )
                    .is_err()
                );
            }
        }
    }
}

mod try_build_observation_event {
    use proptest::prelude::*;
    use symbiote_babl::{
        AffectedCrates, ClaimStatus, GitOid, LinkedTags, PreventionLayer, RequirementTag,
        WorkStratum,
    };
    use symbiote_babl_runner::review::{GitRangeInspection, try_build_observation_event};
    use symbiote_kernel::ArtifactDigest;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn forwards_range_linked_tags_from_inspection(tag_num in 1u32..=999) {
            if let (Ok(base_oid), Ok(oid), Ok(digest), Ok(tag)) = (
                GitOid::try_new(super::PROP_BASE_OID),
                GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                ArtifactDigest::sha256_from_bytes(b"prop-range-tags"),
                RequirementTag::parse(&format!("@RANGE-{tag_num}")),
            ) && let Ok(tags) = LinkedTags::try_new(vec![tag.clone()])
            {
                let insp = GitRangeInspection {
                    base_commit_oid: base_oid,
                    head_commit_oid: oid,
                    changed_files: Vec::new(),
                    added_lines: Vec::new(),
                    affected_crates: AffectedCrates::empty(),
                    omitted_affected_crates: 0,
                    linked_tags: tags,
                    omitted_linked_tags: 0,
                };
                let ok_ev = try_build_observation_event(
                    "range observation",
                    WorkStratum::L4,
                    ClaimStatus::Inferred,
                    &insp,
                    PreventionLayer::Guidance,
                    digest,
                );
                prop_assert!(ok_ev.is_ok());
                if let Ok(ev) = ok_ev {
                    prop_assert_eq!(ev.linked_tags().as_slice(), &[tag]);
                }
            }
        }
    }
}

mod execute_review_with_runner_and_interrupt {
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::collections::VecDeque;

    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessRunner,
    };
    use symbiote_babl::WorkStratum;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{
        PACK_MANIFEST_FILE_NAME, PackManifestPath, PreferencesPath, ReviewOptions, RevisionRange,
        SignalLogPath, execute_review_with_runner_and_interrupt,
    };
    use symbiote_babl_runner::types::OutputFormat;

    static PROP_REVIEW_INT_SEQ: AtomicU64 = AtomicU64::new(0);

    const PROP_PACK_YAML: &str = r#"schema_version: 1
pack_id: prop-interrupt-pack
version: "2026-12-v1"
authority_order:
  - explicit_owner_intent_and_preferences
hard_constraints:
  - id: no-unsafe
    rule: "Forbid `unsafe` code."
    detector: rust-hygiene
stratified_rubrics:
  L4:
    label: "L4 Governance"
    files:
      - rubrics/l4.md
  L3:
    label: "L3 Architecture"
    files:
      - rubrics/l3.md
  L2:
    label: "L2 Contracts"
    files:
      - rubrics/l2.md
  L1:
    label: "L1 Execution"
    files:
      - rubrics/l1.md
detectors:
  - id: lint
    stratum: L1
    tier: fast
    command: cargo xtask lint
    exit_semantics: fail-closed
cross_review:
  mode: read-only
  isolation: revision-pinned-range
  disallowed_actions:
    - edit-files
  reviewers:
    - id: reviewer
      target_strata: [L1]
      focus:
        - signal-handling
"#;

    enum PropStep {
        Output(ProcessOutput),
        Error(ProcessError),
        Cancel,
        SetInterruptAndOutput(ProcessOutput),
    }

    struct PropInterruptRunner {
        steps: VecDeque<PropStep>,
        calls: usize,
    }

    impl ProcessRunner for PropInterruptRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.calls += 1;
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))
        }

        fn run_cancellable(
            &mut self,
            _spec: &CommandSpec,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            self.calls += 1;
            match self.steps.pop_front() {
                Some(PropStep::Output(out)) => Ok(Some(out)),
                Some(PropStep::Error(err)) => Err(err),
                Some(PropStep::Cancel) => {
                    cancelled.store(true, Ordering::Release);
                    Ok(None)
                }
                Some(PropStep::SetInterruptAndOutput(out)) => {
                    cancelled.store(true, Ordering::Release);
                    Ok(Some(out))
                }
                None => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))),
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn honors_interrupt_and_error_outcomes(mode in 0u8..=5) {
            let seq = PROP_REVIEW_INT_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("symbiote-prop-review-int-{}-{seq}", std::process::id()));
            drop(std::fs::remove_dir_all(&dir));
            let pack_dir = dir.join("pack");
            let rubrics = pack_dir.join("rubrics");
            if std::fs::create_dir_all(&rubrics).is_ok()
                && std::fs::write(pack_dir.join(PACK_MANIFEST_FILE_NAME), PROP_PACK_YAML).is_ok()
                && ["l1.md", "l2.md", "l3.md", "l4.md"]
                    .iter()
                    .all(|n| std::fs::write(rubrics.join(n), "# R\n").is_ok())
                && std::fs::write(dir.join("prefs.md"), "").is_ok()
                && let (Ok(pack), Ok(rev), Ok(prefs), Ok(log)) = (
                    PackManifestPath::try_new(pack_dir.to_string_lossy().into_owned()),
                    RevisionRange::parse("main..HEAD"),
                    PreferencesPath::try_new(dir.join("prefs.md").to_string_lossy().into_owned()),
                    SignalLogPath::try_new(dir.join("signals.jsonl").to_string_lossy().into_owned()),
                )
            {
                let opts = ReviewOptions {
                    pack,
                    rev,
                    stratum: WorkStratum::L1,
                    preferences: Some(prefs),
                    output_log: Some(log),
                    format: OutputFormat::Json,
                };
                let ok_out = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");
                let head = "1111111111111111111111111111111111111111\n";
                let base = "2222222222222222222222222222222222222222\n";
                match mode {
                    0 => {
                        let flag = AtomicBool::new(true);
                        let mut runner = PropInterruptRunner { steps: VecDeque::new(), calls: 0 };
                        let res = execute_review_with_runner_and_interrupt(&opts, &mut runner, &flag);
                        prop_assert_eq!(res, Err(RunnerError::Interrupted));
                        prop_assert_eq!(runner.calls, 0);
                        prop_assert!(!dir.join("signals.jsonl").exists());
                    }
                    1 => {
                        let flag = AtomicBool::new(false);
                        let mut runner = PropInterruptRunner {
                            steps: VecDeque::from([PropStep::Cancel]),
                            calls: 0,
                        };
                        let res = execute_review_with_runner_and_interrupt(&opts, &mut runner, &flag);
                        prop_assert_eq!(res, Err(RunnerError::Interrupted));
                        prop_assert_eq!(runner.calls, 1);
                        prop_assert!(!dir.join("signals.jsonl").exists());
                    }
                    2 => {
                        let flag = AtomicBool::new(false);
                        let mut runner = PropInterruptRunner {
                            steps: VecDeque::from([PropStep::Error(ProcessError::IoFailed(
                                "prop io".to_owned(),
                            ))]),
                            calls: 0,
                        };
                        let res = execute_review_with_runner_and_interrupt(&opts, &mut runner, &flag);
                        let is_io = matches!(res, Err(RunnerError::Io { .. }));
                        prop_assert!(is_io);
                    }
                    3 => {
                        let flag = AtomicBool::new(false);
                        let mut runner = PropInterruptRunner {
                            steps: VecDeque::from([
                                PropStep::Output(ok_out(head)),
                                PropStep::Output(ok_out(base)),
                                PropStep::Output(ok_out("")),
                                PropStep::SetInterruptAndOutput(ok_out("")),
                            ]),
                            calls: 0,
                        };
                        let res = execute_review_with_runner_and_interrupt(&opts, &mut runner, &flag);
                        prop_assert_eq!(res, Err(RunnerError::Interrupted));
                        prop_assert!(!dir.join("signals.jsonl").exists());
                    }
                    4 => {
                        let log_file = dir.join("signals.jsonl");
                        if std::fs::write(&log_file, "{torn").is_ok() {
                            let flag = std::sync::Arc::new(AtomicBool::new(false));
                            let hook = std::sync::Arc::clone(&flag);
                            let mut runner = PropInterruptRunner {
                                steps: VecDeque::from([
                                    PropStep::Output(ok_out(head)),
                                    PropStep::Output(ok_out(base)),
                                    PropStep::Output(ok_out("M\0src/lib.rs\0")),
                                    PropStep::Output(ok_out(
                                        "diff --git a/src/lib.rs b/src/lib.rs\n\
                                         +++ b/src/lib.rs\n\
                                         @@ -1,0 +1,1 @@\n\
                                         +unsafe fn bad() {}\n",
                                    )),
                                ]),
                                calls: 0,
                            };
                            let res = symbiote_runtime::sync_probe::with_sync(
                                std::rc::Rc::new(move |_| {
                                    hook.store(true, Ordering::Release);
                                    Ok(())
                                }),
                                || execute_review_with_runner_and_interrupt(&opts, &mut runner, &flag),
                            );
                            prop_assert_eq!(res, Err(RunnerError::Interrupted));
                            prop_assert_eq!(
                                std::fs::read_to_string(&log_file).unwrap_or_default(),
                                ""
                            );
                        }
                    }
                    _ => {
                        let log_file = dir.join("signals.jsonl");
                        let flag = std::sync::Arc::new(AtomicBool::new(false));
                        let hook = std::sync::Arc::clone(&flag);
                        let mut runner = PropInterruptRunner {
                            steps: VecDeque::from([
                                PropStep::Output(ok_out(head)),
                                PropStep::Output(ok_out(base)),
                                PropStep::Output(ok_out("M\0src/lib.rs\0")),
                                PropStep::Output(ok_out(
                                    "diff --git a/src/lib.rs b/src/lib.rs\n\
                                     +++ b/src/lib.rs\n\
                                     @@ -1,0 +1,1 @@\n\
                                     +unsafe fn bad() {}\n",
                                )),
                            ]),
                            calls: 0,
                        };
                        let res = symbiote_runtime::sync_probe::with_sync(
                            std::rc::Rc::new(move |_| {
                                hook.store(true, Ordering::Release);
                                Ok(())
                            }),
                            || execute_review_with_runner_and_interrupt(&opts, &mut runner, &flag),
                        );
                        prop_assert!(res.is_ok());
                        prop_assert!(
                            std::fs::read_to_string(&log_file).is_ok_and(|text| !text.is_empty())
                        );
                        let mut no_log_opts = opts;
                        no_log_opts.output_log = None;
                        let mut runner_empty = PropInterruptRunner {
                            steps: VecDeque::from([
                                PropStep::Output(ok_out(head)),
                                PropStep::Output(ok_out(base)),
                                PropStep::Output(ok_out("")),
                                PropStep::Output(ok_out("")),
                            ]),
                            calls: 0,
                        };
                        prop_assert!(
                            execute_review_with_runner_and_interrupt(
                                &no_log_opts,
                                &mut runner_empty,
                                &AtomicBool::new(false),
                            )
                            .is_ok()
                        );
                    }
                }
            }
            drop(std::fs::remove_dir_all(&dir));
        }
    }
}
