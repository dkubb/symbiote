//! Executable behavioral scenarios bound 1:1 to `spec/features/review.feature`.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use symbiote::{
    CliCommand, OutputFormat, PACK_MANIFEST_FILE_NAME, PackManifestPath, PackValidationError,
    PreferencesPath, ReviewOptions, RevisionRange, SignalLogPath, execute_command_with,
    execute_review_with_runner_and_default_preferences, format_review_summary,
    load_active_stratum_rubrics, parse_cli_args, parse_pack_manifest,
};
use symbiote_adapter_cli::FakeProcessRunner;
use symbiote_babl::{
    ClaimStatus, FormatVersion, SignalBody, SignalEvent, SignalSource, WorkStratum,
};

#[path = "../support/manifest_dir.rs"]
mod manifest_dir;
#[path = "review_scenarios/real_diffs.rs"]
mod real_diffs;

static SCENARIO_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_scenario_dir(label: &str) -> PathBuf {
    let seq = SCENARIO_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("symbiote-review-scenario-{label}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    assert!(fs::create_dir_all(&dir).is_ok());
    dir
}

const FOREIGN_PACK_YAML: &str = r#"schema_version: 1
pack_id: foreign-lint-pack
version: "2026-12-v1"
authority_order:
  - explicit_owner_intent_and_preferences
  - living_behavioral_specs
hard_constraints:
  - id: no-unsafe
    rule: "Forbid `unsafe` code across all workspace crates."
    detector: rust-hygiene
  - id: no-self-grading
    rule: "Keep product commits and SDLC commits strictly separate."
    detector: manual-review
stratified_rubrics:
  L4:
    label: "L4 Governance"
    files:
      - rubrics/l4-governance.md
  L3:
    label: "L3 Architecture and Boundaries"
    files:
      - rubrics/l3-boundaries.md
  L2:
    label: "L2 Contracts and Data Models"
    files:
      - rubrics/l2-contracts.md
  L1:
    label: "L1 Concrete Execution and Triage"
    files:
      - rubrics/l1-execution.md
detectors:
  - id: foreign-dylint
    stratum: L4
    tier: pr
    command: cargo dylint --all
    exit_semantics: fail-closed
  - id: foreign-l1-lint
    stratum: L1
    tier: fast
    command: cargo xtask lint
    exit_semantics: fail-closed
cross_review:
  mode: read-only
  isolation: revision-pinned-range
  disallowed_actions:
    - edit-files
    - mutate-plan-directly
  reviewers:
    - id: sop-reviewer
      target_strata: [L4]
      focus:
        - authority-clarity
"#;

fn write_foreign_pack(dir: &Path) -> PathBuf {
    let rubrics = dir.join("rubrics");
    assert!(fs::create_dir_all(&rubrics).is_ok());
    assert!(
        fs::write(rubrics.join("l4-governance.md"), "# L4\n- Always recommend `dylint`.\n").is_ok()
    );
    assert!(fs::write(rubrics.join("l3-boundaries.md"), "# L3\n- Check tiers.\n").is_ok());
    assert!(fs::write(rubrics.join("l2-contracts.md"), "# L2\n- Check contracts.\n").is_ok());
    assert!(fs::write(rubrics.join("l1-execution.md"), "# L1\n- Check hygiene.\n").is_ok());
    let manifest_path = dir.join(PACK_MANIFEST_FILE_NAME);
    assert!(fs::write(&manifest_path, FOREIGN_PACK_YAML).is_ok());
    manifest_path
}

const DEFAULT_BASE_OID: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn git_runner_with_base(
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

fn git_runner(oid: &str, name_status: &str, patch: &str) -> FakeProcessRunner {
    git_runner_with_base(DEFAULT_BASE_OID, oid, name_status, patch)
}

/// Bound to `spec/features/review.feature` (`@REVIEW-01`).
#[test]
fn review_01_manifest_validation_fails_closed_before_git_or_signal_emission() {
    let dir = fresh_scenario_dir("r01");
    drop(write_foreign_pack(&dir));

    assert_eq!(
        parse_pack_manifest(&FOREIGN_PACK_YAML.replace("pack_id: foreign-lint-pack\n", "")),
        Err(PackValidationError::MissingField("pack_id"))
    );
    assert!(matches!(
        parse_pack_manifest(&FOREIGN_PACK_YAML.replace("  L4:", "  L9:")),
        Err(PackValidationError::InvalidField { field: "stratified_rubrics", .. })
    ));
    assert!(matches!(
        parse_pack_manifest(&FOREIGN_PACK_YAML.replace("rubrics/l1-execution.md", "../outside.md")),
        Err(PackValidationError::RubricPathEscape { .. })
    ));
    assert!(matches!(
        parse_pack_manifest(
            &FOREIGN_PACK_YAML.replace("  - id: foreign-l1-lint", "  - id: foreign-dylint")
        ),
        Err(PackValidationError::DuplicateId { kind: "detector", .. })
    ));
    assert!(matches!(
        parse_pack_manifest(
            &FOREIGN_PACK_YAML.replace("version: \"2026-12-v1\"", "version: \"latest\"")
        ),
        Err(PackValidationError::InvalidField { field: "version", .. })
    ));
    assert!(matches!(
        parse_pack_manifest(&FOREIGN_PACK_YAML.replace("  mode: read-only", "  mode: read-write")),
        Err(PackValidationError::InvalidField { field: "cross_review.mode", .. })
    ));

    // Missing active-stratum rubric fails closed before any git invocation.
    assert!(fs::remove_file(dir.join("rubrics/l4-governance.md")).is_ok());
    let manifest_path = dir.join(PACK_MANIFEST_FILE_NAME);
    let log_path = dir.join("should-not-exist.jsonl");
    let cmd = parse_cli_args([
        "review",
        "--pack",
        &manifest_path.to_string_lossy(),
        "--rev",
        "main..HEAD",
        "--stratum",
        "L4",
        "--output-log",
        &log_path.to_string_lossy(),
    ]);
    assert!(cmd.is_ok());
    if let Ok(parsed_cmd) = cmd {
        let runner = FakeProcessRunner::new();
        let res = execute_command_with(&parsed_cmd, runner, |_| None);
        assert!(res.is_err());
        assert!(!log_path.exists());
    }

    drop(fs::remove_dir_all(&dir));
}

/// Bound to `spec/features/review.feature` (`@REVIEW-02`).
#[test]
fn review_02_selective_stratum_loading_reads_only_active_rubrics_and_skips_other_strata() {
    let dir = fresh_scenario_dir("r02");
    let manifest_path = write_foreign_pack(&dir);

    // Delete L4, L3, and L2 rubric files so any accidental read of unrelated strata would fail.
    assert!(fs::remove_file(dir.join("rubrics/l4-governance.md")).is_ok());
    assert!(fs::remove_file(dir.join("rubrics/l3-boundaries.md")).is_ok());
    assert!(fs::remove_file(dir.join("rubrics/l2-contracts.md")).is_ok());

    let parsed = parse_pack_manifest(FOREIGN_PACK_YAML);
    assert!(parsed.is_ok());
    if let Ok(manifest) = parsed {
        let active = load_active_stratum_rubrics(&dir, &manifest, WorkStratum::L1);
        assert!(active.is_ok(), "{active:?}");
        if let Ok(ctx) = active {
            assert_eq!(ctx.stratum, WorkStratum::L1);
            assert_eq!(ctx.loaded_rubrics.len(), 1);
            assert_eq!(ctx.loaded_rubrics[0].reference, "rubrics/l1-execution.md");
            assert_eq!(ctx.skipped_strata, vec![WorkStratum::L4, WorkStratum::L3, WorkStratum::L2]);
        }
    }

    let checked = (|| -> Option<()> {
        let mut runner = git_runner("0123456789abcdef0123456789abcdef01234567", "", "");
        let opts = ReviewOptions {
            pack: PackManifestPath::try_new(manifest_path.to_string_lossy().into_owned()).ok()?,
            rev: RevisionRange::parse("main..HEAD").ok()?,
            stratum: WorkStratum::L1,
            output_log: None,
            preferences: None,
            format: OutputFormat::Text,
        };
        let summary =
            execute_review_with_runner_and_default_preferences(&opts, &mut runner, None).ok()?;
        assert_eq!(summary.loaded_rubrics, vec!["rubrics/l1-execution.md".to_owned()]);
        assert_eq!(summary.hard_constraint_count, 2);
        assert_eq!(summary.skipped_strata, vec![WorkStratum::L4, WorkStratum::L3, WorkStratum::L2]);
        Some(())
    })();
    assert_eq!(checked, Some(()));

    drop(fs::remove_dir_all(&dir));
}

/// Bound to `spec/features/review.feature` (`@REVIEW-03`).
#[test]
fn review_03_readonly_pinned_revision_emits_observed_and_inferred_signals_with_pack_provenance() {
    let dir = fresh_scenario_dir("r03");
    let manifest_path = write_foreign_pack(&dir);
    let log_path = dir.join("babl-signals.jsonl");
    let oid = "0123456789abcdef0123456789abcdef01234567";

    let cmd = parse_cli_args([
        "review",
        "--pack",
        &manifest_path.to_string_lossy(),
        "--rev",
        "main..HEAD",
        "--stratum",
        "L4",
        "--output-log",
        &log_path.to_string_lossy(),
        "--json",
    ]);
    assert!(matches!(cmd, Ok(CliCommand::Review(_))));
    if let Ok(parsed_cmd) = cmd {
        let runner = git_runner(
            oid,
            "M\0crates/symbiote-babl/src/lib.rs\0M\0skills/symbiote-sdlc/SKILL.md\0",
            concat!(
                "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n",
                "--- a/crates/symbiote-babl/src/lib.rs\n",
                "+++ b/crates/symbiote-babl/src/lib.rs\n",
                "@@ -0,0 +1,2 @@\n",
                "+// @REVIEW-03\n",
                "+unsafe { }\n",
                "diff --git a/skills/symbiote-sdlc/SKILL.md b/skills/symbiote-sdlc/SKILL.md\n",
                "--- a/skills/symbiote-sdlc/SKILL.md\n",
                "+++ b/skills/symbiote-sdlc/SKILL.md\n",
                "@@ -1 +1 @@\n",
                "-old\n",
                "+updated\n",
            ),
        );
        let out = execute_command_with(&parsed_cmd, runner, |_| None);
        assert!(out.is_ok(), "{out:?}");
        if let Ok(json_text) = out {
            let val: Result<Value, _> = serde_json::from_str(&json_text);
            assert!(val.is_ok());
            if let Ok(v) = val {
                assert_eq!(v["format_version"], 1);
                assert_eq!(v["mode"], "read-only");
                assert_eq!(v["pack_id"], "foreign-lint-pack");
                assert!(v["signal_counts"]["observed"].as_u64().is_some_and(|n| n >= 1));
                assert!(v["signal_counts"]["inferred"].as_u64().is_some_and(|n| n >= 1));
            }
        }
    }

    let raw_log = fs::read_to_string(&log_path);
    assert!(raw_log.is_ok());
    if let Ok(content) = raw_log {
        let events: Vec<SignalEvent> = content
            .lines()
            .filter_map(|line| serde_json::from_str::<SignalEvent>(line).ok())
            .collect();
        assert!(events.iter().any(|e| {
            e.status() == ClaimStatus::Observed
                && e.source() == SignalSource::CrossReview
                && matches!(
                    e.body(),
                    SignalBody::Observation(obs)
                        if obs.summary.as_str().contains("source_pack=foreign-lint-pack@2026-12-v1")
                )
        }));
        assert!(events.iter().any(|e| {
            e.status() == ClaimStatus::Inferred
                && e.source() == SignalSource::CrossReview
                && matches!(
                    e.body(),
                    SignalBody::Observation(obs)
                        if obs.summary.as_str().contains("source_pack=foreign-lint-pack@2026-12-v1")
                )
        }));
    }

    drop(fs::remove_dir_all(&dir));
}

/// Bound to `spec/features/review.feature` (`@REVIEW-04`).
#[test]
fn review_04_preference_conflict_emits_contested_tension_without_mutating_local_policy() {
    let dir = fresh_scenario_dir("r04");
    let manifest_path = write_foreign_pack(&dir);
    let prefs_path = dir.join("PREFERENCES.md");
    let original_prefs = concat!(
        "# Symbiote Engineering Preferences\n\n",
        "## Code Quality\n\n",
        "- **Automate preferences via native Rust enforcement (`dylint` retired):** `dylint` remains retired across the workspace.\n",
        "    - `stratum`: `L4 Governance`.\n",
        "    - `origin_task`: `T-Q-REOPEN-DYLINT-FOR-TYPED-AUTOLINTS`.\n",
        "    - `enforcement_owner`: `prose/rubric` (`active`).\n",
        "    - `Revisit when:` never.\n",
    );
    assert!(fs::write(&prefs_path, original_prefs).is_ok());

    let checked = (|| -> Option<()> {
        let mut runner = git_runner("0123456789abcdef0123456789abcdef01234567", "", "");
        let opts = ReviewOptions {
            pack: PackManifestPath::try_new(manifest_path.to_string_lossy().into_owned()).ok()?,
            rev: RevisionRange::parse("main..HEAD").ok()?,
            stratum: WorkStratum::L4,
            output_log: None,
            preferences: Some(
                PreferencesPath::try_new(prefs_path.to_string_lossy().into_owned()).ok()?,
            ),
            format: OutputFormat::Json,
        };

        let summary =
            execute_review_with_runner_and_default_preferences(&opts, &mut runner, None).ok()?;
        assert!(summary.count_by_status(ClaimStatus::Contested) >= 1);
        assert!(summary.signals.iter().any(|e| {
            e.format_version() == FormatVersion::V1
                && e.source() == SignalSource::CrossReview
                && e.status() == ClaimStatus::Contested
                && matches!(
                    e.body(),
                    SignalBody::PreferenceTension(t)
                        if t.first_rule().as_str().starts_with("local:")
                            && t.second_rule().as_str().starts_with("pack:foreign-lint-pack/2026-12-v1/")
                            && t.stratum() == WorkStratum::L4
                )
        }));
        Some(())
    })();
    assert_eq!(checked, Some(()));

    assert_eq!(fs::read_to_string(&prefs_path).ok().as_deref(), Some(original_prefs));
    drop(fs::remove_dir_all(&dir));
}

/// Bound to `spec/features/review.feature` (`@REVIEW-05`).
#[test]
fn review_05_json_output_and_jsonl_log_carry_format_version_1_and_match_golden_fixtures() {
    let dir = fresh_scenario_dir("r05");
    let manifest_path = write_foreign_pack(&dir);
    let prefs_path = dir.join("PREFERENCES.md");
    let prefs_md = concat!(
        "## Governance\n\n",
        "- **Native Rust lints (`dylint` retired):** Keep `dylint` retired.\n",
        "    - `stratum`: `L4 Governance`.\n",
    );
    assert!(fs::write(&prefs_path, prefs_md).is_ok());

    let log_path = dir.join("signals.jsonl");
    let checked = (|| -> Option<()> {
        let mut runner = git_runner(
            "0123456789abcdef0123456789abcdef01234567",
            "M\0crates/symbiote-babl/src/lib.rs\0M\0skills/symbiote-sdlc/SKILL.md\0",
            concat!(
                "diff --git a/crates/symbiote-babl/src/lib.rs b/crates/symbiote-babl/src/lib.rs\n",
                "--- a/crates/symbiote-babl/src/lib.rs\n",
                "+++ b/crates/symbiote-babl/src/lib.rs\n",
                "@@ -0,0 +1,2 @@\n",
                "+// @REVIEW-05\n",
                "+unsafe { }\n",
                "diff --git a/skills/symbiote-sdlc/SKILL.md b/skills/symbiote-sdlc/SKILL.md\n",
                "--- a/skills/symbiote-sdlc/SKILL.md\n",
                "+++ b/skills/symbiote-sdlc/SKILL.md\n",
                "@@ -1 +1 @@\n",
                "-old\n",
                "+updated\n",
            ),
        );
        let opts = ReviewOptions {
            pack: PackManifestPath::try_new(manifest_path.to_string_lossy().into_owned()).ok()?,
            rev: RevisionRange::parse("main..HEAD").ok()?,
            stratum: WorkStratum::L4,
            output_log: Some(SignalLogPath::try_new(log_path.to_string_lossy().into_owned()).ok()?),
            preferences: Some(
                PreferencesPath::try_new(prefs_path.to_string_lossy().into_owned()).ok()?,
            ),
            format: OutputFormat::Json,
        };

        let mut summary =
            execute_review_with_runner_and_default_preferences(&opts, &mut runner, None).ok()?;
        summary.output_log =
            SignalLogPath::try_new(".symbiote/review-signals.jsonl".to_owned()).ok();
        let json_out = format_review_summary(&summary, OutputFormat::Json);
        assert_eq!(json_out, include_str!("../fixtures/review_output_v1.json").trim_end());
        let v: Value = serde_json::from_str(&json_out).ok()?;
        assert_eq!(v["format_version"], 1);
        assert_eq!(v["pack_schema_version"], 1);
        assert_eq!(v["signal_counts"]["observed"], 1);
        assert_eq!(v["signal_counts"]["inferred"], 2);
        assert_eq!(v["signal_counts"]["contested"], 2);
        Some(())
    })();
    assert_eq!(checked, Some(()));

    let raw_log = fs::read_to_string(&log_path);
    assert!(raw_log.is_ok());
    if let Ok(content) = raw_log {
        assert_eq!(content, include_str!("../fixtures/review_signals_v1.jsonl"));
        assert_eq!(content.lines().count(), 5);
        for line in content.lines() {
            let val: Result<Value, _> = serde_json::from_str(line);
            assert!(val.is_ok());
            if let Ok(v) = val {
                assert_eq!(v["format_version"], 1);
                assert_eq!(v["source"], "cross_review");
            }
            assert!(serde_json::from_str::<SignalEvent>(line).is_ok());
        }
    }

    drop(fs::remove_dir_all(&dir));
}

/// Bound to `spec/features/review.feature` (`@REVIEW-06`).
#[test]
fn review_06_incomplete_patch_fails_closed_and_canonical_git_diff_flags_are_passed() {
    let dir = fresh_scenario_dir("r06");
    let manifest_path = write_foreign_pack(&dir);
    let base_oid = DEFAULT_BASE_OID;
    let head_oid = "0123456789abcdef0123456789abcdef01234567";
    let pinned_range = format!("{base_oid}..{head_oid}");

    let checked = (|| -> Option<()> {
        let mut runner = git_runner_with_base(base_oid, head_oid, "M\0crates/one/src/lib.rs\0", "");
        let opts = ReviewOptions {
            pack: PackManifestPath::try_new(manifest_path.to_string_lossy().into_owned()).ok()?,
            rev: RevisionRange::parse("main..HEAD").ok()?,
            stratum: WorkStratum::L1,
            output_log: None,
            preferences: None,
            format: OutputFormat::Json,
        };
        let res = execute_review_with_runner_and_default_preferences(&opts, &mut runner, None);
        assert!(res.is_err(), "patch omitting a changed file must fail closed");
        let cmds = runner.recorded();
        assert_eq!(cmds.len(), 4);
        assert_eq!(cmds[0].args.as_slice(), ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
        assert_eq!(cmds[1].args.as_slice(), ["rev-parse", "--verify", "--quiet", "main^{commit}"]);
        let name_args = cmds[2].args.as_slice();
        assert!(name_args.iter().any(|a| a == "--name-status"));
        assert!(name_args.iter().any(|a| a == "-z"));
        assert!(name_args.iter().any(|a| a == "--no-ext-diff"));
        assert!(name_args.iter().any(|a| a == "--no-textconv"));
        assert!(name_args.iter().any(|a| a == "--no-relative"));
        assert!(name_args.iter().any(|a| a == &pinned_range));
        assert!(!name_args.iter().any(|a| a == "main..HEAD"));
        assert_eq!(name_args.last().map(symbiote_adapter_cli::CommandArg::as_str), Some("--"));
        let patch_args = cmds[3].args.as_slice();
        assert!(patch_args.iter().any(|a| a == "--unified=0"));
        assert!(patch_args.iter().any(|a| a == "--no-color"));
        assert!(patch_args.iter().any(|a| a == "--no-ext-diff"));
        assert!(patch_args.iter().any(|a| a == "--no-textconv"));
        assert!(patch_args.iter().any(|a| a == "--no-relative"));
        assert!(patch_args.iter().any(|a| a == "--inter-hunk-context=0"));
        assert!(patch_args.iter().any(|a| a == "--submodule=short"));
        assert!(patch_args.iter().any(|a| a == "--src-prefix=a/"));
        assert!(patch_args.iter().any(|a| a == "--dst-prefix=b/"));
        assert!(patch_args.iter().any(|a| a == &pinned_range));
        assert!(!patch_args.iter().any(|a| a == "main..HEAD"));
        assert_eq!(patch_args.last().map(symbiote_adapter_cli::CommandArg::as_str), Some("--"));

        // Patch containing an unexpected extra file absent from `--name-status -z` fails closed.
        let mut extra_runner = git_runner_with_base(
            base_oid,
            head_oid,
            "M\0crates/one/src/lib.rs\0",
            concat!(
                "diff --git a/crates/one/src/lib.rs b/crates/one/src/lib.rs\n",
                "--- a/crates/one/src/lib.rs\n",
                "+++ b/crates/one/src/lib.rs\n",
                "@@ -1 +1 @@\n",
                "-fn a() {}\n",
                "+fn b() {}\n",
                "diff --git a/crates/two/src/lib.rs b/crates/two/src/lib.rs\n",
                "--- a/crates/two/src/lib.rs\n",
                "+++ b/crates/two/src/lib.rs\n",
                "@@ -0,0 +1 @@\n",
                "+fn extra() {}\n",
            ),
        );
        let extra_res =
            execute_review_with_runner_and_default_preferences(&opts, &mut extra_runner, None);
        assert!(extra_res.is_err(), "patch with extra unexpected file must fail closed");
        Some(())
    })();
    assert_eq!(checked, Some(()));
    drop(fs::remove_dir_all(&dir));
}

#[test]
fn seeded_reference_pack_schema_parses_and_has_zero_false_tensions_against_local_preferences() {
    let manifest_dir = manifest_dir::verified_manifest_dir();
    assert!(manifest_dir.is_ok(), "unexpected manifest mismatch: {manifest_dir:?}");
    let Ok(manifest_dir) = manifest_dir else {
        return;
    };
    let repo_root = manifest_dir.join("../..");
    let schema_doc =
        fs::read_to_string(repo_root.join("skills/symbiote-sdlc/references/babl-f-pack-schema.md"));
    assert!(schema_doc.is_ok());
    let skill_doc = fs::read_to_string(repo_root.join("skills/symbiote-sdlc/SKILL.md"));
    assert!(skill_doc.is_ok());
    let prefs_doc = fs::read_to_string(repo_root.join("spec/PREFERENCES.md"));
    assert!(prefs_doc.is_ok());
    if let (Ok(schema_md), Ok(skill_md), Ok(prefs_md)) = (schema_doc, skill_doc, prefs_doc) {
        let skill_frontmatter = skill_md
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .map(|(frontmatter, _)| frontmatter);
        assert!(skill_frontmatter.is_some());
        let skill_docs = skill_frontmatter.map(yaml_rust2::YamlLoader::load_from_str).transpose();
        assert!(skill_docs.is_ok(), "{skill_docs:?}");
        let skill_version = match skill_docs {
            Ok(Some(docs)) => docs
                .into_iter()
                .next()
                .and_then(|doc| doc["metadata"]["version"].as_str().map(str::to_owned)),
            _ => None,
        };
        assert!(skill_version.is_some());
        let yaml_block = schema_md
            .split_once("```yaml\n")
            .and_then(|(_, rest)| rest.split_once("\n```"))
            .map(|(block, _)| block);
        assert!(yaml_block.is_some());
        if let Some(yaml) = yaml_block {
            let parsed = parse_pack_manifest(yaml);
            assert!(parsed.is_ok(), "{parsed:?}");
            let prefs = symbiote::parse_preferences_markdown(&prefs_md);
            assert!(prefs.is_ok(), "{prefs:?}");
            if let Ok(manifest) = parsed {
                assert_eq!(manifest.pack_id.as_str(), "symbiote-sdlc");
                assert_eq!(Some(manifest.pack_version.as_str()), skill_version.as_deref());
                for &stratum in
                    &[WorkStratum::L4, WorkStratum::L3, WorkStratum::L2, WorkStratum::L1]
                {
                    let loaded = load_active_stratum_rubrics(&repo_root, &manifest, stratum);
                    assert!(loaded.is_ok(), "stratum {stratum:?} failed: {loaded:?}");
                }
            }
        }
    }
}
