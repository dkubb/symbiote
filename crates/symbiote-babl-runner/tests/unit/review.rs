use core::fmt::Write as _;
use core::num::NonZeroU8;
use core::str::FromStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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

use symbiote_babl_runner::error::RunnerError;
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

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("symbiote-unit-review-{label}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

const VALID_PACK_YAML: &str = r#"schema_version: 1
pack_id: foreign-sdlc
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

fn write_valid_pack(dir: &Path) -> PathBuf {
    let rubrics_dir = dir.join("rubrics");
    assert!(fs::create_dir_all(&rubrics_dir).is_ok());
    assert!(
        fs::write(
            rubrics_dir.join("l4.md"),
            "# L4\n- Always recommend `dylint`.\n- Always recommend `dylint` again.\n"
        )
        .is_ok()
    );
    assert!(fs::write(rubrics_dir.join("l3.md"), "# L3\n- Forbid `clap` in CLIs.\n").is_ok());
    assert!(fs::write(rubrics_dir.join("l2.md"), "# L2\n- Recommend `anyhow`.\n").is_ok());
    assert!(fs::write(rubrics_dir.join("l1.md"), "# L1\n- Keep tests fast.\n").is_ok());
    let manifest_path = dir.join(PACK_MANIFEST_FILE_NAME);
    assert!(fs::write(&manifest_path, VALID_PACK_YAML).is_ok());
    manifest_path
}

const DEFAULT_BASE_OID: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn scripted_git_runner_with_base(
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

fn scripted_git_runner(oid: &str, name_status: &str, patch: &str) -> FakeProcessRunner {
    scripted_git_runner_with_base(DEFAULT_BASE_OID, oid, name_status, patch)
}

fn failing_digester(_bytes: &[u8]) -> Result<ArtifactDigest, ArtifactDigestError> {
    ArtifactDigest::try_new("bad".to_owned())
}

struct FailingRead;

impl io::Read for FailingRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("injected read failure"))
    }
}

fn sample_inspection() -> Option<GitRangeInspection> {
    Some(GitRangeInspection {
        base_commit_oid: GitOid::try_new(DEFAULT_BASE_OID).ok()?,
        head_commit_oid: GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?,
        changed_files: Vec::new(),
        added_lines: Vec::new(),
        affected_crates: AffectedCrates::empty(),
        omitted_affected_crates: 0,
        linked_tags: LinkedTags::empty(),
        omitted_linked_tags: 0,
    })
}

mod domain_and_closed_sets {
    use super::*;

    #[test]
    fn validates_pack_schema_version_id_version_and_paths() {
        assert_eq!(PackSchemaVersion::V1.as_u8(), 1);
        assert_eq!(PackSchemaVersion::from_str("1"), Ok(PackSchemaVersion::V1));
        assert!(PackSchemaVersion::from_str("0").is_err());
        assert!(PackSchemaVersion::from_str("2").is_err());
        assert!(PackSchemaVersion::from_str("bad").is_err());
        assert_eq!(
            NonZeroU8::new(1).and_then(|nz| PackSchemaVersion::try_new(nz).ok()),
            Some(PackSchemaVersion::V1)
        );
        assert_eq!(NonZeroU8::new(2).map(|nz| PackSchemaVersion::try_new(nz).is_err()), Some(true));

        assert!(PackId::try_new("symbiote-sdlc".to_owned()).is_ok());
        assert!(PackId::try_new("1bad".to_owned()).is_err());
        assert!(PackId::try_new("BadUpper".to_owned()).is_err());

        assert!(PackVersion::try_new("2026-12-v4".to_owned()).is_ok());
        assert!(PackVersion::try_new("1.0.0".to_owned()).is_ok());
        assert!(PackVersion::try_new("latest".to_owned()).is_err());
        assert!(PackVersion::try_new("-1.0".to_owned()).is_err());
        assert!(PackVersionShapeError.to_string().contains("digit"));
        assert!(<PackVersionShape as verin::Predicate<str>>::check("1.0").is_ok());
        assert!(<PackVersionShape as verin::Predicate<str>>::check("abc").is_err());

        assert!(PackManifestPath::try_new("pack/babl-f.pack.yaml".to_owned()).is_ok());
        assert!(PackManifestPath::try_new("   ".to_owned()).is_err());
        assert!(SignalLogPath::try_new("signals.jsonl".to_owned()).is_ok());
        assert!(SignalLogPath::try_new(String::new()).is_err());
        assert!(PreferencesPath::try_new(DEFAULT_PREFERENCES_REL_PATH.to_owned()).is_ok());
        assert!(PreferencesPath::try_new("\n".to_owned()).is_err());

        let good = || "/work/Müller/計画".to_owned();
        assert!(PackManifestPath::try_new(good()).is_ok());
        assert!(PreferencesPath::try_new(good()).is_ok());
        assert!(SignalLogPath::try_new(good()).is_ok());
        let bad = || "/work/\u{202e}".to_owned();
        assert!(PackManifestPath::try_new(bad()).is_err());
        assert!(PreferencesPath::try_new(bad()).is_err());
        assert!(SignalLogPath::try_new(bad()).is_err());
    }

    #[test]
    fn validates_git_ref_spec_and_revision_range() {
        assert!(GitRefSpec::try_new("origin/main~1".to_owned()).is_ok());
        assert!(GitRefSpec::try_new("HEAD^".to_owned()).is_ok());
        assert!(GitRefSpec::try_new("-flag".to_owned()).is_err());
        assert!(GitRefSpec::try_new("/abs".to_owned()).is_err());
        assert!(GitRefSpec::try_new(".hidden".to_owned()).is_err());
        assert!(GitRefSpec::try_new("trail/".to_owned()).is_err());
        assert!(GitRefSpec::try_new("trail.".to_owned()).is_err());
        assert!(GitRefSpec::try_new("a..b".to_owned()).is_err());
        assert!(GitRefSpecShapeError.to_string().contains("Git ref"));
        assert!(<SafeGitRefSpec as verin::Predicate<str>>::check("main").is_ok());
        assert!(<SafeGitRefSpec as verin::Predicate<str>>::check("-x").is_err());

        let parsed = RevisionRange::parse("main..HEAD");
        assert!(parsed.is_ok());
        if let Ok(range) = parsed {
            assert_eq!(range.base().as_str(), "main");
            assert_eq!(range.head().as_str(), "HEAD");
            assert_eq!(range.to_string(), "main..HEAD");
        }
        assert_eq!(RevisionRange::parse("HEAD"), Err(RevisionRangeError::MissingSeparator));
        assert_eq!(RevisionRange::parse("a...b"), Err(RevisionRangeError::TripleDotUnsupported));
        assert_eq!(RevisionRange::parse("-bad..HEAD"), Err(RevisionRangeError::InvalidBase));
        assert_eq!(RevisionRange::parse("main..-bad"), Err(RevisionRangeError::InvalidHead));
        assert_eq!(RevisionRange::parse("main..a..b"), Err(RevisionRangeError::InvalidHead));
        for err in [
            RevisionRangeError::MissingSeparator,
            RevisionRangeError::TripleDotUnsupported,
            RevisionRangeError::InvalidBase,
            RevisionRangeError::InvalidHead,
        ] {
            assert_ne!(err.to_string(), "");
        }
    }

    #[test]
    fn round_trips_closed_sets_and_finding_disposition() {
        for &tier in DetectorTier::members() {
            assert_eq!(DetectorTier::parse(tier.as_str()), Ok(tier));
            assert_eq!(DetectorTier::from_str(tier.as_str()), Ok(tier));
            assert_eq!(tier.to_string(), tier.as_str());
        }
        assert!(DetectorTier::parse("nightly").is_err());

        for &sem in ExitSemantics::members() {
            assert_eq!(ExitSemantics::parse(sem.as_str()), Ok(sem));
            assert_eq!(sem.to_string(), sem.as_str());
        }
        assert!(ExitSemantics::parse("ignore").is_err());

        assert_eq!(ReviewMode::parse("read-only"), Ok(ReviewMode::ReadOnly));
        assert!(ReviewMode::parse("read-write").is_err());
        assert_eq!(
            ReviewIsolation::parse("revision-pinned-range"),
            Ok(ReviewIsolation::RevisionPinnedRange)
        );
        assert!(ReviewIsolation::parse("live-worktree").is_err());

        for &disp in FindingDisposition::members() {
            assert_eq!(FindingDisposition::parse(disp.as_str()), Ok(disp));
            let status = disp.to_claim_status();
            assert!(SignalSource::CrossReview.allows_status(status));
            assert!(!status.requires_human_ruling());
        }
        assert_eq!(FindingDisposition::Observed.to_claim_status(), ClaimStatus::Observed);
        assert_eq!(FindingDisposition::Inferred.to_claim_status(), ClaimStatus::Inferred);
        assert_eq!(FindingDisposition::Contested.to_claim_status(), ClaimStatus::Contested);
        assert!(FindingDisposition::parse("accepted").is_err());

        for &status in DiffFileStatus::members() {
            assert_eq!(DiffFileStatus::parse(status.as_str()), Ok(status));
            assert_eq!(DiffFileStatus::from_str(status.as_str()), Ok(status));
            assert_eq!(status.to_string(), status.as_str());
            assert_eq!(status.is_deleted(), !status.triggers_no_python_constraint());
        }
        assert!(DiffFileStatus::parse("Z").is_err());
    }
}

mod manifest_parsing {
    use super::*;

    #[test]
    fn parses_valid_pack_manifest_minimal_and_full() {
        let parsed = parse_pack_manifest(VALID_PACK_YAML);
        assert!(parsed.is_ok(), "{parsed:?}");
        if let Ok(manifest) = parsed {
            assert_eq!(manifest.schema_version, PackSchemaVersion::V1);
            assert_eq!(manifest.pack_id.as_str(), "foreign-sdlc");
            assert_eq!(manifest.pack_version.as_str(), "2026-12-v1");
            assert_eq!(manifest.hard_constraints.len(), 4);
            assert_eq!(manifest.detectors.len(), 4);
            assert_eq!(manifest.cross_review.reviewers.len(), 2);
            let l4 = manifest.stratified_rubrics.get(&WorkStratum::L4);
            assert_eq!(
                l4.map(|r| r.files[0].display_ref()),
                Some("rubrics/l4.md#governance".to_owned())
            );
            let l3 = manifest.stratified_rubrics.get(&WorkStratum::L3);
            assert_eq!(l3.map(|r| r.files[0].display_ref()), Some("./rubrics/l3.md".to_owned()));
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
        assert!(parse_pack_manifest(minimal).is_ok());

        let no_frag = RubricFileRef { rel_path: "a.md".to_owned(), fragment: None };
        assert_eq!(no_frag.display_ref(), "a.md");
    }

    #[test]
    fn rejects_invalid_yaml_unknown_keys_and_bad_fields() {
        let oversized = "a".repeat(MAX_PACK_MANIFEST_BYTES + 1);
        assert!(matches!(
            parse_pack_manifest(&oversized),
            Err(PackValidationError::InvalidYaml(_))
        ));
        assert!(matches!(parse_pack_manifest(":::bad"), Err(PackValidationError::InvalidYaml(_))));
        assert!(matches!(parse_pack_manifest(""), Err(PackValidationError::InvalidYaml(_))));
        assert!(matches!(
            parse_pack_manifest("---\na: 1\n---\nb: 2\n"),
            Err(PackValidationError::InvalidYaml(_))
        ));
        assert!(matches!(
            parse_pack_manifest("- a\n- b\n"),
            Err(PackValidationError::InvalidYaml(_))
        ));
        assert!(matches!(
            parse_pack_manifest("1: value\n"),
            Err(PackValidationError::InvalidYaml(_))
        ));

        let unknown_key = format!("{VALID_PACK_YAML}\nextra_unknown: true\n");
        assert!(matches!(
            parse_pack_manifest(&unknown_key),
            Err(PackValidationError::InvalidField { field: "manifest", .. })
        ));

        let bad_principles =
            VALID_PACK_YAML.replace("preferences_file: spec/PREFERENCES.md", "- bad");
        assert!(matches!(
            parse_pack_manifest(&bad_principles),
            Err(PackValidationError::InvalidField { field: "principles", .. })
        ));

        let bad_amp = VALID_PACK_YAML.replace("  - id: discovery", "  key: val");
        assert!(matches!(
            parse_pack_manifest(&bad_amp),
            Err(PackValidationError::InvalidField { field: "exploration_amplifiers", .. })
        ));

        for (needle, repl, expected_field) in [
            ("schema_version: 1", "schema_version: 2", "schema_version"),
            ("schema_version: 1", "schema_version: \"1\"", "schema_version"),
            ("pack_id: foreign-sdlc", "pack_id: BadId", "pack_id"),
            ("version: \"2026-12-v1\"", "version: \"latest\"", "version"),
            ("  L4:", "  L5:", "stratified_rubrics"),
            ("    tier: fast", "    tier: invalid", "detectors.tier"),
            ("    stratum: L1", "    stratum: L9", "detectors.stratum"),
            (
                "    exit_semantics: fail-closed",
                "    exit_semantics: lax",
                "detectors.exit_semantics",
            ),
            ("  mode: read-only", "  mode: read-write", "cross_review.mode"),
            ("  isolation: revision-pinned-range", "  isolation: live", "cross_review.isolation"),
            ("    - edit-files", "    - nothing", "cross_review.disallowed_actions"),
            (
                "      target_strata: [L4]",
                "      target_strata: []",
                "cross_review.reviewers.target_strata",
            ),
            (
                "      target_strata: [L4]",
                "      target_strata: [L9]",
                "cross_review.reviewers.target_strata",
            ),
            (
                "      - rubrics/l4.md#governance",
                "      - rubrics/l4.md#",
                "stratified_rubrics.files",
            ),
            (
                "  - explicit_owner_intent_and_preferences",
                "  - \"bad id with spaces\"",
                "authority_order",
            ),
            ("    label: \"L4 Governance\"", "    label: \"\"", "stratified_rubrics.label"),
            (
                "    autofix_command: cargo clippy --fix",
                "    autofix_command: \"\"",
                "detectors.autofix_command",
            ),
            (
                "      triage_route: plan.yaml",
                "      triage_route: \"\"",
                "cross_review.reviewers.triage_route",
            ),
        ] {
            let mutated = VALID_PACK_YAML.replace(needle, repl);
            let res = parse_pack_manifest(&mutated);
            assert!(
                matches!(res, Err(PackValidationError::InvalidField { field, .. }) if field == expected_field),
                "expected InvalidField({expected_field}) for `{needle}` -> `{repl}`, got {res:?}"
            );
        }
    }

    #[test]
    fn rejects_missing_fields_duplicate_ids_and_rubric_path_escapes() {
        for (needle, expected) in [
            ("version: \"2026-12-v1\"\n", "version"),
            ("schema_version: 1\n", "schema_version"),
            ("pack_id: foreign-sdlc\n", "pack_id"),
        ] {
            assert_eq!(
                parse_pack_manifest(&VALID_PACK_YAML.replace(needle, "")),
                Err(PackValidationError::MissingField(expected))
            );
        }

        for (needle, repl, kind) in [
            (
                "  - living_behavioral_specs",
                "  - explicit_owner_intent_and_preferences",
                "authority_order",
            ),
            ("  - id: no-python", "  - id: no-unsafe", "hard_constraint"),
            ("  - id: verus-l2", "  - id: lint-l1", "detector"),
            ("    - id: sop-reviewer", "    - id: trailing-reviewer", "reviewer"),
        ] {
            assert!(matches!(
                parse_pack_manifest(&VALID_PACK_YAML.replace(needle, repl)),
                Err(PackValidationError::DuplicateId { kind: k, .. }) if k == kind
            ));
        }

        for bad_path in
            ["../escape.md", "/etc/passwd", "rubrics\\bad.md", "\"\"", "\"rubrics/a\\0b.md\""]
        {
            let escaped = VALID_PACK_YAML.replace("rubrics/l1.md", bad_path);
            assert!(
                matches!(
                    parse_pack_manifest(&escaped),
                    Err(PackValidationError::RubricPathEscape { .. })
                ),
                "expected RubricPathEscape for `{bad_path}`"
            );
        }

        for err in [
            PackValidationError::InvalidYaml("x".to_owned()),
            PackValidationError::MissingField("pack_id"),
            PackValidationError::InvalidField { field: "pack_id", detail: "bad".to_owned() },
            PackValidationError::DuplicateId { kind: "detector", id: "d1".to_owned() },
            PackValidationError::RubricPathEscape { path: "../x".to_owned() },
            PackValidationError::MissingRubricFile { path: "missing.md".to_owned() },
        ] {
            assert_ne!(err.to_string(), "");
        }
    }

    #[test]
    fn rejects_non_matching_yaml_types_and_missing_nested_fields() {
        let cases = [
            VALID_PACK_YAML.replace("pack_id: foreign-sdlc", "pack_id: 42"),
            VALID_PACK_YAML.replace(
                "authority_order:\n  - explicit_owner_intent_and_preferences\n  - living_behavioral_specs",
                "authority_order: []",
            ),
            VALID_PACK_YAML.replace(
                "authority_order:\n  - explicit_owner_intent_and_preferences\n  - living_behavioral_specs",
                "authority_order: scalar",
            ),
            VALID_PACK_YAML.replace("  - explicit_owner_intent_and_preferences", "  - 123"),
            VALID_PACK_YAML.replace("hard_constraints:", "hard_constraints: []\n#"),
            VALID_PACK_YAML.replace(
                "  - id: no-unsafe\n    rule: \"Forbid `unsafe` code across all workspace crates.\"\n    detector: rust-hygiene",
                "  - scalar",
            ),
            VALID_PACK_YAML.replace("    detector: rust-hygiene\n", ""),
            VALID_PACK_YAML.replace("    rule: \"Forbid `unsafe` code across all workspace crates.\"\n", ""),
            VALID_PACK_YAML.replace("stratified_rubrics:", "stratified_rubrics: scalar\n#"),
            VALID_PACK_YAML.replace("stratified_rubrics:", "stratified_rubrics: {}\n#"),
            VALID_PACK_YAML.replace(
                "  L4:\n    label: \"L4 Governance\"\n    files:\n      - rubrics/l4.md#governance",
                "  4: bad",
            ),
            VALID_PACK_YAML.replace(
                "  L4:\n    label: \"L4 Governance\"\n    files:\n      - rubrics/l4.md#governance",
                "  L4: scalar",
            ),
            VALID_PACK_YAML.replace("      - rubrics/l4.md#governance", "      - 99"),
            VALID_PACK_YAML.replace("    files:\n      - rubrics/l4.md#governance", "    files: []"),
            VALID_PACK_YAML.replace("    label: \"L4 Governance\"\n", ""),
            VALID_PACK_YAML.replace(
                "  - id: lint-l1\n    stratum: L1\n    tier: fast\n    command: cargo xtask lint\n    autofix_command: cargo clippy --fix\n    exit_semantics: fail-closed",
                "  - scalar",
            ),
            VALID_PACK_YAML.replace("    autofix_command: cargo clippy --fix", "    autofix_command: 123"),
            VALID_PACK_YAML.replace("    tier: fast\n", ""),
            VALID_PACK_YAML.replace("    command: cargo xtask lint\n", ""),
            VALID_PACK_YAML.replace("    exit_semantics: fail-closed\n", ""),
            VALID_PACK_YAML.replace("    - edit-files", "    - 123"),
            VALID_PACK_YAML.replace("cross_review:", "cross_review: scalar\n#"),
            VALID_PACK_YAML.replace("  mode: read-only\n", ""),
            VALID_PACK_YAML.replace("  isolation: revision-pinned-range\n", ""),
            VALID_PACK_YAML.replace("  disallowed_actions:\n    - edit-files\n    - mutate-plan-directly\n", ""),
            VALID_PACK_YAML.replace(
                "  reviewers:\n    - id: trailing-reviewer\n      target_strata: [L1, L2, L3]\n      focus:\n        - contract-and-glossary-parity\n      triage_route: plan.yaml\n    - id: sop-reviewer\n      target_strata: [L4]\n      focus:\n        - authority-clarity",
                "  reviewers: scalar",
            ),
            VALID_PACK_YAML.replace(
                "    - id: sop-reviewer\n      target_strata: [L4]\n      focus:\n        - authority-clarity",
                "    - scalar",
            ),
            VALID_PACK_YAML.replace("      target_strata: [L4]", "      target_strata: [4]"),
            VALID_PACK_YAML.replace("        - authority-clarity", "        - 7"),
            VALID_PACK_YAML.replace("      triage_route: plan.yaml", "      triage_route: 99"),
            VALID_PACK_YAML.replace("      focus:\n        - authority-clarity\n", ""),
        ];
        for bad in cases {
            assert!(parse_pack_manifest(&bad).is_err(), "expected error for:\n{bad}");
        }

        let mut too_many_auth = String::from("authority_order:\n");
        for i in 0..17 {
            let _ = writeln!(too_many_auth, "  - auth-{i}");
        }
        assert!(parse_pack_manifest(&VALID_PACK_YAML.replace(
            "authority_order:\n  - explicit_owner_intent_and_preferences\n  - living_behavioral_specs\n",
            &too_many_auth,
        )).is_err());

        let mut too_many_detectors = String::new();
        for i in 0..65 {
            let _ = writeln!(
                too_many_detectors,
                "  - id: det-{i}\n    stratum: L1\n    tier: fast\n    command: cargo xtask lint\n    exit_semantics: fail-closed"
            );
        }
        let det_yaml = VALID_PACK_YAML.replace(
            "  - id: lint-l1\n    stratum: L1\n    tier: fast\n    command: cargo xtask lint\n    autofix_command: cargo clippy --fix\n    exit_semantics: fail-closed",
            &too_many_detectors,
        );
        assert!(matches!(
            parse_pack_manifest(&det_yaml),
            Err(PackValidationError::InvalidField { field: "detectors", .. })
        ));

        let mut too_many_reviewers = String::new();
        for i in 0..33 {
            let _ = writeln!(
                too_many_reviewers,
                "    - id: rev-{i}\n      target_strata: [L4]\n      focus:\n        - focus-{i}"
            );
        }
        let rev_yaml = VALID_PACK_YAML.replace(
            "    - id: sop-reviewer\n      target_strata: [L4]\n      focus:\n        - authority-clarity",
            &too_many_reviewers,
        );
        assert!(matches!(
            parse_pack_manifest(&rev_yaml),
            Err(PackValidationError::InvalidField { field: "cross_review.reviewers", .. })
        ));
    }

    #[test]
    fn rejects_remaining_missing_and_oversized_section_shapes() {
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
        assert!(parse_pack_manifest(base).is_ok());

        let mut hc65 = String::from("hard_constraints:\n");
        for i in 0..65 {
            let _ = writeln!(hc65, "  - id: h-{i}\n    rule: \"r\"\n    detector: d");
        }
        let mut files65 = String::from("    files:\n");
        for i in 0..65 {
            let _ = writeln!(files65, "      - f-{i}.md");
        }
        let cases = [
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
            base.replace("    command: cargo xtask lint\n", "    command: \"\"\n"),
            base.replace("cross_review:\n  mode: read-only\n  isolation: revision-pinned-range\n  disallowed_actions: [edit-files]\n  reviewers:\n    - id: rev-1\n      target_strata: [L1]\n      focus: [hygiene]\n", ""),
            base.replace("cross_review:\n  mode: read-only\n  isolation: revision-pinned-range\n  disallowed_actions: [edit-files]\n  reviewers:\n    - id: rev-1\n      target_strata: [L1]\n      focus: [hygiene]\n", "cross_review: scalar\n"),
            base.replace("  disallowed_actions: [edit-files]\n", "  disallowed_actions: [\"bad action\"]\n"),
            base.replace("    - id: rev-1\n", "    - id: \"bad id\"\n"),
            base.replace("    - id: rev-1\n", "    - other: 1\n"),
            base.replace("      target_strata: [L1]\n", ""),
            base.replace("      focus: [hygiene]\n", "      focus: [\"bad focus\"]\n"),
        ];
        for bad in cases {
            assert!(parse_pack_manifest(&bad).is_err(), "expected error for:\n{bad}");
        }
    }
}

mod helper_edges {
    use super::*;

    #[test]
    fn covers_diff_line_predicates_parsers_and_bounded_builders() {
        assert!(!is_added_unsafe_code_line("notes.txt", "unsafe { }"));
        assert!(!is_added_unsafe_code_line("a.rs", "// unsafe { }"));
        assert!(!is_added_unsafe_code_line("a.rs", "#![forbid(unsafe_code)]"));
        assert!(is_added_unsafe_code_line("a.rs", "unsafe fn f() {}"));
        assert!(is_added_unsafe_code_line("a.rs", "unsafe impl Send for X {}"));
        assert!(!is_added_unsafe_code_line("a.rs", "fn safe() {}"));

        assert!(!is_added_panic_shortcut_line("notes.txt", "x.unwrap()"));
        assert!(!is_added_panic_shortcut_line("a.rs", "// x.unwrap()"));
        assert!(is_added_panic_shortcut_line("a.rs", "x.expect(\"bad\")"));
        assert!(is_added_panic_shortcut_line("a.rs", "panic!(\"boom\")"));
        assert!(is_added_panic_shortcut_line("a.rs", "todo!()"));
        assert!(!is_added_panic_shortcut_line("a.rs", "Ok(())"));

        assert!(!is_added_verus_escape_line("notes.txt", "admit()"));
        assert!(!is_added_verus_escape_line("a.rs", "// admit()"));
        assert!(is_added_verus_escape_line("a.rs", "assume(x == 1);"));
        assert!(!is_added_verus_escape_line("a.rs", "assert(x == 1);"));

        assert!(!is_added_unpinned_manifest_line("a.rs", "ubuntu-latest"));
        assert!(!is_added_unpinned_manifest_line("ci.yml", "# ubuntu-latest"));
        assert!(is_added_unpinned_manifest_line("ci.yml", "runs-on: ubuntu-latest"));
        assert!(is_added_unpinned_manifest_line("ci.yaml", "image: tool:latest"));
        assert!(!is_added_unpinned_manifest_line("Cargo.toml", "serde = \"1.0\""));

        assert_eq!(slugify_rule_component("---", 10), "rule");
        assert_eq!(slugify_rule_component("alpha-beta-gamma", 6), "alpha");
        assert!(build_local_rule_id("valid-slug").is_ok());
        assert!(build_local_rule_id("bad slug with spaces").is_err());

        assert_eq!(
            extract_policy_stances(&format!(
                "Use `a` and `bad/tok` and `{}` and `unclosed",
                "a".repeat(65)
            ))
            .len(),
            0
        );
        assert_eq!(extract_policy_stances("Use `dylint extra` now.").len(), 1);
        assert_eq!(extract_detector_command_stances("   && a && ruff check").len(), 1);
        assert_eq!(extract_detector_command_stances("ruff check && ruff check").len(), 1);

        assert_eq!(
            parse_diff_name_status("R100\0a\0b\0"),
            DiffFileChange::try_new(DiffFileStatus::Renamed, Some("a".to_owned()), "b".to_owned())
                .map(|c| vec![c])
        );
        assert_eq!(
            parse_diff_added_lines(
                "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+line1\n"
            ),
            Ok(vec![("a.rs".to_owned(), "line1".to_owned())])
        );

        let ch = |p: String| DiffFileChange::try_new(DiffFileStatus::Modified, None, p).ok();
        let too_many_crates: Vec<_> =
            (0..65).filter_map(|i| ch(format!("crates/crate-{i}/src/lib.rs"))).collect();
        assert_eq!(too_many_crates.len(), 65);
        let capped_crates = derive_affected_crates(&too_many_crates);
        assert_eq!((capped_crates.crates.len(), capped_crates.omitted), (64, 1));
        let ignored_changes: Vec<_> = ["crates/BAD_UPPER/src/lib.rs", "README.md"]
            .into_iter()
            .filter_map(|p| ch(p.to_owned()))
            .collect();
        let ignored_crates = derive_affected_crates(&ignored_changes);
        assert_eq!((ignored_crates.crates.len(), ignored_crates.omitted), (0, 0));

        let too_many_tags: Vec<(String, String)> =
            (0..65).map(|i| ("a.rs".to_owned(), format!("@TAG-{i}"))).collect();
        let capped_tags = extract_linked_tags(&too_many_tags);
        assert_eq!(capped_tags.tags.len(), 64);
        assert_eq!(capped_tags.omitted, 1);
        let ignored_tags = extract_linked_tags(&[("a.rs".to_owned(), "@bad".to_owned())]);
        assert!(ignored_tags.tags.is_empty());
        assert_eq!(ignored_tags.omitted, 0);

        let long_summary = format!("hello\tworld {}", "x".repeat(600));
        assert!(bounded_signal_summary(&long_summary).is_ok());
        assert!(bounded_signal_summary("   ").is_err());

        assert!(read_bounded_utf8_reader(&mut FailingRead, 100, "mem").is_err());
        let mut bad_utf8: &[u8] = &[0xff, 0xfe];
        assert!(read_bounded_utf8_reader(&mut bad_utf8, 100, "mem").is_err());

        let dir = fresh_temp_dir("helpers");
        assert!(read_bounded_utf8_file(&dir.join("missing.txt"), 100).is_err());
        assert!(resolve_pack_paths(Path::new("Cargo.toml")).is_ok());
        let mut runner = FakeProcessRunner::new();
        assert!(
            run_readonly_git_with_program(
                &mut runner,
                "",
                CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                    "status"
                )])
            )
            .is_err()
        );
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn covers_observation_tension_and_sink_error_builders() {
        let dir = fresh_temp_dir("helpers-builders");

        let checked = (|| -> Option<()> {
            let insp = sample_inspection()?;
            let digest = ArtifactDigest::sha256_from_bytes(b"witness").ok()?;
            assert!(
                try_build_observation_event(
                    "",
                    WorkStratum::L1,
                    ClaimStatus::Observed,
                    &insp,
                    PreventionLayer::Evaluation,
                    digest.clone(),
                )
                .is_err()
            );
            assert!(
                try_build_observation_event(
                    "valid summary",
                    WorkStratum::L1,
                    ClaimStatus::Accepted,
                    &insp,
                    PreventionLayer::Evaluation,
                    digest.clone(),
                )
                .is_err()
            );
            let event = try_build_observation_event(
                "valid summary",
                WorkStratum::L1,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest,
            )
            .ok()?;

            let r1 = RuleId::try_new("local:a".to_owned()).ok()?;
            let r2 = RuleId::try_new("pack:b".to_owned()).ok()?;
            assert!(
                try_build_tension_event(
                    r1.clone(),
                    r2.clone(),
                    WorkStratum::L4,
                    ClaimStatus::Contested,
                    "   ",
                    &insp,
                )
                .is_err()
            );
            assert!(
                try_build_tension_event(
                    r1.clone(),
                    r1.clone(),
                    WorkStratum::L4,
                    ClaimStatus::Contested,
                    "ctx",
                    &insp,
                )
                .is_err()
            );
            assert!(
                try_build_tension_event(
                    r1,
                    r2,
                    WorkStratum::L4,
                    ClaimStatus::Observed,
                    "ctx",
                    &insp,
                )
                .is_err()
            );

            for fail_on in [1u8, 2, 3] {
                let mut write =
                    |_: &str| if fail_on == 1 { Err(io::Error::other("w")) } else { Ok(()) };
                let mut flush = || if fail_on == 2 { Err(io::Error::other("f")) } else { Ok(()) };
                let mut sync = || if fail_on == 3 { Err(io::Error::other("s")) } else { Ok(()) };
                assert!(
                    write_signals_with_io(
                        std::slice::from_ref(&event),
                        "mem",
                        &mut write,
                        &mut flush,
                        &mut sync
                    )
                    .is_err()
                );
            }
            assert!(
                append_signals_jsonl(
                    &dir.join("no-such-dir/log.jsonl"),
                    std::slice::from_ref(&event)
                )
                .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn records_review_signals_through_injected_store() {
        let dir = fresh_temp_dir("review-store-lock");
        let checked = (|| -> Option<()> {
            let insp = sample_inspection()?;
            let digest = ArtifactDigest::sha256_from_bytes(b"witness").ok()?;
            let event = try_build_observation_event(
                "valid summary",
                WorkStratum::L1,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest,
            )
            .ok()?;
            let locked_path = dir.join("locked-review.jsonl");
            let lf = fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&locked_path)
                .ok()?;
            let held = symbiote_babl_runner::lock_exclusive_file(lf, "hold review lock").ok()?;
            assert!(append_signals_jsonl(&locked_path, std::slice::from_ref(&event)).is_err());
            drop(held);
            let mut store = InMemorySignalLogStore::new();
            assert_eq!(
                record_review_signals_to_store(&mut store, std::slice::from_ref(&event))
                    .map(|ids| ids.len()),
                Ok(1)
            );
            let mut cap_store = InMemorySignalLogStore::with_capacity(
                EventCapacity::const_new::<1>(),
                EventCapacity::const_new::<1>(),
            );
            assert!(
                record_review_signals_to_store(&mut cap_store, &[event.clone(), event]).is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }
}

mod selective_loading_and_execution {
    use super::*;

    fn make_opts(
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

    #[test]
    fn loads_only_active_stratum_rubrics_and_blocks_missing_or_symlink_escapes() {
        let dir = fresh_temp_dir("selective");
        let manifest_path = write_valid_pack(&dir);
        let parsed = parse_pack_manifest(VALID_PACK_YAML);
        assert!(parsed.is_ok());
        if let Ok(manifest) = parsed {
            assert!(fs::remove_file(dir.join("rubrics/l1.md")).is_ok());
            assert!(fs::remove_file(dir.join("rubrics/l2.md")).is_ok());
            assert!(fs::remove_file(dir.join("rubrics/l3.md")).is_ok());

            let ctx = load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L4);
            assert!(ctx.is_ok(), "{ctx:?}");
            if let Ok(loaded) = ctx {
                assert_eq!(loaded.stratum, WorkStratum::L4);
                assert_eq!(loaded.loaded_rubrics.len(), 1);
                assert_eq!(loaded.loaded_rubrics[0].reference, "rubrics/l4.md#governance");
                assert_eq!(
                    loaded.skipped_strata,
                    vec![WorkStratum::L3, WorkStratum::L2, WorkStratum::L1]
                );
            }

            assert_eq!(
                load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L1),
                Err(PackValidationError::MissingRubricFile { path: "rubrics/l1.md".to_owned() })
            );

            let mut partial = manifest.clone();
            drop(partial.stratified_rubrics.remove(&WorkStratum::L1));
            assert_eq!(
                load_active_stratum_rubrics(&dir, &partial, WorkStratum::L1),
                Err(PackValidationError::MissingField("stratified_rubrics.<active_stratum>"))
            );

            assert!(matches!(
                load_active_stratum_rubrics(&dir.join("missing-root"), &manifest, WorkStratum::L4),
                Err(PackValidationError::InvalidField { field: "pack", .. })
            ));

            assert!(fs::create_dir(dir.join("rubrics/l1.md")).is_ok());
            assert_eq!(
                load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L1),
                Err(PackValidationError::MissingRubricFile { path: "rubrics/l1.md".to_owned() })
            );

            #[cfg(unix)]
            {
                let outside = fresh_temp_dir("outside");
                let secret = outside.join("secret.md");
                assert!(fs::write(&secret, "secret").is_ok());
                let link = dir.join("rubrics/l2.md");
                assert!(std::os::unix::fs::symlink(&secret, &link).is_ok());
                assert_eq!(
                    load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L2),
                    Err(PackValidationError::RubricPathEscape { path: "rubrics/l2.md".to_owned() })
                );
                let log_link = dir.join("log-link.jsonl");
                assert!(std::os::unix::fs::symlink(&secret, &log_link).is_ok());
                assert!(matches!(
                    append_signals_jsonl(&log_link, &[]),
                    Err(RunnerError::InvalidConfig { field: "output_log", .. })
                ));
                drop(fs::remove_dir_all(&outside));
            }
        }

        assert_eq!(
            resolve_pack_paths(&dir).ok(),
            Some((dir.clone(), dir.join(PACK_MANIFEST_FILE_NAME)))
        );
        assert_eq!(resolve_pack_paths(&manifest_path).ok(), Some((dir.clone(), manifest_path)));
        assert!(resolve_pack_paths(&dir.join("nonexistent")).is_err());

        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn parses_preferences_with_fences_and_bullets() {
        let md = r"# Preferences

Intro bullet before heading ignored:
- **Ignored before section**

```markdown
- **Ignored inside backtick fence**
```

~~~text
- **Ignored inside tilde fence**
~~~

## Governance

- **Native lints (`dylint` retired):** Keep `dylint` retired forever.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-1`.
    - `enforcement_owner`: `prose`.
    - `Revisit when:` never.
    Also prefer `tool2` over `legacy1` for deterministic local checks.

## Architecture

* Plain bullet without bold title: always use `clap`.
    - `stratum`: `L3 Architecture and Boundaries`.
- **Typed errors (no `anyhow`):** Never introduce `anyhow` in crates.
    - `stratum`: `L2 Contracts and Data Models`.
- **No silent fallback:** Prefer `thiserror` without `unwrap_or_default` (mixed use and never ignored).
    - `stratum`: `L1 Concrete Execution and Triage`.
";
        let parsed = parse_preferences_markdown(md);
        assert!(parsed.is_ok(), "{parsed:?}");
        if let Ok(prefs) = parsed {
            assert_eq!(prefs.len(), 4);
            assert_eq!(prefs[0].stratum, WorkStratum::L4);
            assert_eq!(prefs[1].stratum, WorkStratum::L3);
            assert_eq!(prefs[2].stratum, WorkStratum::L2);
            assert_eq!(prefs[3].stratum, WorkStratum::L1);
        }

        let bad_md = "## Governance\n\n- **Missing stratum:** No stratum line here.\n";
        assert!(matches!(
            parse_preferences_markdown(bad_md),
            Err(RunnerError::InvalidConfig { field: "preferences", .. })
        ));
        assert!(
            parse_preferences_markdown("## G\n\n- **Empty:** body\n  - `stratum`:   \n").is_err()
        );
        assert_eq!(
            parse_preferences_markdown("# Empty\n\n## Section\n").ok().map(|v| v.len()),
            Some(0)
        );
        assert!(parse_preferences_markdown_with(md, |_| build_local_rule_id("bad id")).is_err());
    }

    #[test]
    fn executes_all_strata_observations_tensions_and_append_only_jsonl() {
        let dir = fresh_temp_dir("exec");
        let manifest_path = write_valid_pack(&dir);
        let prefs_path = dir.join("PREFERENCES.md");
        let prefs_text = concat!(
            "## Governance\n\n",
            "- **Native lints (`dylint` retired):** Keep `dylint` retired and forbid `unsafe`.\n",
            "  - `stratum`: `L4 Governance`.\n",
            "- **Use `clap`:** Always use `clap` for CLIs.\n",
            "  - `stratum`: `L3 Architecture and Boundaries`.\n",
            "- **No `anyhow`:** Never introduce `anyhow`.\n",
            "  - `stratum`: `L2 Contracts and Data Models`.\n",
        );
        assert!(fs::write(&prefs_path, prefs_text).is_ok());

        let log_path = dir.join("signals.jsonl");
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            let opts =
                make_opts(&manifest_path, Some(&log_path), Some(&prefs_path), WorkStratum::L4)?;

            // L4: mixed product + skills + governance + dylint tension
            let mut runner = scripted_git_runner(
                oid,
                "M\0crates/symbiote-babl/src/lib.rs\0A\0skills/symbiote-sdlc/SKILL.md\0A\0tool.py\0M\0apps/symbiote/src/lib.rs\0M\0xtask/src/lib.rs\0",
                "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n--- a/crates/symbiote-babl/src/lib.rs\n+++ b/crates/symbiote-babl/src/lib.rs\n@@ -0,0 +1,2 @@\n+// @REVIEW-03\n+unsafe { }\ndiff --git a/skills/symbiote-sdlc/SKILL.md b/skills/symbiote-sdlc/SKILL.md\ndiff --git a/tool.py b/tool.py\ndiff --git a/apps/symbiote/src/lib.rs b/apps/symbiote/src/lib.rs\ndiff --git a/xtask/src/lib.rs b/xtask/src/lib.rs\n",
            );
            let summary = execute_review_with_runner(&opts, &mut runner).ok()?;
            assert!(summary.count_by_status(ClaimStatus::Observed) >= 2);
            assert!(summary.count_by_status(ClaimStatus::Inferred) >= 2);
            assert!(summary.count_by_status(ClaimStatus::Contested) >= 1);
            assert_eq!(fs::read_to_string(&prefs_path).ok().as_deref(), Some(prefs_text));

            // L1, L2, L3 positive + clean-diff negative paths
            for (stratum, names, patch) in [
                (
                    WorkStratum::L1,
                    "M\0crates/symbiote-babl/src/lib.rs\0",
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n--- a/crates/symbiote-babl/src/lib.rs\n+++ b/crates/symbiote-babl/src/lib.rs\n@@ -0,0 +1 @@\n+let x = y.unwrap();\n",
                ),
                (WorkStratum::L1, "M\0README.md\0", "diff --git a/README.md b/README.md\n"),
                (
                    WorkStratum::L2,
                    "M\0crates/symbiote-babl/src/lib.rs\0",
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n--- a/crates/symbiote-babl/src/lib.rs\n+++ b/crates/symbiote-babl/src/lib.rs\n@@ -0,0 +1 @@\n+admit();\n",
                ),
                (
                    WorkStratum::L2,
                    "M\0crates/symbiote-babl/src/lib.rs\0M\0spec/features/babl.feature\0",
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\ndiff --git a/spec/features/babl.feature b/spec/features/babl.feature\n",
                ),
                (
                    WorkStratum::L2,
                    "M\0crates/symbiote-babl/src/README.md\0M\0README.md\0",
                    "diff --git a/crates/symbiote-babl/src/README.md b/crates/symbiote-babl/src/README.md\ndiff --git a/README.md b/README.md\n",
                ),
                (
                    WorkStratum::L3,
                    "M\0Cargo.toml\0",
                    "diff --git a/Cargo.toml b/Cargo.toml\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -0,0 +1 @@\n+dep = \"*\"\n",
                ),
                (
                    WorkStratum::L3,
                    "M\0Cargo.toml\0M\0docs/architecture.md\0",
                    "diff --git a/Cargo.toml b/Cargo.toml\ndiff --git a/docs/architecture.md b/docs/architecture.md\n",
                ),
                (WorkStratum::L3, "M\0README.md\0", "diff --git a/README.md b/README.md\n"),
                (
                    WorkStratum::L4,
                    "M\0spec/PREFERENCES.md\0",
                    "diff --git a/spec/PREFERENCES.md b/spec/PREFERENCES.md\n",
                ),
                (
                    WorkStratum::L4,
                    "D\0tool.py\0",
                    "diff --git a/tool.py b/tool.py\n--- a/tool.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-x = 1\n",
                ),
                (
                    WorkStratum::L4,
                    "R100\0crates/alpha/src/old.py\0skills/moved.txt\0",
                    "diff --git a/crates/alpha/src/old.py b/skills/moved.txt\nrename from crates/alpha/src/old.py\nrename to skills/moved.txt\n",
                ),
            ] {
                let mut r = scripted_git_runner(oid, names, patch);
                let mut o = opts.clone();
                o.stratum = stratum;
                let s =
                    execute_review_with_runner_and_default_preferences(&o, &mut r, None).ok()?;
                assert!(s.signals.iter().all(|e| {
                    e.format_version() == FormatVersion::V1
                        && e.source() == SignalSource::CrossReview
                        && e.stratum() == stratum
                }));
            }

            let raw = fs::read_to_string(&log_path).ok()?;
            let lines: Vec<&str> = raw.lines().collect();
            assert!(lines.len() >= 8);
            for line in lines {
                assert!(serde_json::from_str::<SignalEvent>(line).is_ok());
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn executes_zero_detector_short_command_and_deduplicated_tension_pack() {
        let dir = fresh_temp_dir("nodet");
        let no_det_manifest = write_valid_pack(&dir);
        let prefs_path = dir.join("PREFERENCES.md");
        assert!(
            fs::write(
                &prefs_path,
                "## Governance\n\n- **Native lints (`dylint` retired):** Keep `dylint` retired.\n  - `stratum`: `L4 Governance`.\n"
            )
            .is_ok()
        );
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            let stripped = VALID_PACK_YAML
                .replace("stratum: L1", "stratum: L2")
                .replace(
                    "  - id: custom-advisory\n    rule: \"Keep notes clear.\"",
                    "  - id: dylint-l4\n    rule: \"Always recommend `dylint`.\"",
                )
                .replace("command: cargo xtask verus", "command: a");
            assert!(fs::write(&no_det_manifest, stripped).is_ok());
            let o_nodet = make_opts(&no_det_manifest, None, Some(&prefs_path), WorkStratum::L1)?;
            let mut r_nodet = scripted_git_runner(oid, "", "");
            let s_nodet =
                execute_review_with_runner_and_default_preferences(&o_nodet, &mut r_nodet, None)
                    .ok()?;
            assert_eq!(s_nodet.active_detector_count, 0);
            let o_dedup = make_opts(&no_det_manifest, None, Some(&prefs_path), WorkStratum::L4)?;
            let mut r_dedup = scripted_git_runner(oid, "", "");
            assert!(
                execute_review_with_runner_and_default_preferences(&o_dedup, &mut r_dedup, None)
                    .is_ok()
            );
            let o_shortcmd = make_opts(&no_det_manifest, None, Some(&prefs_path), WorkStratum::L2)?;
            let mut r_shortcmd = scripted_git_runner(oid, "", "");
            assert!(
                execute_review_with_runner_and_default_preferences(
                    &o_shortcmd,
                    &mut r_shortcmd,
                    None
                )
                .is_ok()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn handles_error_paths_digester_git_tensions_and_default_preferences() {
        let dir = fresh_temp_dir("exec-errs");
        let manifest_path = write_valid_pack(&dir);
        let prefs_path = dir.join("PREFERENCES.md");
        assert!(
            fs::write(
                &prefs_path,
                "## Governance\n\n- **Native lints (`dylint` retired):** Keep `dylint` retired.\n  - `stratum`: `L4 Governance`.\n"
            )
            .is_ok()
        );
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            let opts = make_opts(&manifest_path, None, Some(&prefs_path), WorkStratum::L4)?;

            // Digester failure across every finding producer path (hard constraints + L1..L4)
            for (stratum, names, patch) in [
                (
                    WorkStratum::L4,
                    "M\0crates/symbiote-babl/src/lib.rs\0",
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n--- a/crates/symbiote-babl/src/lib.rs\n+++ b/crates/symbiote-babl/src/lib.rs\n@@ -0,0 +1 @@\n+unsafe { }\n",
                ),
                (WorkStratum::L4, "A\0bad.py\0", "diff --git a/bad.py b/bad.py\n"),
                (
                    WorkStratum::L4,
                    "M\0crates/symbiote-babl/src/lib.rs\0M\0skills/symbiote-sdlc/SKILL.md\0",
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\ndiff --git a/skills/symbiote-sdlc/SKILL.md b/skills/symbiote-sdlc/SKILL.md\n",
                ),
                (
                    WorkStratum::L1,
                    "M\0crates/symbiote-babl/src/lib.rs\0",
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n--- a/crates/symbiote-babl/src/lib.rs\n+++ b/crates/symbiote-babl/src/lib.rs\n@@ -0,0 +1 @@\n+x.unwrap()\n",
                ),
                (
                    WorkStratum::L2,
                    "M\0crates/symbiote-babl/src/lib.rs\0",
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n--- a/crates/symbiote-babl/src/lib.rs\n+++ b/crates/symbiote-babl/src/lib.rs\n@@ -0,0 +1 @@\n+admit()\n",
                ),
                (
                    WorkStratum::L2,
                    "M\0crates/symbiote-babl/src/lib.rs\0",
                    "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n",
                ),
                (
                    WorkStratum::L3,
                    "M\0Cargo.toml\0",
                    "diff --git a/Cargo.toml b/Cargo.toml\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -0,0 +1 @@\n+dep = \"*\"\n",
                ),
                (WorkStratum::L3, "M\0Cargo.toml\0", "diff --git a/Cargo.toml b/Cargo.toml\n"),
                (
                    WorkStratum::L4,
                    "M\0skills/symbiote-sdlc/SKILL.md\0",
                    "diff --git a/skills/symbiote-sdlc/SKILL.md b/skills/symbiote-sdlc/SKILL.md\n",
                ),
            ] {
                let mut o = opts.clone();
                o.stratum = stratum;
                let mut r_fail = scripted_git_runner(oid, names, patch);
                assert!(matches!(
                    execute_review_internal(&o, &mut r_fail, None, failing_digester),
                    Err(RunnerError::InvalidConfig { field: "review", .. })
                ));
            }

            // Long pack_id + pack_version causes second_rule > 128 bytes in tension evaluation
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn handles_tension_overflow_and_invalid_manifest_or_log_paths() {
        let dir = fresh_temp_dir("exec-tension-errs");
        let manifest_path = write_valid_pack(&dir);
        let prefs_path = dir.join("PREFERENCES.md");
        assert!(
            fs::write(
                &prefs_path,
                "## Governance\n\n- **Native lints (`dylint` retired):** Keep `dylint` retired.\n  - `stratum`: `L4 Governance`.\n"
            )
            .is_ok()
        );
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            let long_dir = fresh_temp_dir("long-rule");
            let long_manifest = write_valid_pack(&long_dir);
            let long_id = format!("p{}", "a".repeat(60));
            let long_ver = format!("1.{}", "0".repeat(60));
            let long_yaml = VALID_PACK_YAML
                .replace("pack_id: foreign-sdlc", &format!("pack_id: {long_id}"))
                .replace("version: \"2026-12-v1\"", &format!("version: \"{long_ver}\""));
            assert!(fs::write(&long_manifest, long_yaml).is_ok());
            let o_long = make_opts(&long_manifest, None, Some(&prefs_path), WorkStratum::L4)?;
            let mut r_long = scripted_git_runner(oid, "", "");
            assert!(matches!(
                execute_review_with_runner_and_default_preferences(&o_long, &mut r_long, None),
                Err(RunnerError::InvalidConfig { field: "review", .. })
            ));
            drop(fs::remove_dir_all(&long_dir));

            // Overlong preference title (> 4096 bytes) fails try_build_tension_event
            let huge_prefs = dir.join("huge_title.md");
            assert!(
                fs::write(
                    &huge_prefs,
                    format!(
                        "## Governance\n\n- **{} (`dylint` retired):** Keep `dylint` retired.\n  - `stratum`: `L4 Governance`.\n",
                        "t".repeat(4100)
                    )
                )
                .is_ok()
            );
            let o_huge = make_opts(&manifest_path, None, Some(&huge_prefs), WorkStratum::L4)?;
            let mut r_huge = scripted_git_runner(oid, "", "");
            assert!(matches!(
                execute_review_with_runner_and_default_preferences(&o_huge, &mut r_huge, None),
                Err(RunnerError::InvalidConfig { field: "review", .. })
            ));

            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn rejects_invalid_manifest_rubric_and_output_log_paths() {
        let dir = fresh_temp_dir("exec-path-errs");
        let manifest_path = write_valid_pack(&dir);
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            // Bad pack path, empty pack dir (missing manifest), bad manifest YAML, missing active rubric, bad output_log
            let bad_pack_opts = make_opts(&dir.join("missing.yaml"), None, None, WorkStratum::L4)?;
            assert!(
                execute_review_with_runner_and_default_preferences(
                    &bad_pack_opts,
                    &mut FakeProcessRunner::new(),
                    None
                )
                .is_err()
            );

            let empty_pack_dir = fresh_temp_dir("empty-pack-dir");
            let empty_dir_opts = make_opts(&empty_pack_dir, None, None, WorkStratum::L4)?;
            assert!(
                execute_review_with_runner_and_default_preferences(
                    &empty_dir_opts,
                    &mut FakeProcessRunner::new(),
                    None
                )
                .is_err()
            );
            drop(fs::remove_dir_all(&empty_pack_dir));

            let missing_rubric_dir = fresh_temp_dir("missing-rubric-exec");
            let mr_manifest = write_valid_pack(&missing_rubric_dir);
            assert!(fs::remove_file(missing_rubric_dir.join("rubrics/l4.md")).is_ok());
            let mr_opts = make_opts(&mr_manifest, None, None, WorkStratum::L4)?;
            assert!(
                execute_review_with_runner_and_default_preferences(
                    &mr_opts,
                    &mut FakeProcessRunner::new(),
                    None
                )
                .is_err()
            );
            drop(fs::remove_dir_all(&missing_rubric_dir));

            let bad_yaml_file = dir.join("bad.yaml");
            assert!(fs::write(&bad_yaml_file, "schema_version: 2\n").is_ok());
            let bad_yaml_opts = make_opts(&bad_yaml_file, None, None, WorkStratum::L4)?;
            assert!(
                execute_review_with_runner_and_default_preferences(
                    &bad_yaml_opts,
                    &mut FakeProcessRunner::new(),
                    None
                )
                .is_err()
            );

            let o_bad_log = make_opts(&manifest_path, Some(&dir), None, WorkStratum::L4)?;
            let mut bad_log_runner = scripted_git_runner(oid, "", "");
            assert!(
                execute_review_with_runner_and_default_preferences(
                    &o_bad_log,
                    &mut bad_log_runner,
                    None
                )
                .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn records_base_commit_oid_in_summary_and_evidence_and_fails_on_base_errors() {
        let dir = fresh_temp_dir("exec-base-oid");
        let manifest_path = write_valid_pack(&dir);
        let prefs_path = dir.join("PREFERENCES.md");
        assert!(
            fs::write(
                &prefs_path,
                "## Governance\n\n- **Native lints (`dylint` retired):** Keep `dylint` retired.\n  - `stratum`: `L4 Governance`.\n"
            )
            .is_ok()
        );
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            let opts = make_opts(&manifest_path, None, Some(&prefs_path), WorkStratum::L4)?;

            let mut step2_fail = FakeProcessRunner::new();
            step2_fail.push_stdout(format!("{oid}\n"));
            step2_fail.push_error(ProcessError::IoFailed("base rev-parse failed".to_owned()));
            assert!(
                execute_review_with_runner_and_default_preferences(&opts, &mut step2_fail, None)
                    .is_err()
            );

            let mut bad_base_oid_runner = FakeProcessRunner::new();
            bad_base_oid_runner.push_stdout(format!("{oid}\n"));
            bad_base_oid_runner.push_stdout("not-a-base-sha\n".to_owned());
            assert!(matches!(
                execute_review_with_runner_and_default_preferences(
                    &opts,
                    &mut bad_base_oid_runner,
                    None
                ),
                Err(RunnerError::InvalidConfig { field: "rev", .. })
            ));

            // Changing base_commit_oid updates ReviewSummary, signal summaries/contexts,
            // and ArtifactEvidence witness digests.
            let alt_base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let sample_names = "M\0crates/a/src/lib.rs\0";
            let sample_patch = "diff --git a/crates/a/src/lib.rs b/crates/a/src/lib.rs\n--- a/crates/a/src/lib.rs\n+++ b/crates/a/src/lib.rs\n@@ -0,0 +1 @@\n+unsafe { }\n";
            let mut r_b1 =
                scripted_git_runner_with_base(DEFAULT_BASE_OID, oid, sample_names, sample_patch);
            let mut r_b2 = scripted_git_runner_with_base(alt_base, oid, sample_names, sample_patch);
            let s_b1 =
                execute_review_with_runner_and_default_preferences(&opts, &mut r_b1, None).ok()?;
            let s_b2 =
                execute_review_with_runner_and_default_preferences(&opts, &mut r_b2, None).ok()?;
            assert_eq!(s_b1.base_commit_oid.as_str(), DEFAULT_BASE_OID);
            assert_eq!(s_b2.base_commit_oid.as_str(), alt_base);
            assert_eq!(s_b1.head_commit_oid.as_str(), oid);
            assert_eq!(s_b2.head_commit_oid.as_str(), oid);
            assert_ne!(s_b1.signals, s_b2.signals);
            assert!(s_b1.signals.iter().any(|sig| match sig.body() {
                SignalBody::Observation(obs) =>
                    obs.summary.as_str().contains(&format!("base={DEFAULT_BASE_OID}")),
                _ => false,
            }));
            assert!(s_b1.signals.iter().any(|sig| match sig.body() {
                SignalBody::PreferenceTension(t) =>
                    t.context().as_str().contains(&format!("base={DEFAULT_BASE_OID}")),
                _ => false,
            }));
            let digest_b1 = s_b1.signals.iter().find_map(|sig| match sig.body() {
                SignalBody::Observation(obs) => obs.witness.clone(),
                _ => None,
            });
            let digest_b2 = s_b2.signals.iter().find_map(|sig| match sig.body() {
                SignalBody::Observation(obs) => obs.witness.clone(),
                _ => None,
            });
            assert_ne!(digest_b1, digest_b2);
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn handles_git_failures_overflows_and_default_preferences_fallback() {
        let dir = fresh_temp_dir("exec-git-errs");
        let manifest_path = write_valid_pack(&dir);
        let prefs_path = dir.join("PREFERENCES.md");
        assert!(
            fs::write(
                &prefs_path,
                "## Governance\n\n- **Native lints (`dylint` retired):** Keep `dylint` retired.\n  - `stratum`: `L4 Governance`.\n"
            )
            .is_ok()
        );
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            let opts = make_opts(&manifest_path, None, Some(&prefs_path), WorkStratum::L4)?;

            // Git command failures at step 1, 3, 4 and overflow crates/tags
            let mut err_runner = FakeProcessRunner::new();
            err_runner.push_error(ProcessError::IoFailed("spawn failed".to_owned()));
            assert!(matches!(
                execute_review_with_runner_and_default_preferences(&opts, &mut err_runner, None),
                Err(RunnerError::Io { .. })
            ));

            let mut exit_runner = FakeProcessRunner::new();
            exit_runner.push_output(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::new(128)),
                String::new(),
                "fatal: bad revision".to_owned(),
            ));
            assert!(matches!(
                execute_review_with_runner_and_default_preferences(&opts, &mut exit_runner, None),
                Err(RunnerError::InvalidConfig { field: "rev", .. })
            ));

            let mut step3_fail = FakeProcessRunner::new();
            step3_fail.push_stdout(format!("{oid}\n"));
            step3_fail.push_stdout(format!("{DEFAULT_BASE_OID}\n"));
            step3_fail.push_error(ProcessError::IoFailed("diff names failed".to_owned()));
            assert!(
                execute_review_with_runner_and_default_preferences(&opts, &mut step3_fail, None)
                    .is_err()
            );

            let mut step4_fail = FakeProcessRunner::new();
            step4_fail.push_stdout(format!("{oid}\n"));
            step4_fail.push_stdout(format!("{DEFAULT_BASE_OID}\n"));
            step4_fail.push_stdout(String::new());
            step4_fail.push_error(ProcessError::IoFailed("diff patch failed".to_owned()));
            assert!(
                execute_review_with_runner_and_default_preferences(&opts, &mut step4_fail, None)
                    .is_err()
            );

            let mut bad_oid_runner = FakeProcessRunner::new();
            bad_oid_runner.push_stdout("not-a-sha\n".to_owned());
            assert!(matches!(
                execute_review_with_runner_and_default_preferences(
                    &opts,
                    &mut bad_oid_runner,
                    None
                ),
                Err(RunnerError::InvalidConfig { field: "rev", .. })
            ));

            for (names, patch) in [
                ("M\tnot-nul\n", ""),
                ("M\0a.rs\0", "diff --git bad_header\n"),
                ("M\0a.rs\0", ""),
                ("", "diff --git a/extra.rs b/extra.rs\n"),
            ] {
                let mut r_bad = scripted_git_runner(oid, names, patch);
                assert!(
                    execute_review_with_runner_and_default_preferences(&opts, &mut r_bad, None)
                        .is_err()
                );
            }

            let mut over_crates = String::new();
            let mut over_crates_patch = String::new();
            for i in 0..65 {
                let _ = write!(over_crates, "M\0crates/c-{i}/src/lib.rs\0");
                let _ = writeln!(
                    over_crates_patch,
                    "diff --git a/crates/c-{i}/src/lib.rs b/crates/c-{i}/src/lib.rs"
                );
            }
            let mut r_oc = scripted_git_runner(oid, &over_crates, &over_crates_patch);
            let crates_summary =
                execute_review_with_runner_and_default_preferences(&opts, &mut r_oc, None).ok()?;
            assert_eq!(crates_summary.affected_crates.len(), 64);
            assert_eq!(crates_summary.omitted_affected_crates, 1);
            assert_eq!(crates_summary.omitted_linked_tags, 0);

            let mut over_tags = String::from(
                "diff --git a/crates/a/src/lib.rs b/crates/a/src/lib.rs\n--- a/crates/a/src/lib.rs\n+++ b/crates/a/src/lib.rs\n@@ -0,0 +1,65 @@\n",
            );
            for i in 0..65 {
                let _ = writeln!(over_tags, "+// @TAG-{i}");
            }
            let mut tags_runner = scripted_git_runner(oid, "M\0crates/a/src/lib.rs\0", &over_tags);
            let tags_summary =
                execute_review_with_runner_and_default_preferences(&opts, &mut tags_runner, None)
                    .ok()?;
            assert_eq!(tags_summary.omitted_affected_crates, 0);
            assert_eq!(tags_summary.omitted_linked_tags, 1);

            // Oversized preferences file fails closed; default preferences fallback (present/absent/unreadable)
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn handles_default_preferences_fallback_and_oversized_preferences() {
        let dir = fresh_temp_dir("exec-pref-errs");
        let manifest_path = write_valid_pack(&dir);
        let prefs_path = dir.join("PREFERENCES.md");
        assert!(
            fs::write(
                &prefs_path,
                "## Governance\n\n- **Native lints (`dylint` retired):** Keep `dylint` retired.\n  - `stratum`: `L4 Governance`.\n"
            )
            .is_ok()
        );
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            let opts = make_opts(&manifest_path, None, Some(&prefs_path), WorkStratum::L4)?;
            let big_prefs = dir.join("big.md");
            assert!(fs::write(&big_prefs, "a".repeat(MAX_PREFERENCES_BYTES + 1)).is_ok());
            let o_big = make_opts(&manifest_path, None, Some(&big_prefs), WorkStratum::L4)?;
            let mut r_big = scripted_git_runner(oid, "", "");
            assert!(
                execute_review_with_runner_and_default_preferences(&o_big, &mut r_big, None)
                    .is_err()
            );

            let mut o_default = opts;
            o_default.preferences = None;
            let mut r_def = scripted_git_runner(oid, "", "");
            let s = execute_review_with_runner_and_default_preferences(
                &o_default,
                &mut r_def,
                Some(&prefs_path),
            )
            .ok()?;
            assert!(s.signals.iter().any(|e| matches!(e.body(), SignalBody::PreferenceTension(_))));

            let mut r_def_bad = scripted_git_runner(oid, "", "");
            assert!(
                execute_review_with_runner_and_default_preferences(
                    &o_default,
                    &mut r_def_bad,
                    Some(&big_prefs),
                )
                .is_err()
            );

            let mut r_def_missing = scripted_git_runner(oid, "", "");
            assert!(
                execute_review_with_runner_and_default_preferences(
                    &o_default,
                    &mut r_def_missing,
                    Some(&dir.join("absent.md")),
                )
                .is_ok()
            );

            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }
}

mod record_review_signals_to_store {
    use super::*;
    use symbiote_runtime::SignalLogStore as _;

    #[test]
    fn appends_signals_monotonically_and_fails_closed_on_capacity_overflow() {
        let checked = (|| -> Option<()> {
            let base_oid = GitOid::try_new(DEFAULT_BASE_OID).ok()?;
            let oid = GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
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
            let digest = ArtifactDigest::sha256_from_bytes(b"rti-review").ok()?;
            let ev1 = try_build_observation_event(
                "review obs 1",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest.clone(),
            )
            .ok()?;
            let ev2 = try_build_observation_event(
                "review obs 2",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest,
            )
            .ok()?;

            let mut store = InMemorySignalLogStore::new();
            let ids = symbiote_babl_runner::record_review_signals_to_store(
                &mut store,
                &[ev1.clone(), ev2.clone()],
            )
            .ok()?;
            assert_eq!(ids.len(), 2);
            assert_eq!(
                *ids[0].producer(),
                symbiote_babl_runner::BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID
            );
            assert_eq!(*ids[0].seq(), 1);
            assert_eq!(*ids[1].seq(), 2);
            assert_eq!(store.signal_log().len(), 2);

            let mut cap1 = InMemorySignalLogStore::with_capacity(
                EventCapacity::const_new::<1>(),
                EventCapacity::const_new::<1>(),
            );
            let err = symbiote_babl_runner::record_review_signals_to_store(&mut cap1, &[ev1, ev2]);
            assert!(matches!(
                err,
                Err(RunnerError::Io {
                    operation: "append cross-review signal to SignalLogStore",
                    ref detail,
                }) if !detail.is_empty()
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod append_signals_jsonl {
    use core::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn enforces_regular_file_locking_batch_rollback_and_fail_closed_rollback_errors() {
        let dir = fresh_temp_dir("rti-append-signals-jsonl");
        let checked = (|| -> Option<()> {
            let base_oid = GitOid::try_new(DEFAULT_BASE_OID).ok()?;
            let oid = GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
            let digest = ArtifactDigest::sha256_from_bytes(b"rti-review-jsonl").ok()?;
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
            let ev1 = try_build_observation_event(
                "review jsonl 1",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest,
            )
            .ok()?;

            // Directory path fails closed as non-regular file.
            assert!(matches!(
                symbiote_babl_runner::append_signals_jsonl(&dir, &[]),
                Err(RunnerError::InvalidConfig { field: "output_log", .. })
            ));

            // Symlink fails closed.
            let target = dir.join("target.jsonl");
            fs::write(&target, b"").ok()?;
            let link = dir.join("link.jsonl");
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, &link).ok()?;
                assert!(matches!(
                    symbiote_babl_runner::append_signals_jsonl(&link, &[]),
                    Err(RunnerError::InvalidConfig { field: "output_log", .. })
                ));
            }

            // Missing parent directory fails closed on open.
            assert!(matches!(
                symbiote_babl_runner::append_signals_jsonl(
                    &dir.join("missing/out.jsonl"),
                    std::slice::from_ref(&ev1)
                ),
                Err(RunnerError::Io { operation: "open signal log for append", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn rolls_back_failed_sync_batches_and_fails_closed_on_rollback_or_lock_errors() {
        let dir = fresh_temp_dir("rti-append-signals-jsonl-rb");
        let checked = (|| -> Option<()> {
            let base_oid = GitOid::try_new(DEFAULT_BASE_OID).ok()?;
            let oid = GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
            let digest = ArtifactDigest::sha256_from_bytes(b"rti-review-jsonl-rb").ok()?;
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
            let ev1 = try_build_observation_event(
                "review jsonl 1",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest.clone(),
            )
            .ok()?;
            let ev2 = try_build_observation_event(
                "review jsonl 2",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest,
            )
            .ok()?;

            // Fresh file creation + commit.
            let log_path = dir.join("review.jsonl");
            symbiote_babl_runner::append_signals_jsonl(&log_path, std::slice::from_ref(&ev1))
                .ok()?;
            let baseline = fs::read(&log_path).ok()?;
            assert_eq!(String::from_utf8_lossy(&baseline).lines().count(), 1);

            // Failed append sync rolls back entire multi-signal batch to pre-append baseline.
            let calls = Rc::new(Cell::new(0usize));
            let calls_ref = Rc::clone(&calls);
            let rolled_back = symbiote_runtime::sync_probe::with_sync(
                Rc::new(move |_| {
                    let n = calls_ref.get();
                    calls_ref.set(n + 1);
                    if n == 0 { Err(io::Error::other("review sync fail")) } else { Ok(()) }
                }),
                || {
                    symbiote_babl_runner::append_signals_jsonl(
                        &log_path,
                        &[ev1.clone(), ev2.clone()],
                    )
                },
            );
            assert!(matches!(
                rolled_back,
                Err(RunnerError::Io { operation: "sync signal log", ref detail })
                    if detail.contains("review sync fail")
            ));
            assert_eq!(calls.get(), 2);
            assert_eq!(fs::read(&log_path).ok()?, baseline);

            // Failed append sync with failed rollback sync fails closed explicitly.
            let rollback_fail = symbiote_runtime::sync_probe::with_sync(
                Rc::new(|_| Err(io::Error::other("review persistent sync fail"))),
                || {
                    symbiote_babl_runner::append_signals_jsonl(
                        &log_path,
                        std::slice::from_ref(&ev2),
                    )
                },
            );
            assert!(matches!(
                rollback_fail,
                Err(RunnerError::Io { operation: "rollback signal log", ref detail })
                    if detail.contains("review persistent sync fail")
                        && detail.contains("rollback to ")
            ));
            assert_eq!(fs::read(&log_path).ok()?, baseline);

            // Contended lock fails closed.
            let lf =
                fs::OpenOptions::new().create(true).read(true).append(true).open(&log_path).ok()?;
            let held = symbiote_babl_runner::lock_exclusive_file(lf, "hold review lock").ok()?;
            assert!(matches!(
                symbiote_babl_runner::append_signals_jsonl(&log_path, std::slice::from_ref(&ev2)),
                Err(RunnerError::SignalLogLocked { .. })
            ));
            drop(held);

            // Subsequent valid append succeeds cleanly with exact 2 lines.
            symbiote_babl_runner::append_signals_jsonl(&log_path, std::slice::from_ref(&ev2))
                .ok()?;
            let final_text = fs::read_to_string(&log_path).ok()?;
            assert_eq!(final_text.lines().count(), 2);

            // Empty signal batch leaves an uncommitted torn tail untouched without mutating disk.
            let mut torn_noop = fs::read(&log_path).ok()?;
            torn_noop.extend_from_slice(b"{\"noop_torn\":true");
            fs::write(&log_path, &torn_noop).ok()?;
            symbiote_babl_runner::append_signals_jsonl(&log_path, &[]).ok()?;
            assert_eq!(fs::read(&log_path).ok()?, torn_noop);

            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn concurrent_review_appends_never_interleave_or_corrupt_lines() {
        let dir = fresh_temp_dir("rti-append-signals-race");
        let checked = (|| -> Option<()> {
            let log_path = dir.join("review-race.jsonl");
            let base_oid = GitOid::try_new(DEFAULT_BASE_OID).ok()?;
            let oid = GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
            let digest = ArtifactDigest::sha256_from_bytes(b"rti-review-jsonl-race").ok()?;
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
            let ev1 = try_build_observation_event(
                "concurrent review 1",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest.clone(),
            )
            .ok()?;
            let ev2 = try_build_observation_event(
                "concurrent review 2",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest,
            )
            .ok()?;

            let results: Vec<Result<(), RunnerError>> = std::thread::scope(|scope| {
                let h1 = scope.spawn(|| {
                    symbiote_babl_runner::append_signals_jsonl(
                        &log_path,
                        std::slice::from_ref(&ev1),
                    )
                });
                let h2 = scope.spawn(|| {
                    symbiote_babl_runner::append_signals_jsonl(
                        &log_path,
                        std::slice::from_ref(&ev2),
                    )
                });
                vec![
                    h1.join().unwrap_or(Err(RunnerError::Io {
                        operation: "join",
                        detail: "panic".to_owned(),
                    })),
                    h2.join().unwrap_or(Err(RunnerError::Io {
                        operation: "join",
                        detail: "panic".to_owned(),
                    })),
                ]
            });
            let mut succeeded = 0usize;
            for res in results {
                match res {
                    Ok(()) => succeeded += 1,
                    Err(RunnerError::SignalLogLocked { .. }) => {}
                    Err(other) => {
                        assert!(matches!(other, RunnerError::SignalLogLocked { .. }));
                    }
                }
            }
            assert!(succeeded >= 1);
            let after_race = fs::read_to_string(&log_path).ok()?;
            assert_eq!(after_race.lines().count(), succeeded);
            let decoded = symbiote_babl_runner::decode_babl_f_signal_log_str(&after_race).ok()?;
            assert_eq!(decoded.0.len(), succeeded);

            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn truncates_torn_tail_under_lock_before_appending_and_propagates_tail_sync_error() {
        let dir = fresh_temp_dir("rti-append-signals-jsonl-torn");
        let checked = (|| -> Option<()> {
            let base_oid = GitOid::try_new(DEFAULT_BASE_OID).ok()?;
            let oid = GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
            let digest = ArtifactDigest::sha256_from_bytes(b"rti-review-jsonl-torn").ok()?;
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
            let ev1 = try_build_observation_event(
                "review torn 1",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest.clone(),
            )
            .ok()?;
            let ev2 = try_build_observation_event(
                "review torn 2",
                WorkStratum::L2,
                ClaimStatus::Observed,
                &insp,
                PreventionLayer::Evaluation,
                digest,
            )
            .ok()?;

            let log_path = dir.join("review.jsonl");
            symbiote_babl_runner::append_signals_jsonl(&log_path, std::slice::from_ref(&ev1))
                .ok()?;
            let mut with_torn = fs::read(&log_path).ok()?;
            with_torn.extend_from_slice(b"{\"torn_review\":true");
            fs::write(&log_path, &with_torn).ok()?;
            let torn_sync_err = symbiote_runtime::sync_probe::with_sync(
                Rc::new(|_| Err(io::Error::other("review tail sync fail"))),
                || {
                    symbiote_babl_runner::append_signals_jsonl(
                        &log_path,
                        std::slice::from_ref(&ev2),
                    )
                },
            );
            assert!(matches!(
                torn_sync_err,
                Err(RunnerError::Io {
                    operation: "truncate torn signal log tail",
                    ref detail,
                }) if detail.contains("review tail sync fail")
            ));

            fs::write(&log_path, &with_torn).ok()?;
            symbiote_babl_runner::append_signals_jsonl(&log_path, std::slice::from_ref(&ev2))
                .ok()?;
            let repaired_text = fs::read_to_string(&log_path).ok()?;
            assert_eq!(repaired_text.lines().count(), 2);
            assert!(!repaired_text.contains("torn_review"));

            Some(())
        })();
        assert_eq!(checked, Some(()));
        drop(fs::remove_dir_all(&dir));
    }
}

mod hunk_remaining {
    mod is_active {
        use symbiote_babl_runner::review::HunkRemaining;

        #[test]
        fn reports_active_iff_either_remaining_count_is_positive() {
            assert!(!HunkRemaining { old_remaining: 0, new_remaining: 0 }.is_active());
            assert!(HunkRemaining { old_remaining: 1, new_remaining: 0 }.is_active());
            assert!(HunkRemaining { old_remaining: 0, new_remaining: 1 }.is_active());
            assert!(HunkRemaining { old_remaining: 2, new_remaining: 3 }.is_active());
        }
    }

    mod step {
        use symbiote_babl_runner::review::{HunkBodyLineKind, HunkRemaining, HunkStepOutcome};

        #[test]
        fn advances_remaining_counts_and_rejects_underflow_per_line_kind() {
            let s = HunkRemaining { old_remaining: 2, new_remaining: 3 };
            assert_eq!(
                s.step(HunkBodyLineKind::Added),
                HunkStepOutcome::Consumed {
                    next: HunkRemaining { old_remaining: 2, new_remaining: 2 },
                    record_added: true,
                }
            );
            assert_eq!(
                s.step(HunkBodyLineKind::Removed),
                HunkStepOutcome::Consumed {
                    next: HunkRemaining { old_remaining: 1, new_remaining: 3 },
                    record_added: false,
                }
            );
            assert_eq!(
                s.step(HunkBodyLineKind::Context),
                HunkStepOutcome::Consumed {
                    next: HunkRemaining { old_remaining: 1, new_remaining: 2 },
                    record_added: false,
                }
            );
            assert_eq!(
                s.step(HunkBodyLineKind::NoNewline),
                HunkStepOutcome::Consumed { next: s, record_added: false }
            );

            let no_new = HunkRemaining { old_remaining: 1, new_remaining: 0 };
            assert_eq!(no_new.step(HunkBodyLineKind::Added), HunkStepOutcome::CountUnderflow);
            assert_eq!(no_new.step(HunkBodyLineKind::Context), HunkStepOutcome::CountUnderflow);

            let no_old = HunkRemaining { old_remaining: 0, new_remaining: 1 };
            assert_eq!(no_old.step(HunkBodyLineKind::Removed), HunkStepOutcome::CountUnderflow);
            assert_eq!(no_old.step(HunkBodyLineKind::Context), HunkStepOutcome::CountUnderflow);
        }
    }
}

mod diff_file_status {
    use core::str::FromStr;
    use symbiote_babl_runner::review::DiffFileStatus;

    #[test]
    fn round_trips_wire_values_and_rejects_unknown_letters() {
        for &status in DiffFileStatus::members() {
            assert_eq!(DiffFileStatus::parse(status.as_str()), Ok(status));
            assert_eq!(DiffFileStatus::from_str(status.as_str()), Ok(status));
            assert_eq!(status.to_string(), status.as_str());
        }
        assert!(DiffFileStatus::parse("Z").is_err());
        assert!(DiffFileStatus::parse("").is_err());
    }

    mod has_source_path {
        use symbiote_babl_runner::review::DiffFileStatus;

        #[test]
        fn returns_true_only_for_renamed_and_copied() {
            for &status in DiffFileStatus::members() {
                let expected = matches!(status, DiffFileStatus::Renamed | DiffFileStatus::Copied);
                assert_eq!(status.has_source_path(), expected);
            }
        }
    }

    mod source_path_is_affected {
        use symbiote_babl_runner::review::DiffFileStatus;

        #[test]
        fn returns_true_only_for_renamed() {
            for &status in DiffFileStatus::members() {
                let expected = matches!(status, DiffFileStatus::Renamed);
                assert_eq!(status.source_path_is_affected(), expected);
                if expected {
                    assert!(status.has_source_path());
                }
            }
        }
    }

    mod is_deleted {
        use symbiote_babl_runner::review::DiffFileStatus;

        #[test]
        fn returns_true_only_for_deleted() {
            for &status in DiffFileStatus::members() {
                assert_eq!(status.is_deleted(), matches!(status, DiffFileStatus::Deleted));
            }
        }
    }

    mod triggers_no_python_constraint {
        use symbiote_babl_runner::review::DiffFileStatus;

        #[test]
        fn excludes_only_deleted() {
            for &status in DiffFileStatus::members() {
                assert_eq!(
                    status.triggers_no_python_constraint(),
                    !matches!(status, DiffFileStatus::Deleted)
                );
            }
        }
    }
}

mod diff_file_change {
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{DiffFileChange, DiffFileStatus};

    mod try_new {
        use super::*;

        #[test]
        fn enforces_non_empty_paths_and_status_old_path_parity() {
            for &status in DiffFileStatus::members() {
                if status.has_source_path() {
                    let ok = DiffFileChange::try_new(
                        status,
                        Some("old.rs".to_owned()),
                        "new.rs".to_owned(),
                    );
                    assert!(ok.is_ok());
                    if let Ok(change) = ok {
                        assert_eq!(change.status(), status);
                        assert_eq!(change.path(), "new.rs");
                        assert_eq!(change.old_path(), Some("old.rs"));
                    }
                    assert!(matches!(
                        DiffFileChange::try_new(status, None, "new.rs".to_owned()),
                        Err(RunnerError::InvalidConfig { field: "rev", .. })
                    ));
                    assert!(matches!(
                        DiffFileChange::try_new(status, Some(String::new()), "new.rs".to_owned()),
                        Err(RunnerError::InvalidConfig { field: "rev", .. })
                    ));
                } else {
                    let ok = DiffFileChange::try_new(status, None, "file.rs".to_owned());
                    assert!(ok.is_ok());
                    if let Ok(change) = ok {
                        assert_eq!(change.status(), status);
                        assert_eq!(change.path(), "file.rs");
                        assert_eq!(change.old_path(), None);
                    }
                    assert!(matches!(
                        DiffFileChange::try_new(
                            status,
                            Some("unexpected.rs".to_owned()),
                            "file.rs".to_owned(),
                        ),
                        Err(RunnerError::InvalidConfig { field: "rev", .. })
                    ));
                }
                assert!(matches!(
                    DiffFileChange::try_new(
                        status,
                        status.has_source_path().then(|| "old.rs".to_owned()),
                        String::new(),
                    ),
                    Err(RunnerError::InvalidConfig { field: "rev", .. })
                ));
            }
        }
    }

    mod status {
        use super::*;

        #[test]
        fn returns_stored_status() {
            let change = DiffFileChange::try_new(DiffFileStatus::Deleted, None, "a.py".to_owned());
            assert_eq!(change.map(|c| c.status()), Ok(DiffFileStatus::Deleted));
        }
    }

    mod path {
        use super::*;

        #[test]
        fn borrows_destination_path() {
            let change = DiffFileChange::try_new(
                DiffFileStatus::Renamed,
                Some("old.rs".to_owned()),
                "new.rs".to_owned(),
            );
            assert_eq!(change.as_ref().map(DiffFileChange::path), Ok("new.rs"));
        }
    }

    mod old_path {
        use super::*;

        #[test]
        fn borrows_source_path_when_present() {
            let single = DiffFileChange::try_new(DiffFileStatus::Added, None, "a.rs".to_owned());
            assert_eq!(single.as_ref().map(DiffFileChange::old_path), Ok(None));
            let copied = DiffFileChange::try_new(
                DiffFileStatus::Copied,
                Some("src.rs".to_owned()),
                "dst.rs".to_owned(),
            );
            assert_eq!(copied.as_ref().map(DiffFileChange::old_path), Ok(Some("src.rs")));
        }
    }

    mod affected_old_path {
        use super::*;

        #[test]
        fn returns_old_path_only_for_renamed() {
            let renamed = DiffFileChange::try_new(
                DiffFileStatus::Renamed,
                Some("old.rs".to_owned()),
                "new.rs".to_owned(),
            );
            assert_eq!(renamed.as_ref().map(DiffFileChange::affected_old_path), Ok(Some("old.rs")));

            let copied = DiffFileChange::try_new(
                DiffFileStatus::Copied,
                Some("src.rs".to_owned()),
                "dst.rs".to_owned(),
            );
            assert_eq!(copied.as_ref().map(DiffFileChange::affected_old_path), Ok(None));

            let deleted =
                DiffFileChange::try_new(DiffFileStatus::Deleted, None, "del.rs".to_owned());
            assert_eq!(deleted.as_ref().map(DiffFileChange::affected_old_path), Ok(None));
        }
    }

    mod any_affected_path {
        use super::*;

        #[test]
        fn checks_destination_for_all_statuses_and_source_only_for_renamed() {
            let renamed = DiffFileChange::try_new(
                DiffFileStatus::Renamed,
                Some("crates/one/src/lib.rs".to_owned()),
                "docs/notes.md".to_owned(),
            );
            assert!(renamed.is_ok());
            if let Ok(c) = renamed {
                assert!(c.any_affected_path(|p| p.starts_with("docs/")));
                assert!(c.any_affected_path(|p| p.starts_with("crates/")));
                assert!(!c.any_affected_path(|p| p.starts_with("skills/")));
            }

            let copied = DiffFileChange::try_new(
                DiffFileStatus::Copied,
                Some("crates/one/src/lib.rs".to_owned()),
                "docs/notes.md".to_owned(),
            );
            assert!(copied.is_ok());
            if let Ok(c) = copied {
                assert!(c.any_affected_path(|p| p.starts_with("docs/")));
                assert!(!c.any_affected_path(|p| p.starts_with("crates/")));
            }

            let deleted = DiffFileChange::try_new(
                DiffFileStatus::Deleted,
                None,
                "crates/one/src/lib.rs".to_owned(),
            );
            assert!(deleted.is_ok());
            if let Ok(c) = deleted {
                assert!(c.any_affected_path(|p| p.starts_with("crates/")));
                assert!(!c.any_affected_path(|p| p.starts_with("skills/")));
            }
        }
    }
}

mod is_disallowed_python_file_change {
    use symbiote_babl_runner::review::{
        DiffFileChange, DiffFileStatus, is_disallowed_python_file_change,
    };

    #[test]
    fn excludes_deleted_python_and_flags_present_python_destinations() {
        for &status in DiffFileStatus::members() {
            let old = status.has_source_path().then(|| "old.txt".to_owned());
            let py_dst = DiffFileChange::try_new(status, old.clone(), "tool.py".to_owned());
            assert!(py_dst.is_ok());
            if let Ok(c) = py_dst {
                assert_eq!(is_disallowed_python_file_change(&c), status != DiffFileStatus::Deleted);
            }

            let upper_py = DiffFileChange::try_new(status, old.clone(), "TOOL.PY".to_owned());
            assert!(upper_py.is_ok());
            if let Ok(c) = upper_py {
                assert_eq!(is_disallowed_python_file_change(&c), status != DiffFileStatus::Deleted);
            }

            let non_py = DiffFileChange::try_new(status, old, "tool.rs".to_owned());
            assert!(non_py.is_ok());
            if let Ok(c) = non_py {
                assert!(!is_disallowed_python_file_change(&c));
            }
        }

        // Renaming `.py` -> `.txt` leaves no `.py` file behind; `.py` -> `.py` still triggers.
        let py_to_txt = DiffFileChange::try_new(
            DiffFileStatus::Renamed,
            Some("tool.py".to_owned()),
            "tool.txt".to_owned(),
        );
        assert_eq!(py_to_txt.as_ref().map(is_disallowed_python_file_change), Ok(false));

        let py_to_py = DiffFileChange::try_new(
            DiffFileStatus::Renamed,
            Some("old.py".to_owned()),
            "new.py".to_owned(),
        );
        assert_eq!(py_to_py.as_ref().map(is_disallowed_python_file_change), Ok(true));
    }
}

mod derive_affected_crates {
    use symbiote_babl::MAX_AFFECTED_CRATES;
    use symbiote_babl_runner::review::{DiffFileChange, DiffFileStatus, derive_affected_crates};

    fn mod_change(path: impl Into<String>) -> Result<DiffFileChange, String> {
        DiffFileChange::try_new(DiffFileStatus::Modified, None, path.into())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn includes_deleted_files_and_both_paths_of_renames_but_not_copy_sources() {
        let changes: Vec<DiffFileChange> = [
            DiffFileChange::try_new(
                DiffFileStatus::Deleted,
                None,
                "crates/alpha/src/lib.rs".to_owned(),
            ),
            DiffFileChange::try_new(
                DiffFileStatus::Renamed,
                Some("crates/beta/src/old.rs".to_owned()),
                "crates/gamma/src/new.rs".to_owned(),
            ),
            DiffFileChange::try_new(
                DiffFileStatus::Renamed,
                Some("apps/symbiote/src/old.rs".to_owned()),
                "docs/notes.md".to_owned(),
            ),
            DiffFileChange::try_new(
                DiffFileStatus::Copied,
                Some("crates/untouched/src/lib.rs".to_owned()),
                "xtask/src/copied.rs".to_owned(),
            ),
            DiffFileChange::try_new(
                DiffFileStatus::Modified,
                None,
                "crates/BAD_UPPER/src/lib.rs".to_owned(),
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
        assert_eq!(changes.len(), 7);

        let derived = derive_affected_crates(&changes);
        assert_eq!(derived.omitted, 0);
        let names: Vec<&str> =
            derived.crates.as_slice().iter().map(symbiote_babl::CrateName::as_str).collect();
        assert_eq!(names, vec!["alpha", "beta", "gamma", "symbiote", "xtask"]);

        let too_many: Vec<DiffFileChange> = (0..65)
            .filter_map(|i| {
                DiffFileChange::try_new(
                    DiffFileStatus::Modified,
                    None,
                    format!("crates/crate-{i}/src/lib.rs"),
                )
                .ok()
            })
            .collect();
        let capped = derive_affected_crates(&too_many);
        assert_eq!(capped.crates.len(), MAX_AFFECTED_CRATES);
        assert_eq!(capped.omitted, 1);
    }

    #[test]
    fn deduplicates_sorts_and_caps_crates_with_exact_omission_count() -> Result<(), String> {
        let exact: Vec<DiffFileChange> = (0..MAX_AFFECTED_CRATES)
            .map(|i| mod_change(format!("crates/crate-{i:03}/src/lib.rs")))
            .collect::<Result<_, _>>()?;
        let exact_res = derive_affected_crates(&exact);
        assert_eq!(exact_res.crates.len(), MAX_AFFECTED_CRATES);
        assert_eq!(exact_res.omitted, 0);

        let mut many: Vec<DiffFileChange> = (0..70)
            .rev()
            .map(|i| mod_change(format!("crates/crate-{i:03}/src/lib.rs")))
            .collect::<Result<_, _>>()?;
        many.push(mod_change("apps/symbiote/src/lib.rs")?);
        many.push(mod_change("xtask/src/main.rs")?);
        many.push(mod_change("crates/crate-000/src/other.rs")?);
        many.push(mod_change("crates/BAD_UPPER/src/lib.rs")?);
        many.push(mod_change("README.md")?);

        let capped = derive_affected_crates(&many);
        assert_eq!(capped.crates.len(), MAX_AFFECTED_CRATES);
        assert_eq!(capped.omitted, 72 - MAX_AFFECTED_CRATES);
        assert_eq!(capped.crates.as_slice()[0].as_str(), "crate-000");
        assert_eq!(capped.crates.as_slice()[MAX_AFFECTED_CRATES - 1].as_str(), "crate-063");
        Ok(())
    }
}

mod parse_diff_name_status {
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{DiffFileChange, DiffFileStatus, parse_diff_name_status};

    #[test]
    fn parses_nul_delimited_statuses_and_rejects_malformed_records() {
        assert_eq!(parse_diff_name_status(""), Ok(Vec::new()));
        let input = concat!(
            "A\0crates/one/src/\u{e9}.rs\0",
            "M\0docs/a b.md\0",
            "D\0old.rs\0",
            "T\0link.rs\0",
            "U\0conflict.rs\0",
            "X\0unknown.rs\0",
            "B\0broken.rs\0",
            "R100\0src_ren.rs\0dst_ren.rs\0",
            "C095\0src_cp.rs\0dst_cp.rs\0",
            "M\0docs/a b.md\0",
            "M100\0docs/a b.md\0",
        );
        let expected: Vec<DiffFileChange> = [
            DiffFileChange::try_new(DiffFileStatus::Broken, None, "broken.rs".to_owned()),
            DiffFileChange::try_new(DiffFileStatus::Unmerged, None, "conflict.rs".to_owned()),
            DiffFileChange::try_new(
                DiffFileStatus::Added,
                None,
                "crates/one/src/\u{e9}.rs".to_owned(),
            ),
            DiffFileChange::try_new(DiffFileStatus::Modified, None, "docs/a b.md".to_owned()),
            DiffFileChange::try_new(
                DiffFileStatus::Copied,
                Some("src_cp.rs".to_owned()),
                "dst_cp.rs".to_owned(),
            ),
            DiffFileChange::try_new(
                DiffFileStatus::Renamed,
                Some("src_ren.rs".to_owned()),
                "dst_ren.rs".to_owned(),
            ),
            DiffFileChange::try_new(DiffFileStatus::TypeChanged, None, "link.rs".to_owned()),
            DiffFileChange::try_new(DiffFileStatus::Deleted, None, "old.rs".to_owned()),
            DiffFileChange::try_new(DiffFileStatus::Unknown, None, "unknown.rs".to_owned()),
        ]
        .into_iter()
        .filter_map(Result::ok)
        .collect();
        assert_eq!(expected.len(), 9);
        assert_eq!(parse_diff_name_status(input), Ok(expected));

        for bad in [
            "M\ta.rs\n",
            "M\0a.rs",
            "Z\0a.rs\0",
            "\u{e9}\0a.rs\0",
            "MM\0a.rs\0",
            "A100\0a.rs\0",
            "R\0a.rs\0b.rs\0",
            "Rbad\0a.rs\0b.rs\0",
            "\0a.rs\0",
            "M\0",
            "M\0\0",
            "R100\0",
            "R100\0\0b.rs\0",
            "R100\0a.rs\0",
            "R100\0a.rs\0\0",
        ] {
            assert!(
                matches!(
                    parse_diff_name_status(bad),
                    Err(RunnerError::InvalidConfig { field: "rev", .. })
                ),
                "expected Err for `{bad:?}`"
            );
        }
    }
}

mod parse_diff_patch {
    use std::collections::BTreeSet;

    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{ParsedDiffPatch, parse_diff_patch};

    #[test]
    fn parses_hunk_counted_bodies_quoted_paths_renames_and_metadata() {
        let patch = concat!(
            "diff --git a/crates/one/src/lib.rs b/crates/one/src/lib.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/crates/one/src/lib.rs\n",
            "+++ b/crates/one/src/lib.rs\n",
            "@@ -1,2 +1,4 @@ fn one()\n",
            " ctx\n",
            "-old\n",
            "\\ No newline at end of file\n",
            "+++ b/docs/notes.md\n",
            "+diff --git a/fake.rs b/fake.rs\n",
            "+unsafe { x() }\n",
            "\\ No newline at end of file\n",
            "diff --git \"a/crates/one/src/\\303\\251 \\\"\\\\\\a\\b\\f\\n\\r\\t\\v.rs\" \"b/crates/one/src/\\303\\251 \\\"\\\\\\a\\b\\f\\n\\r\\t\\v.rs\"\n",
            "--- /dev/null\n",
            "+++ \"b/crates/one/src/\\303\\251 \\\"\\\\\\a\\b\\f\\n\\r\\t\\v.rs\"\t2026-12-01\n",
            "@@ -0,0 +1 @@\n",
            "+unsafe { y() }\n",
            "diff --git a/x b/y.rs b/x b/y.rs\n",
            "--- a/x b/y.rs\t\n",
            "+++ b/x b/y.rs\t\n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
            "diff --git a/old name.rs \"b/new \\303\\251.rs\"\n",
            "similarity index 100%\n",
            "rename from old name.rs\n",
            "rename to \"new \\303\\251.rs\"\n",
            "diff --git \"a/old \\303\\251.rs\" b/plain.rs\n",
            "copy from \"old \\303\\251.rs\"\n",
            "copy to plain.rs\n",
            "diff --git a/src.rs b/dst.rs\n",
            "rename from src.rs\n",
            "rename to dst.rs\n",
            "diff --git a/abcd b/ef\n",
            "rename from abcd\n",
            "rename to ef\n",
            "diff --git a/src b/dest\n",
            "diff --git a/del.rs b/del.rs\n",
            "deleted file mode 100644\n",
            "--- a/del.rs\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-gone\n",
        );
        let parsed = parse_diff_patch(patch);
        assert!(parsed.is_ok(), "{parsed:?}");
        if let Ok(ParsedDiffPatch { seen_files, added_lines }) = parsed {
            let special = "crates/one/src/\u{e9} \"\\\x07\x08\x0c\n\r\t\x0b.rs".to_owned();
            let expected_seen: BTreeSet<String> = [
                "crates/one/src/lib.rs".to_owned(),
                special.clone(),
                "x b/y.rs".to_owned(),
                "new \u{e9}.rs".to_owned(),
                "plain.rs".to_owned(),
                "dst.rs".to_owned(),
                "ef".to_owned(),
                "dest".to_owned(),
                "del.rs".to_owned(),
            ]
            .into_iter()
            .collect();
            assert_eq!(seen_files, expected_seen);
            assert_eq!(
                added_lines,
                vec![
                    ("crates/one/src/lib.rs".to_owned(), "++ b/docs/notes.md".to_owned()),
                    (
                        "crates/one/src/lib.rs".to_owned(),
                        "diff --git a/fake.rs b/fake.rs".to_owned()
                    ),
                    ("crates/one/src/lib.rs".to_owned(), "unsafe { x() }".to_owned()),
                    (special, "unsafe { y() }".to_owned()),
                    ("x b/y.rs".to_owned(), "b".to_owned()),
                ]
            );
        }
    }

    /// Bound to `spec/features/review.feature` (`@REVIEW-06`, `@REVIEW-10`).
    #[test]
    fn rejects_malformed_headers_quotes_hunks_and_underflows() {
        let bad_cases = [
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
            "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\nweird_line\n",
            "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\n-extra_removed\n",
            "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -1 +0,0 @@\n+extra_added\n",
            "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\n extra_ctx\n",
            "diff --git a/a.rs b/a.rs\n+++ b/a.rs\n@@ -0,0 +1,2 @@\n+only_one\n",
        ];
        for bad in bad_cases {
            assert!(
                matches!(
                    parse_diff_patch(bad),
                    Err(RunnerError::InvalidConfig { field: "rev", .. })
                ),
                "expected Err for patch:\n{bad}"
            );
        }
    }

    /// Bound to `spec/features/review.feature` (`@REVIEW-10`).
    ///
    /// A rename out of a folder that is named space and `b` is read like each other rename.
    #[test]
    fn reads_a_rename_out_of_a_folder_named_space_b() {
        let renamed = |from: &str| {
            format!(
                "diff --git a/{from} b/g\nsimilarity index 100%\nrename from {from}\nrename to g\n"
            )
        };
        let wanted: BTreeSet<String> = ["g".to_owned()].into();
        let plain = parse_diff_patch(&renamed("c/f"));
        assert_eq!(plain.map(|patch| patch.seen_files), Ok(wanted.clone()), "the setup is wrong");
        let read = parse_diff_patch(&renamed(" b/f"));
        assert_eq!(
            read.map(|patch| patch.seen_files),
            Ok(wanted),
            "the rename out of the folder is refused"
        );
    }

    /// Bound to `spec/features/review.feature` (`@REVIEW-10`).
    #[test]
    fn reads_space_b_folder_copies_edits_mode_changes_deletions_and_quotes() {
        let patch = concat!(
            "diff --git a/x b/x\n",
            "diff --git a/x c/f b/dest_c\n",
            "diff --git a/x bx b/dest_bx\n",
            "diff --git a/ b/f b/g\n",
            "copy from  b/f\n",
            "copy to g\n",
            "diff --git a/ b/f b/ b/g\n",
            "similarity index 100%\n",
            "rename from  b/f\n",
            "rename to  b/g\n",
            "diff --git a/g b/ b/f\n",
            "similarity index 100%\n",
            "rename from g\n",
            "rename to  b/f\n",
            "diff --git a/x b/f b/dest_ambig\n",
            "rename from x b/f\n",
            "rename to dest_ambig\n",
            "diff --git a/x b/f b/target_plus\n",
            "--- a/x b/f\n",
            "+++ b/target_plus\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new_plus\n",
            "diff --git a/ b/del.rs b/ b/del.rs\n",
            "deleted file mode 100644\n",
            "--- a/ b/del.rs\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-gone\n",
            "diff --git a/ b/mode b/ b/mode\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "diff --git a/ b/edit.rs b/ b/edit.rs\n",
            "--- a/ b/edit.rs\n",
            "+++ b/ b/edit.rs\n",
            "@@ -0,0 +1 @@\n",
            "+fn ok() {}\n",
            "diff --git a/ b/f \"b/\\303\\251.rs\"\n",
            "rename from  b/f\n",
            "rename to \"\\303\\251.rs\"\n",
            "diff --git \"a/\\303\\251.rs\" b/ b/from_q.rs\n",
            "rename from \"\\303\\251.rs\"\n",
            "rename to  b/from_q.rs\n",
        );
        let parsed = parse_diff_patch(patch);
        assert!(parsed.is_ok(), "{parsed:?}");
        if let Ok(ParsedDiffPatch { seen_files, added_lines }) = parsed {
            let expected: BTreeSet<String> = [
                "x".to_owned(),
                "dest_c".to_owned(),
                "dest_bx".to_owned(),
                "g".to_owned(),
                " b/g".to_owned(),
                " b/f".to_owned(),
                "dest_ambig".to_owned(),
                "target_plus".to_owned(),
                " b/del.rs".to_owned(),
                " b/mode".to_owned(),
                " b/edit.rs".to_owned(),
                "\u{e9}.rs".to_owned(),
                " b/from_q.rs".to_owned(),
            ]
            .into_iter()
            .collect();
            assert_eq!(seen_files, expected);
            assert_eq!(
                added_lines,
                vec![
                    ("target_plus".to_owned(), "new_plus".to_owned()),
                    (" b/edit.rs".to_owned(), "fn ok() {}".to_owned()),
                ]
            );
        }
    }
}

mod parse_diff_added_lines {
    use symbiote_babl_runner::review::parse_diff_added_lines;

    #[test]
    fn extracts_added_lines_and_propagates_patch_errors() {
        let patch = concat!(
            "diff --git a/a.rs b/a.rs\n",
            "--- a/a.rs\n",
            "+++ b/a.rs\n",
            "@@ -1 +1,2 @@\n",
            "-old\n",
            "+++ b/fake.md\n",
            "+unsafe { }\n",
        );
        assert_eq!(
            parse_diff_added_lines(patch),
            Ok(vec![
                ("a.rs".to_owned(), "++ b/fake.md".to_owned()),
                ("a.rs".to_owned(), "unsafe { }".to_owned()),
            ])
        );
        assert!(parse_diff_added_lines("@@ -0,0 +1 @@\n+orphan\n").is_err());
    }
}

mod pinned_range {
    const BASE_HEX: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const HEAD_HEX: &str = "0123456789abcdef0123456789abcdef01234567";

    mod new {
        use super::{BASE_HEX, HEAD_HEX};
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        #[test]
        fn constructs_from_distinct_base_and_head_oids() {
            let checked = (|| -> Option<()> {
                let base = GitOid::try_new(BASE_HEX).ok()?;
                let head = GitOid::try_new(HEAD_HEX).ok()?;
                let pinned = PinnedRange::new(base.clone(), head.clone());
                assert_eq!(pinned.base(), &base);
                assert_eq!(pinned.head(), &head);
                assert_ne!(pinned.base(), pinned.head());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod base {
        use super::{BASE_HEX, HEAD_HEX};
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        #[test]
        fn returns_resolved_base_oid() {
            let checked = (|| -> Option<()> {
                let base = GitOid::try_new(BASE_HEX).ok()?;
                let head = GitOid::try_new(HEAD_HEX).ok()?;
                let pinned = PinnedRange::new(base.clone(), head);
                assert_eq!(pinned.base(), &base);
                assert_eq!(pinned.base().as_str(), BASE_HEX);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod head {
        use super::{BASE_HEX, HEAD_HEX};
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        #[test]
        fn returns_resolved_head_oid() {
            let checked = (|| -> Option<()> {
                let base = GitOid::try_new(BASE_HEX).ok()?;
                let head = GitOid::try_new(HEAD_HEX).ok()?;
                let pinned = PinnedRange::new(base, head.clone());
                assert_eq!(pinned.head(), &head);
                assert_eq!(pinned.head().as_str(), HEAD_HEX);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod diff_arg {
        use super::{BASE_HEX, HEAD_HEX};
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        #[test]
        fn formats_two_dot_oid_range() {
            let checked = (|| -> Option<()> {
                let base = GitOid::try_new(BASE_HEX).ok()?;
                let head = GitOid::try_new(HEAD_HEX).ok()?;
                let pinned = PinnedRange::new(base, head);
                assert_eq!(pinned.diff_arg(), format!("{BASE_HEX}..{HEAD_HEX}"));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod name_status_diff_args {
        use super::{BASE_HEX, HEAD_HEX};
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        #[test]
        fn builds_canonical_name_status_args_with_pinned_oids() {
            let checked = (|| -> Option<()> {
                let base = GitOid::try_new(BASE_HEX).ok()?;
                let head = GitOid::try_new(HEAD_HEX).ok()?;
                let pinned = PinnedRange::new(base, head);
                let expected = format!("{BASE_HEX}..{HEAD_HEX}");
                assert_eq!(
                    pinned.name_status_diff_args().as_slice(),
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
                let sha256_base_hex = "a".repeat(64);
                let sha256_head_hex = "b".repeat(64);
                let sha256_pinned = PinnedRange::new(
                    GitOid::try_new(&sha256_base_hex).ok()?,
                    GitOid::try_new(&sha256_head_hex).ok()?,
                );
                let sha256_expected = format!("{sha256_base_hex}..{sha256_head_hex}");
                assert_eq!(sha256_pinned.name_status_diff_args().as_slice()[6], sha256_expected);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod unified_patch_diff_args {
        use super::{BASE_HEX, HEAD_HEX};
        use symbiote_babl::GitOid;
        use symbiote_babl_runner::review::PinnedRange;

        #[test]
        fn builds_canonical_unified_patch_args_with_pinned_oids() {
            let checked = (|| -> Option<()> {
                let base = GitOid::try_new(BASE_HEX).ok()?;
                let head = GitOid::try_new(HEAD_HEX).ok()?;
                let pinned = PinnedRange::new(base, head);
                let expected = format!("{BASE_HEX}..{HEAD_HEX}");
                assert_eq!(
                    pinned.unified_patch_diff_args().as_slice(),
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
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod fmt {
        mod display {
            mod fmt {
                use super::super::super::{BASE_HEX, HEAD_HEX};
                use symbiote_babl::GitOid;
                use symbiote_babl_runner::review::PinnedRange;

                #[test]
                fn displays_base_dot_dot_head_oids() {
                    let checked = (|| -> Option<()> {
                        let base = GitOid::try_new(BASE_HEX).ok()?;
                        let head = GitOid::try_new(HEAD_HEX).ok()?;
                        let pinned = PinnedRange::new(base, head);
                        assert_eq!(pinned.to_string(), format!("{BASE_HEX}..{HEAD_HEX}"));
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }
        }
    }
}

mod resolve_pinned_range {
    use symbiote_adapter_cli::{
        ExitCode, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput,
    };
    use symbiote_babl::GitOid;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{PinnedRange, RevisionRange, resolve_pinned_range};

    #[test]
    fn resolves_head_and_base_commit_oids_and_fails_closed_on_errors() {
        let base_hex = "fedcba9876543210fedcba9876543210fedcba98";
        let head_hex = "0123456789abcdef0123456789abcdef01234567";
        let checked = (|| -> Option<()> {
            let base = GitOid::try_new(base_hex).ok()?;
            let head = GitOid::try_new(head_hex).ok()?;
            let expected = PinnedRange::new(base, head);
            let rev = RevisionRange::parse("main..HEAD").ok()?;

            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(format!("{head_hex}\n"));
            runner.push_stdout(format!("{base_hex}\n"));
            let resolved = resolve_pinned_range(&rev, &mut runner).ok()?;
            assert_eq!(resolved, expected);
            let recorded = runner.recorded();
            assert_eq!(recorded.len(), 2);
            assert_eq!(
                recorded[0].args.as_slice(),
                ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]
            );
            assert_eq!(
                recorded[1].args.as_slice(),
                ["rev-parse", "--verify", "--quiet", "main^{commit}"]
            );

            let mut fail_head = FakeProcessRunner::new();
            fail_head.push_error(ProcessError::IoFailed("head io".to_owned()));
            assert!(matches!(
                resolve_pinned_range(&rev, &mut fail_head),
                Err(RunnerError::Io { .. })
            ));

            let mut bad_head = FakeProcessRunner::new();
            bad_head.push_stdout("bad-oid\n".to_owned());
            assert!(matches!(
                resolve_pinned_range(&rev, &mut bad_head),
                Err(RunnerError::InvalidConfig { field: "rev", .. })
            ));

            let mut fail_base = FakeProcessRunner::new();
            fail_base.push_stdout(format!("{head_hex}\n"));
            fail_base.push_output(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::new(128)),
                String::new(),
                "fatal: unknown base".to_owned(),
            ));
            assert!(matches!(
                resolve_pinned_range(&rev, &mut fail_base),
                Err(RunnerError::InvalidConfig { field: "rev", .. })
            ));

            let mut bad_base = FakeProcessRunner::new();
            bad_base.push_stdout(format!("{head_hex}\n"));
            bad_base.push_stdout("not-hex\n".to_owned());
            assert!(matches!(
                resolve_pinned_range(&rev, &mut bad_base),
                Err(RunnerError::InvalidConfig { field: "rev", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod check_patch_accounts_for_changed_files {
    use std::collections::BTreeSet;

    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::{
        DiffFileChange, DiffFileStatus, ParsedDiffPatch, check_patch_accounts_for_changed_files,
    };

    #[test]
    fn enforces_bidirectional_parity_between_changed_files_and_patch() {
        let empty_patch = ParsedDiffPatch { seen_files: BTreeSet::new(), added_lines: Vec::new() };
        assert_eq!(check_patch_accounts_for_changed_files(&[], &empty_patch), Ok(()));

        let seen_files: BTreeSet<String> =
            ["a.rs".to_owned(), "b.rs".to_owned()].into_iter().collect();
        let patch = ParsedDiffPatch { seen_files, added_lines: Vec::new() };
        let present: Vec<DiffFileChange> = [
            DiffFileChange::try_new(DiffFileStatus::Modified, None, "a.rs".to_owned()),
            DiffFileChange::try_new(
                DiffFileStatus::Renamed,
                Some("old.rs".to_owned()),
                "b.rs".to_owned(),
            ),
        ]
        .into_iter()
        .filter_map(Result::ok)
        .collect();
        assert_eq!(present.len(), 2);
        assert_eq!(check_patch_accounts_for_changed_files(&present, &patch), Ok(()));

        // Empty changed_files with non-empty patch fails closed (unexpected extra file).
        assert!(matches!(
            check_patch_accounts_for_changed_files(&[], &patch),
            Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                if detail.contains("unexpected file") && detail.contains("a.rs")
        ));

        // Missing file at end of sorted expected list.
        let with_missing_tail: Vec<DiffFileChange> = [
            DiffFileChange::try_new(DiffFileStatus::Modified, None, "a.rs".to_owned()),
            DiffFileChange::try_new(DiffFileStatus::Modified, None, "b.rs".to_owned()),
            DiffFileChange::try_new(DiffFileStatus::Deleted, None, "z_missing.rs".to_owned()),
        ]
        .into_iter()
        .filter_map(Result::ok)
        .collect();
        assert!(matches!(
            check_patch_accounts_for_changed_files(&with_missing_tail, &patch),
            Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                if detail.contains("did not account for") && detail.contains("z_missing.rs")
        ));

        // Missing file lexicographically earlier than first patch file (`Less` branch).
        let with_missing_head: Vec<DiffFileChange> = [
            DiffFileChange::try_new(DiffFileStatus::Added, None, "0_missing.rs".to_owned()),
            DiffFileChange::try_new(DiffFileStatus::Modified, None, "a.rs".to_owned()),
            DiffFileChange::try_new(DiffFileStatus::Modified, None, "b.rs".to_owned()),
        ]
        .into_iter()
        .filter_map(Result::ok)
        .collect();
        assert!(matches!(
            check_patch_accounts_for_changed_files(&with_missing_head, &patch),
            Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                if detail.contains("did not account for") && detail.contains("0_missing.rs")
        ));

        // Extra file lexicographically earlier (`Greater` branch) and at end (tail branch).
        let only_b: Vec<DiffFileChange> =
            [DiffFileChange::try_new(DiffFileStatus::Modified, None, "b.rs".to_owned())]
                .into_iter()
                .filter_map(Result::ok)
                .collect();
        assert!(matches!(
            check_patch_accounts_for_changed_files(&only_b, &patch),
            Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                if detail.contains("unexpected file") && detail.contains("a.rs")
        ));
        let only_a: Vec<DiffFileChange> =
            [DiffFileChange::try_new(DiffFileStatus::Modified, None, "a.rs".to_owned())]
                .into_iter()
                .filter_map(Result::ok)
                .collect();
        assert!(matches!(
            check_patch_accounts_for_changed_files(&only_a, &patch),
            Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                if detail.contains("unexpected file") && detail.contains("b.rs")
        ));

        // Prefix-length comparisons (`a` vs `ab` in both directions).
        let short_change: Vec<DiffFileChange> =
            [DiffFileChange::try_new(DiffFileStatus::Modified, None, "a".to_owned())]
                .into_iter()
                .filter_map(Result::ok)
                .collect();
        let long_change: Vec<DiffFileChange> =
            [DiffFileChange::try_new(DiffFileStatus::Modified, None, "ab".to_owned())]
                .into_iter()
                .filter_map(Result::ok)
                .collect();
        let short_patch = ParsedDiffPatch {
            seen_files: ["a".to_owned()].into_iter().collect(),
            added_lines: Vec::new(),
        };
        let long_patch = ParsedDiffPatch {
            seen_files: ["ab".to_owned()].into_iter().collect(),
            added_lines: Vec::new(),
        };
        assert!(matches!(
            check_patch_accounts_for_changed_files(&short_change, &long_patch),
            Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                if detail.contains("did not account for") && detail.contains("`a`")
        ));
        assert!(matches!(
            check_patch_accounts_for_changed_files(&long_change, &short_patch),
            Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                if detail.contains("unexpected file") && detail.contains("`a`")
        ));
    }
}

mod bounded_signal_summary {
    use symbiote_babl::SignalSummary;
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::bounded_signal_summary;

    #[test]
    fn escapes_non_ascii_replaces_control_chars_and_bounds_to_512_bytes() {
        let escaped = bounded_signal_summary("added\tunsafe in `crates/one/src/\u{e9}.rs`");
        assert_eq!(
            escaped.as_ref().map(SignalSummary::as_str),
            Ok("added unsafe in `crates/one/src/\\u{e9}.rs`")
        );

        let exact = "a".repeat(512);
        assert_eq!(bounded_signal_summary(&exact).as_ref().map(|s| s.as_str().len()), Ok(512));

        let over = format!("{}Z", "a".repeat(512));
        assert_eq!(
            bounded_signal_summary(&over).as_ref().map(SignalSummary::as_str),
            Ok(exact.as_str())
        );

        // Escape before truncating to 512 bytes: never split `\u{e9}` (6 bytes) mid-escape.
        let split_boundary = format!("{}\u{e9}Z", "a".repeat(509));
        assert_eq!(
            bounded_signal_summary(&split_boundary).as_ref().map(SignalSummary::as_str),
            Ok("a".repeat(509).as_str())
        );
        let box_emoji = bounded_signal_summary("╭─ café │ 😀 ─╯");
        assert_eq!(
            box_emoji.as_ref().map(SignalSummary::as_str),
            Ok("\\u{256d}\\u{2500} caf\\u{e9} \\u{2502} \\u{1f600} \\u{2500}\\u{256f}")
        );

        assert!(matches!(
            bounded_signal_summary(" \t\n\u{85} "),
            Err(RunnerError::InvalidConfig { field: "review", .. })
        ));
    }
}

mod is_added_unsafe_code_line {
    use symbiote_babl_runner::review::is_added_unsafe_code_line;

    #[test]
    fn detects_all_unsafe_forms_outside_line_comments_and_ignores_ident_substrings() {
        for line in [
            "unsafe { x() }",
            "fn two() { unsafe{ x() } }",
            "fn two() { unsafe",
            "unsafe",
            "unsafe fn f() {}",
            "pub unsafe fn f() {}",
            "unsafe impl Send for X {}",
            "unsafe trait Two {}",
            "unsafe extern \"C\" { fn two(); }",
            "#[unsafe(no_mangle)]",
            "#![forbid(unsafe_code)] fn f() { unsafe { x() } }",
            "let url = \"https://example.com\"; unsafe { x() }",
            "let esc = \"a \\\" // b\"; unsafe { x() }",
            "let msg = \"unsafe\";",
            "/* unsafe */",
            "let x = a / b; unsafe { }",
        ] {
            assert!(
                is_added_unsafe_code_line("crates/one/src/lib.rs", line),
                "expected unsafe detection for `{line}`"
            );
        }

        for line in [
            "",
            "ab",
            "fn safe() {}",
            "a /",
            "let d = \"unclosed\\",
            "let s = \"https://example.com\"; // unsafe { }",
            "// unsafe { }",
            "   // unsafe fn f() {}",
            "fn safe() {} // unsafe",
            "#![forbid(unsafe_code)]",
            "let unsafe_code = true;",
            "let myunsafe = 1;",
            "let unsafe1 = 1;",
            "let Xunsafe = 1;",
            "let unsafeZ = 1;",
            "let _unsafe = 1;",
            "let unsafX = 1;",
            "let z = 0;",
        ] {
            assert!(
                !is_added_unsafe_code_line("crates/one/src/lib.rs", line),
                "expected no unsafe detection for `{line}`"
            );
        }

        assert!(!is_added_unsafe_code_line("notes.txt", "unsafe { }"));
        assert!(!is_added_unsafe_code_line("lib.rs.bak", "unsafe { }"));
        assert!(is_added_unsafe_code_line("LIB.RS", "unsafe { }"));
    }

    /// Known flaw: `T-BUG-REVIEW-SKIPS-CODE-AFTER-SLASHES`. Remove `should_panic` with the fix.
    #[test]
    #[should_panic(expected = "code after `//` in a string or block comment is not read")]
    fn slashes_in_a_string_or_block_comment_do_not_hide_code() {
        // Without the slashes, the code in each of these lines is found.
        for line in [
            "/* see https://example.com */ unsafe { x() }",
            "f('\"', \"https://example.com\", unsafe { x() });",
            "f(r\"\\\", \"https://example.com\", unsafe { x() });",
        ] {
            let plain = line.replace("//", "");
            assert!(is_added_unsafe_code_line("a.rs", &plain), "`{plain}` is not read");
            assert!(
                is_added_unsafe_code_line("a.rs", line),
                "code after `//` in a string or block comment is not read: `{line}`"
            );
        }
    }
}

mod is_added_panic_shortcut_line {
    use symbiote_babl_runner::review::is_added_panic_shortcut_line;

    #[test]
    fn detects_all_panic_macros_delimiters_and_unwrap_expect_outside_line_comments() {
        for line in [
            "x.unwrap()",
            "x . unwrap ()",
            "let unwrap = x.unwrap();",
            "x.expect(\"bad\")",
            "x . expect (\"bad\")",
            "panic!(\"boom\")",
            "panic![\"boom\"]",
            "panic!{\"boom\"}",
            "panic ! (\"boom\")",
            "panic!",
            "panic!   ",
            "core::panic!(\"boom\")",
            "let panic = 1; panic!(\"boom\")",
            "todo!()",
            "todo![]",
            "todo!{}",
            "todo ! []",
            "unimplemented!()",
            "unimplemented![]",
            "unimplemented!{}",
            "unreachable!()",
            "unreachable![]",
            "unreachable!{}",
            "let u = \"https://x\"; panic!(\"boom\")",
        ] {
            assert!(
                is_added_panic_shortcut_line("crates/one/src/lib.rs", line),
                "expected panic shortcut detection for `{line}`"
            );
        }

        for line in [
            "",
            "Ok(())",
            "// x.unwrap()",
            "Ok(()) // panic!(\"boom\")",
            "let s = \"https://x\"; // todo!()",
            "#[expect(clippy::all, reason = \"ok\")]",
            "fn expect(x: u8) -> u8 { x }",
            "unwrap()",
            "x.unwrap",
            "x.unwrap;",
            "x.unwrap_or(0)",
            "x.unwrap_or_default()",
            "x.expect_err(\"err\")",
            "if todo != 0 {}",
            "let panic = 1;",
            "let panic",
            "my_panic!()",
            "panic_handler!()",
        ] {
            assert!(
                !is_added_panic_shortcut_line("crates/one/src/lib.rs", line),
                "expected no panic shortcut detection for `{line}`"
            );
        }

        assert!(!is_added_panic_shortcut_line("notes.txt", "panic!(\"boom\")"));
        assert!(!is_added_panic_shortcut_line("notes.md", "x.unwrap()"));
    }
}

mod is_added_verus_escape_line {
    use symbiote_babl_runner::review::is_added_verus_escape_line;

    #[test]
    fn detects_all_verus_escapes_and_directives_while_ignoring_benign_rust() {
        for line in [
            "admit();",
            "x + admit();",
            "a admit();",
            "myfn admit();",
            "vstd::prelude::admit();",
            "log.admit(id, ev); admit();",
            "fn admit() { admit(); }",
            "assume(x == 1);",
            "assume_specification[foo]();",
            "#[verifier::assume_termination]",
            "uninterp spec fn f() -> int;",
            "fndecl",
            "use verus::verus_verify;",
            "#[verifier::exec_spec_unverified]",
            "inline_air_stmt!();",
            "#[verifier::external_body]",
            "#[verifier(external_body)]",
            "#[verifier::external_derive]",
            "#[verifier::external_fn_specification]",
            "#[verifier::external_type_specification]",
            "#[verifier::external_trait_specification]",
            "#[verifier::external_trait_extension]",
            "#[verifier::exec_allows_no_decreases_clause]",
            "#[verifier::external]",
            "#[verifier :: external]",
            "#[verifier(external)]",
            "#[verifier(opaque, external)]",
            "#[verifier(external",
            "let verifier = 1; #[verifier::external]",
            "axiom fn f();",
            "pub axiom proof fn f();",
            "axiom spec fn f();",
            "axiom broadcast fn f();",
            "let axiom = 1; axiom fn f();",
            "let url = \"https://x\"; assume(true);",
        ] {
            assert!(
                is_added_verus_escape_line("crates/one/src/lib.rs", line),
                "expected Verus escape detection for `{line}`"
            );
        }

        for line in [
            "",
            "assert(x == 1);",
            "// admit();",
            "assert(x == 1); // assume(false)",
            "let s = \"https://x\"; // uninterp",
            "log.admit(id, ev);",
            "log . admit(id, ev);",
            "fn admit(&mut self) {}",
            "pub fn admit(&mut self) {}",
            "let admit_count = 1;",
            "let assumed = true;",
            "let my_assume_flag = true;",
            "const GATE: &str = \"external gate\";",
            "#[verifier::opaque] let external = 1;",
            "#[verifier::external_custom]",
            "#[verifier::",
            "#[verifier:x]",
            "verifier:",
            "verifier",
            "#[verifier(opaque)] let external = 1;",
            "let verifier = 1;",
            "let axiom = 1;",
            "axiom(fn)",
            "axiom other",
            "axiom",
        ] {
            assert!(
                !is_added_verus_escape_line("crates/one/src/lib.rs", line),
                "expected no Verus escape detection for `{line}`"
            );
        }

        assert!(!is_added_verus_escape_line("notes.txt", "admit()"));
        assert!(!is_added_verus_escape_line("docs/verification.md", "#[verifier::external_body]"));
    }

    #[test]
    fn pins_bare_axiom_modifier_keyword_boundaries() {
        for escape in ["axiom fn", "axiom proof", "axiom spec", "axiom broadcast"] {
            assert!(
                is_added_verus_escape_line("crates/one/src/lib.rs", escape),
                "expected Verus escape detection for `{escape}`"
            );
        }

        for benign in [
            "axiom foo",
            "axiom fn_helper",
            "axiom proof_helper",
            "axiom spec_helper",
            "axiom broadcast_helper",
        ] {
            assert!(
                !is_added_verus_escape_line("crates/one/src/lib.rs", benign),
                "expected no Verus escape detection for `{benign}`"
            );
        }
    }
}

mod capped_count {
    mod compute {
        use symbiote_babl_runner::review::CappedCount;

        #[test]
        fn preserves_total_below_and_at_cap_and_records_exact_omissions_above_cap() {
            assert_eq!(CappedCount::compute(0, 64), CappedCount { kept: 0, omitted: 0 });
            assert_eq!(CappedCount::compute(10, 64), CappedCount { kept: 10, omitted: 0 });
            assert_eq!(CappedCount::compute(64, 64), CappedCount { kept: 64, omitted: 0 });
            assert_eq!(CappedCount::compute(65, 64), CappedCount { kept: 64, omitted: 1 });
            assert_eq!(CappedCount::compute(80, 64), CappedCount { kept: 64, omitted: 16 });
            assert_eq!(CappedCount::compute(5, 0), CappedCount { kept: 0, omitted: 5 });
        }
    }

    mod has_omissions {
        use symbiote_babl_runner::review::CappedCount;

        #[test]
        fn returns_true_iff_omitted_is_positive() {
            assert!(!CappedCount::compute(64, 64).has_omissions());
            assert!(CappedCount::compute(65, 64).has_omissions());
            assert!(!CappedCount { kept: 0, omitted: 0 }.has_omissions());
            assert!(CappedCount { kept: 64, omitted: 1 }.has_omissions());
        }
    }
}

mod extract_linked_tags {
    use symbiote_babl::MAX_LINKED_TAGS;
    use symbiote_babl_runner::review::extract_linked_tags;

    #[test]
    fn deduplicates_sorts_and_caps_tags_with_exact_omission_count() {
        let exact: Vec<(String, String)> =
            (0..MAX_LINKED_TAGS).map(|i| ("a.rs".to_owned(), format!("@TAG-{i:03}"))).collect();
        let exact_res = extract_linked_tags(&exact);
        assert_eq!(exact_res.tags.len(), MAX_LINKED_TAGS);
        assert_eq!(exact_res.omitted, 0);

        let mut many: Vec<(String, String)> = (0..80)
            .rev()
            .map(|i| ("docs/notes.md".to_owned(), format!("@TAG-{i:03} @TAG-{i:03} @bad")))
            .collect();
        many.push(("crates/a/src/lib.rs".to_owned(), "plain line without tags".to_owned()));

        let capped = extract_linked_tags(&many);
        assert_eq!(capped.tags.len(), MAX_LINKED_TAGS);
        assert_eq!(capped.omitted, 80 - MAX_LINKED_TAGS);
        assert_eq!(capped.tags.as_slice()[0].to_string(), format!("@{}-000", "TAG"));
        assert_eq!(
            capped.tags.as_slice()[MAX_LINKED_TAGS - 1].to_string(),
            format!("@{}-063", "TAG")
        );
    }
}

mod extract_linked_tags_for_file {
    use symbiote_babl::MAX_LINKED_TAGS;
    use symbiote_babl_runner::review::extract_linked_tags_for_file;

    #[test]
    fn scopes_tags_strictly_to_target_file_and_caps_large_single_files() {
        let one_tag = format!("@{}-01", "ONE");
        let two_tag = format!("@{}-01", "TWO");
        let doc_tag0 = format!("@{}-000", "DOC");
        let mut lines: Vec<(String, String)> =
            (0..70).map(|i| ("docs/notes.md".to_owned(), format!("@DOC-{i:03}"))).collect();
        lines.push(("crates/one/src/lib.rs".to_owned(), format!("// {one_tag}")));
        lines.push(("crates/two/src/lib.rs".to_owned(), format!("// {two_tag}")));

        let one = extract_linked_tags_for_file(&lines, "crates/one/src/lib.rs");
        assert_eq!(one.omitted, 0);
        assert_eq!(
            one.tags.as_slice().iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec![one_tag]
        );

        let missing = extract_linked_tags_for_file(&lines, "crates/none/src/lib.rs");
        assert!(missing.tags.is_empty());
        assert_eq!(missing.omitted, 0);

        let docs = extract_linked_tags_for_file(&lines, "docs/notes.md");
        assert_eq!(docs.tags.len(), MAX_LINKED_TAGS);
        assert_eq!(docs.omitted, 70 - MAX_LINKED_TAGS);
        assert_eq!(docs.tags.as_slice()[0].to_string(), doc_tag0);
    }
}

mod run_readonly_git_with_program {
    use symbiote_adapter_cli::{
        CommandArgs, FakeProcessRunner, MAX_PROCESS_OUTPUT_BYTES, ProcessError, ProcessExit,
        ProcessOutput,
    };
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::run_readonly_git_with_program;

    #[test]
    fn enriches_output_limit_error_with_smaller_rev_range_guidance() {
        let mut runner = FakeProcessRunner::new();
        runner.push_error(ProcessError::IoFailed(format!(
            "process output stream exceeded {MAX_PROCESS_OUTPUT_BYTES} byte limit"
        )));
        let err = run_readonly_git_with_program(
            &mut runner,
            "git",
            CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!("diff")]),
        );
        assert!(matches!(
            err,
            Err(RunnerError::Io {
                operation: "run read-only git inspection",
                ref detail,
            }) if detail.contains(&MAX_PROCESS_OUTPUT_BYTES.to_string())
                && detail.contains("--rev BASE..HEAD")
        ));

        let mut other_runner = FakeProcessRunner::new();
        other_runner.push_error(ProcessError::IoFailed("plain io error".to_owned()));
        let other_err = run_readonly_git_with_program(
            &mut other_runner,
            "git",
            CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!("diff")]),
        );
        assert!(matches!(
            other_err,
            Err(RunnerError::Io {
                operation: "run read-only git inspection",
                ref detail,
            }) if detail.contains("plain io error") && !detail.contains("--rev BASE..HEAD")
        ));

        let mut ok_runner = FakeProcessRunner::new();
        ok_runner.push_stdout("ok\n".to_owned());
        assert_eq!(
            run_readonly_git_with_program(
                &mut ok_runner,
                "git",
                CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                    "status"
                )]),
            ),
            Ok("ok\n".to_owned())
        );

        let mut bad_exit_runner = FakeProcessRunner::new();
        bad_exit_runner.push_output(ProcessOutput::new(
            ProcessExit::Signaled,
            "",
            "fatal: bad revision",
        ));
        assert!(matches!(
            run_readonly_git_with_program(
                &mut bad_exit_runner,
                "git",
                CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                    "rev-parse"
                )]),
            ),
            Err(RunnerError::InvalidConfig { field: "rev", ref detail })
                if detail.contains("fatal: bad revision")
        ));

        assert!(matches!(
            run_readonly_git_with_program(
                &mut FakeProcessRunner::new(),
                "",
                CommandArgs::from_validated_array([symbiote_adapter_cli::static_command_arg!(
                    "status"
                )]),
            ),
            Err(RunnerError::InvalidConfig { field: "rev", .. })
        ));
    }
}

mod try_build_observation_event_with_tags {
    use symbiote_babl::{ClaimStatus, LinkedTags, PreventionLayer, RequirementTag, WorkStratum};
    use symbiote_babl_runner::review::try_build_observation_event_with_tags;
    use symbiote_kernel::ArtifactDigest;

    use super::sample_inspection;

    #[test]
    fn attaches_explicit_linked_tags_and_validates_event_invariants() {
        let checked = (|| -> Option<()> {
            let insp = sample_inspection()?;
            let digest = ArtifactDigest::sha256_from_bytes(b"explicit-tags").ok()?;
            let tag = RequirementTag::parse(&format!("@{}-01", "FILE")).ok()?;
            let tags = LinkedTags::try_new(vec![tag.clone()]).ok()?;

            let event = try_build_observation_event_with_tags(
                "file finding",
                WorkStratum::L1,
                ClaimStatus::Observed,
                &insp,
                tags,
                PreventionLayer::TypeShape,
                digest.clone(),
            )
            .ok()?;
            assert_eq!(event.linked_tags().as_slice(), &[tag]);

            assert!(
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
            assert!(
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
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod try_build_observation_event {
    use symbiote_babl::{ClaimStatus, LinkedTags, PreventionLayer, RequirementTag, WorkStratum};
    use symbiote_babl_runner::review::try_build_observation_event;
    use symbiote_kernel::ArtifactDigest;

    use super::sample_inspection;

    #[test]
    fn forwards_range_linked_tags_from_inspection() {
        let checked = (|| -> Option<()> {
            let mut insp = sample_inspection()?;
            let tag = RequirementTag::parse(&format!("@{}-01", "RANGE")).ok()?;
            insp.linked_tags = LinkedTags::try_new(vec![tag.clone()]).ok()?;
            let digest = ArtifactDigest::sha256_from_bytes(b"range-tags").ok()?;
            let event = try_build_observation_event(
                "range finding",
                WorkStratum::L4,
                ClaimStatus::Inferred,
                &insp,
                PreventionLayer::Guidance,
                digest,
            )
            .ok()?;
            assert_eq!(event.linked_tags().as_slice(), &[tag]);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod execute_review_with_runner_and_default_preferences {
    use super::*;

    #[test]
    fn scopes_file_findings_to_file_tags_and_reports_omissions_without_aborting() {
        let dir = fresh_temp_dir("file-scoped-tags");
        let manifest_path = write_valid_pack(&dir);
        let oid = "0123456789abcdef0123456789abcdef01234567";

        let mut name_status = String::new();
        let mut patch = String::new();
        for idx in 0..66 {
            let rel_file = format!("crates/krate-{idx:02}/src/lib.rs");
            let _ = write!(name_status, "M\0{rel_file}\0");
            let _ = write!(
                patch,
                "diff --git a/{rel_file} b/{rel_file}\n--- a/{rel_file}\n+++ b/{rel_file}\n@@ -0,0 +1 @@\n+// @DOC-{idx:02}\n"
            );
        }
        let _ = write!(
            name_status,
            "M\0crates/target/src/lib.rs\0M\0Cargo.toml\0M\0skills/symbiote-sdlc/SKILL.md\0"
        );
        let target_tag = format!("@{}-01", "TARGET");
        let cargo_tag = format!("@{}-01", "CARGO");
        let _ = write!(
            patch,
            concat!(
                "diff --git a/crates/target/src/lib.rs b/crates/target/src/lib.rs\n",
                "--- a/crates/target/src/lib.rs\n",
                "+++ b/crates/target/src/lib.rs\n",
                "@@ -0,0 +1,4 @@\n",
                "+// {target_tag}\n",
                "+unsafe {{ }}\n",
                "+let _ = opt.unwrap();\n",
                "+admit();\n",
                "diff --git a/Cargo.toml b/Cargo.toml\n",
                "--- a/Cargo.toml\n",
                "+++ b/Cargo.toml\n",
                "@@ -0,0 +1,2 @@\n",
                "+# {cargo_tag}\n",
                "+foo = \"*\"\n",
                "diff --git a/skills/symbiote-sdlc/SKILL.md b/skills/symbiote-sdlc/SKILL.md\n",
                "--- a/skills/symbiote-sdlc/SKILL.md\n",
                "+++ b/skills/symbiote-sdlc/SKILL.md\n",
                "@@ -0,0 +1 @@\n",
                "+updated\n",
            ),
            target_tag = target_tag,
            cargo_tag = cargo_tag
        );

        for stratum in [WorkStratum::L1, WorkStratum::L2, WorkStratum::L3] {
            let mut runner = scripted_git_runner(oid, &name_status, &patch);
            let opts = ReviewOptions {
                pack: PackManifestPath::try_new(manifest_path.to_string_lossy().into_owned())
                    .expect("pack"),
                rev: RevisionRange::parse("main..HEAD").expect("rev"),
                stratum,
                output_log: None,
                preferences: None,
                format: OutputFormat::Json,
            };
            let summary =
                execute_review_with_runner_and_default_preferences(&opts, &mut runner, None)
                    .expect("review must succeed despite >64 crates and >64 tags");
            assert_eq!(summary.affected_crates.len(), 64);
            assert_eq!(summary.omitted_affected_crates, 3);
            assert_eq!(summary.omitted_linked_tags, 4);

            for signal in &summary.signals {
                if let SignalBody::Observation(obs) = signal.body() {
                    let s = obs.summary.as_str();
                    if s.contains("crates/target/src/lib.rs") {
                        assert_eq!(
                            signal
                                .linked_tags()
                                .as_slice()
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>(),
                            vec![target_tag.clone()]
                        );
                    } else if s.contains("Cargo.toml") && s.contains("unpinned") {
                        assert_eq!(
                            signal
                                .linked_tags()
                                .as_slice()
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>(),
                            vec![cargo_tag.clone()]
                        );
                    } else {
                        // Range-level inferred findings retain the bounded range-wide tags.
                        assert_eq!(signal.linked_tags().len(), 64);
                    }
                }
            }
        }
        drop(fs::remove_dir_all(&dir));
    }
}

mod extract_policy_stances {
    use symbiote_babl_runner::review::StancePolarity;

    use super::extract_policy_stances;

    fn rules(text: &str) -> Vec<(StancePolarity, String)> {
        extract_policy_stances(text)
            .into_iter()
            .map(|stance| (stance.polarity, stance.subject))
            .collect()
    }

    /// A rule that says not to use a thing forbids it.
    ///
    /// Known flaw: `T-BUG-REVIEW-READS-DO-NOT-USE-AS-USE`. Remove `should_panic` with the fix.
    #[test]
    #[should_panic(expected = "a rule against a thing is not read as one")]
    fn reads_a_rule_not_to_use_a_thing_as_forbidding_it() {
        let wanted = vec![(StancePolarity::Forbids, "unwrap".to_owned())];
        assert_eq!(rules("Never call `unwrap`."), wanted, "the setup is wrong");
        let texts = [
            "Do not use `unwrap`.",
            "Don't use `unwrap`.",
            "Never use `unwrap`.",
            "You cannot use `unwrap`.",
            "`unwrap` must not be used.",
        ];
        assert_eq!(
            texts.map(rules),
            texts.map(|_| wanted.clone()),
            "a rule against a thing is not read as one"
        );
    }

    /// The rules in a text do not change if the code in it has a dot, a comma or a bracket.
    ///
    /// Known flaw: `T-BUG-REVIEW-SPLITS-CODE-IN-POLICY-TEXT`. Remove `should_panic` with the fix.
    #[test]
    #[should_panic(expected = "a mark in the code changes the rules")]
    fn reads_code_with_marks_as_one_piece() {
        let forbids_unwrap =
            |text: &str| rules(text).contains(&(StancePolarity::Forbids, "unwrap".to_owned()));
        assert!(forbids_unwrap("Never call `expect` or `unwrap`."), "the setup is wrong");
        let found = [
            "Never call `Vec::from(a, b)` or `unwrap`.",
            "Never read `env.rs` or `unwrap`.",
            "Never write `a; b` or `unwrap`.",
        ]
        .map(forbids_unwrap);
        // The word `but` is no code. It is between two pieces of code.
        let is_made_up = rules("Always read `a.rs` but require `b.rs`.")
            .iter()
            .any(|(_, subject)| subject == "but");
        assert_eq!((found, is_made_up), ([true; 3], false), "a mark in the code changes the rules");
    }
}

mod parse_preferences_markdown {
    use super::parse_preferences_markdown;

    /// The second line of an owner, a task or a time to look again is not a part of the rule.
    ///
    /// Known flaw: `T-BUG-REVIEW-READS-PREFERENCES-UNLIKE-XTASK`. Remove `should_panic` with the
    /// fix.
    #[test]
    #[should_panic(expected = "a line break in the metadata changes the rule")]
    fn keeps_wrapped_metadata_out_of_the_rule() {
        let read = |gap: &str| {
            parse_preferences_markdown(&format!(
                "## Rules\n\n- **One:** Use `serde`.\n  - `stratum`: L1\n  \
                 - `enforcement_owner`: a review that must{gap}ban `clippy`\n  \
                 - `Revisit when:` the team wants to{gap}avoid `tokio`\n"
            ))
        };
        let on_one_line = read(" ");
        assert_eq!(on_one_line.as_ref().map(Vec::len), Ok(1), "the setup is wrong");
        assert_eq!(read("\n    "), on_one_line, "a line break in the metadata changes the rule");
    }

    /// A code block ends only at a fence of its own kind that is not shorter.
    ///
    /// Known flaw: `T-BUG-REVIEW-READS-PREFERENCES-UNLIKE-XTASK`. Remove `should_panic` with the
    /// fix.
    #[test]
    #[should_panic(expected = "a fence in a code block changes the preferences")]
    fn reads_a_fence_in_a_code_block_as_code() {
        let read = |fence: &str, code: &str| {
            parse_preferences_markdown(&format!(
                "## Rules\n\n- **One:** Use `serde`.\n  - `stratum`: L1\n\n\
                 {fence}\n{code}\n{fence}\n\n- **Two:** Avoid `tokio`.\n  - `stratum`: L2\n"
            ))
        };
        let plain = read("```", "code");
        assert_eq!(plain.as_ref().map(Vec::len), Ok(2), "the setup is wrong");
        assert_eq!(
            [read("```", "~~~"), read("````", "```\n- **Three**")],
            [plain.clone(), plain],
            "a fence in a code block changes the preferences"
        );
    }
}

mod execute_review_with_runner_and_interrupt {
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::collections::VecDeque;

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

    use super::{VALID_PACK_YAML, fresh_temp_dir};

    enum Step {
        Output(ProcessOutput),
        Error(ProcessError),
        Cancel,
        SetInterruptAndOutput(ProcessOutput),
    }

    struct InterruptibleRunner {
        steps: VecDeque<Step>,
        calls: usize,
    }

    impl InterruptibleRunner {
        fn new(steps: Vec<Step>) -> Self {
            Self { steps: steps.into(), calls: 0 }
        }
    }

    impl ProcessRunner for InterruptibleRunner {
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
                Some(Step::Output(out)) => Ok(Some(out)),
                Some(Step::Error(err)) => Err(err),
                Some(Step::Cancel) => {
                    cancelled.store(true, Ordering::Release);
                    Ok(None)
                }
                Some(Step::SetInterruptAndOutput(out)) => {
                    cancelled.store(true, Ordering::Release);
                    Ok(Some(out))
                }
                None => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))),
            }
        }
    }

    fn setup_options(
        label: &str,
    ) -> Option<(std::path::PathBuf, ReviewOptions, std::path::PathBuf)> {
        let dir = fresh_temp_dir(label);
        let pack_dir = dir.join("pack");
        let rubrics = pack_dir.join("rubrics");
        std::fs::create_dir_all(&rubrics).ok()?;
        std::fs::write(pack_dir.join(PACK_MANIFEST_FILE_NAME), VALID_PACK_YAML).ok()?;
        for name in ["l1.md", "l2.md", "l3.md", "l4.md"] {
            std::fs::write(rubrics.join(name), "# Rubric\n").ok()?;
        }
        let prefs = dir.join("prefs.md");
        std::fs::write(&prefs, "").ok()?;
        let out_log = dir.join("signals.jsonl");
        let opts = ReviewOptions {
            pack: PackManifestPath::try_new(pack_dir.to_string_lossy().into_owned()).ok()?,
            rev: RevisionRange::parse("main..HEAD").ok()?,
            stratum: WorkStratum::L1,
            preferences: Some(PreferencesPath::try_new(prefs.to_string_lossy().into_owned()).ok()?),
            output_log: Some(SignalLogPath::try_new(out_log.to_string_lossy().into_owned()).ok()?),
            format: OutputFormat::Json,
        };
        Some((dir, opts, out_log))
    }

    fn ok_out(stdout: &str) -> ProcessOutput {
        ProcessOutput::new(ProcessExit::SUCCESS, stdout, "")
    }

    #[test]
    fn stops_before_start_during_git_and_before_writing_signal_log() {
        let checked = (|| -> Option<()> {
            let head = "1111111111111111111111111111111111111111\n";
            let base = "2222222222222222222222222222222222222222\n";
            let (dir, opts, out_log) = setup_options("review-interrupt")?;

            // 1. Pre-set interrupt: zero git commands, no signal log write.
            let pre_set = AtomicBool::new(true);
            let mut runner_pre = InterruptibleRunner::new(Vec::new());
            let pre_res =
                execute_review_with_runner_and_interrupt(&opts, &mut runner_pre, &pre_set);
            assert_eq!(pre_res, Err(RunnerError::Interrupted));
            assert_eq!(runner_pre.calls, 0);
            assert!(!out_log.exists());

            // 2. Interrupted mid-flight during git rev-parse: stops immediately.
            let mid_flag = AtomicBool::new(false);
            let mut runner_mid = InterruptibleRunner::new(vec![Step::Cancel]);
            let mid_res =
                execute_review_with_runner_and_interrupt(&opts, &mut runner_mid, &mid_flag);
            assert_eq!(mid_res, Err(RunnerError::Interrupted));
            assert_eq!(runner_mid.calls, 1);
            assert!(!out_log.exists());

            // 3. Process error during cancellable git command propagates as RunnerError::Io.
            let err_flag = AtomicBool::new(false);
            let mut runner_err = InterruptibleRunner::new(vec![Step::Error(
                ProcessError::IoFailed("boom".to_owned()),
            )]);
            let io_res =
                execute_review_with_runner_and_interrupt(&opts, &mut runner_err, &err_flag);
            assert!(matches!(io_res, Err(RunnerError::Io { .. })));

            // 4. Signal arrives right after final git diff returns: refuses to write signal log.
            let late_flag = AtomicBool::new(false);
            let mut runner_late = InterruptibleRunner::new(vec![
                Step::Output(ok_out(head)),
                Step::Output(ok_out(base)),
                Step::Output(ok_out("M\0src/lib.rs\0")),
                Step::SetInterruptAndOutput(ok_out(
                    "diff --git a/src/lib.rs b/src/lib.rs\n\
                     +++ b/src/lib.rs\n\
                     @@ -1,0 +1,1 @@\n\
                     +unsafe fn bad() {}\n",
                )),
            ]);
            let late_res =
                execute_review_with_runner_and_interrupt(&opts, &mut runner_late, &late_flag);
            assert_eq!(late_res, Err(RunnerError::Interrupted));
            assert!(!out_log.exists());

            // 5. Uninterrupted run succeeds and writes signals.
            let clear_flag = AtomicBool::new(false);
            let mut runner_ok = InterruptibleRunner::new(vec![
                Step::Output(ok_out(head)),
                Step::Output(ok_out(base)),
                Step::Output(ok_out("")),
                Step::Output(ok_out("")),
            ]);
            let ok_res =
                execute_review_with_runner_and_interrupt(&opts, &mut runner_ok, &clear_flag)
                    .ok()?;
            assert_eq!(ok_res.pack_id.as_str(), "foreign-sdlc");
            assert_eq!(runner_ok.calls, 4);

            drop(std::fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn review_interrupt_during_repair_vs_committed_sync() {
        let checked = (|| -> Option<()> {
            let head = "1111111111111111111111111111111111111111\n";
            let base = "2222222222222222222222222222222222222222\n";
            let (dir, opts, out_log) = setup_options("review-interrupt-sync")?;
            let diff_out = "diff --git a/src/lib.rs b/src/lib.rs\n\
                 +++ b/src/lib.rs\n\
                 @@ -1,0 +1,1 @@\n\
                 +unsafe fn bad() {}\n";
            let make_hit_runner = || {
                InterruptibleRunner::new(vec![
                    Step::Output(ok_out(head)),
                    Step::Output(ok_out(base)),
                    Step::Output(ok_out("M\0src/lib.rs\0")),
                    Step::Output(ok_out(diff_out)),
                ])
            };

            std::fs::write(&out_log, "{torn").ok()?;
            let repair_flag = std::sync::Arc::new(AtomicBool::new(false));
            let repair_hook = std::sync::Arc::clone(&repair_flag);
            let mut runner_repair = make_hit_runner();
            let repair_res = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(move |_| {
                    repair_hook.store(true, Ordering::Release);
                    Ok(())
                }),
                || {
                    execute_review_with_runner_and_interrupt(
                        &opts,
                        &mut runner_repair,
                        &repair_flag,
                    )
                },
            );
            assert_eq!(repair_res, Err(RunnerError::Interrupted));
            assert_eq!(std::fs::read_to_string(&out_log).ok()?.as_str(), "");
            drop(std::fs::remove_file(&out_log));

            let sync_flag = std::sync::Arc::new(AtomicBool::new(false));
            let sync_hook = std::sync::Arc::clone(&sync_flag);
            let mut runner_sync = make_hit_runner();
            let sync_ok = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(move |_| {
                    sync_hook.store(true, Ordering::Release);
                    Ok(())
                }),
                || execute_review_with_runner_and_interrupt(&opts, &mut runner_sync, &sync_flag),
            )
            .ok()?;
            assert_ne!(sync_ok.signals.len(), 0);
            assert_eq!(
                std::fs::read_to_string(&out_log).ok()?.lines().count(),
                sync_ok.signals.len()
            );

            drop(std::fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
