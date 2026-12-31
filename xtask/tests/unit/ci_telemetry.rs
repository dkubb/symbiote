#![expect(
    clippy::disallowed_methods,
    reason = "unit tests create temporary directories and exercise git/filesystem telemetry fixtures"
)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{
    CI_STEP_TIMINGS_FILE_NAME, CI_STEP_TIMINGS_FORMAT_VERSION, CiStepOutcome, CiStepTiming,
    CiStepTimingsReport, CiTelemetryRecorder, WorkflowMetadata, combine_primary_and_telemetry,
    duration_to_ms, effective_nextest_profile, is_junit_enabled_profile,
    is_owned_artifact_rel_path, nextest_junit_path, parse_git_identities, parse_telemetry_dir,
    remove_if_exists_file, resolve_git_identities, sanitize_artifact_slug, summarize_error,
    telemetry_dir_from_env, write_atomic_file,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, String> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("xtask-ci-telem-{label}-{}-{id}", std::process::id()));
        drop(fs::remove_dir_all(&path));
        fs::create_dir_all(&path)
            .map_err(|err| format!("failed to create temp dir `{}`: {err}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn init_git_repo(dir: &Path) -> Result<(), String> {
    let run_git = |args: &[&str]| -> Result<(), String> {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .map_err(|err| format!("git {args:?} failed: {err}"))?;
        if !out.status.success() {
            return Err(format!(
                "git {:?} exited {}: {}",
                args,
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(())
    };
    run_git(&["init", "-q"])?;
    fs::write(dir.join("README.md"), "# Fixture\n")
        .map_err(|err| format!("failed to write fixture file: {err}"))?;
    run_git(&["add", "README.md"])?;
    run_git(&["commit", "-qm", "Add fixture"])
}

fn sample_pass_report() -> CiStepTimingsReport {
    CiStepTimingsReport {
        format_version: CI_STEP_TIMINGS_FORMAT_VERSION,
        command: "ci".to_owned(),
        commit_sha: "1111111111111111111111111111111111111111".to_owned(),
        tree_hash: "2222222222222222222222222222222222222222".to_owned(),
        workflow: WorkflowMetadata {
            repository: Some("dkubb/symbiote".to_owned()),
            workflow: Some("CI".to_owned()),
            job: Some("ci".to_owned()),
            run_id: Some("987654321".to_owned()),
            run_attempt: Some("1".to_owned()),
            ref_name: Some("main".to_owned()),
            event_name: Some("pull_request".to_owned()),
            runner_os: Some("Linux".to_owned()),
            runner_arch: Some("X64".to_owned()),
        },
        outcome: CiStepOutcome::Passed,
        exit_code: 0,
        total_duration_ms: 18_420,
        steps: vec![
            CiStepTiming {
                name: "fmt-check".to_owned(),
                parent: None,
                crate_name: None,
                duration_ms: 420,
                outcome: CiStepOutcome::Passed,
                error: None,
            },
            CiStepTiming {
                name: "isolated-check".to_owned(),
                parent: None,
                crate_name: None,
                duration_ms: 2_100,
                outcome: CiStepOutcome::Passed,
                error: None,
            },
            CiStepTiming {
                name: "isolated-check:symbiote-petri:serde".to_owned(),
                parent: Some("isolated-check".to_owned()),
                crate_name: Some("symbiote-petri".to_owned()),
                duration_ms: 2_100,
                outcome: CiStepOutcome::Passed,
                error: None,
            },
            CiStepTiming {
                name: "test".to_owned(),
                parent: None,
                crate_name: None,
                duration_ms: 15_900,
                outcome: CiStepOutcome::Passed,
                error: None,
            },
            CiStepTiming {
                name: "test:workspace".to_owned(),
                parent: Some("test".to_owned()),
                crate_name: None,
                duration_ms: 12_400,
                outcome: CiStepOutcome::Passed,
                error: None,
            },
            CiStepTiming {
                name: "test:xtask".to_owned(),
                parent: Some("test".to_owned()),
                crate_name: Some("xtask".to_owned()),
                duration_ms: 3_500,
                outcome: CiStepOutcome::Passed,
                error: None,
            },
        ],
        artifacts: vec!["junit/test-workspace.xml".to_owned(), "junit/test-xtask.xml".to_owned()],
    }
}

#[test]
fn golden_fixtures_match_canonical_pretty_json_byte_for_byte() -> Result<(), String> {
    let pass_fixture = include_str!("../fixtures/ci_telemetry/ci_step_timings_pass.json");
    let fail_fixture = include_str!("../fixtures/ci_telemetry/ci_step_timings_fail.json");

    let pass_report = sample_pass_report();
    assert_eq!(pass_report.to_pretty_json(), pass_fixture);
    let parsed_pass: CiStepTimingsReport = serde_json::from_str(pass_fixture)
        .map_err(|err| format!("failed to parse pass fixture: {err}"))?;
    assert_eq!(parsed_pass, pass_report);

    let fail_report = CiStepTimingsReport {
        format_version: CI_STEP_TIMINGS_FORMAT_VERSION,
        command: "coverage".to_owned(),
        commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        tree_hash: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        workflow: WorkflowMetadata {
            repository: Some("dkubb/symbiote".to_owned()),
            workflow: Some("CI".to_owned()),
            job: Some("coverage".to_owned()),
            run_id: Some("123456789".to_owned()),
            run_attempt: Some("2".to_owned()),
            ref_name: Some("dkubb/add/ci-test-step-timing-artifacts".to_owned()),
            event_name: Some("pull_request".to_owned()),
            runner_os: Some("Linux".to_owned()),
            runner_arch: Some("X64".to_owned()),
        },
        outcome: CiStepOutcome::Failed,
        exit_code: 1,
        total_duration_ms: 9_450,
        steps: vec![CiStepTiming {
            name: "coverage:workspace:fixed".to_owned(),
            parent: Some("coverage".to_owned()),
            crate_name: None,
            duration_ms: 9_450,
            outcome: CiStepOutcome::Failed,
            error: Some("workspace coverage gate failed: branches: 1 missed (99/100)".to_owned()),
        }],
        artifacts: vec![
            "coverage/workspace-fixed-summary.json".to_owned(),
            "junit/coverage-workspace-fixed.xml".to_owned(),
        ],
    };
    assert_eq!(fail_report.to_pretty_json(), fail_fixture);
    let parsed_fail: CiStepTimingsReport = serde_json::from_str(fail_fixture)
        .map_err(|err| format!("failed to parse fail fixture: {err}"))?;
    assert_eq!(parsed_fail, fail_report);

    // Empty artifacts array is omitted from JSON and defaults to empty on deserialization.
    let minimal = CiStepTimingsReport {
        artifacts: Vec::new(),
        workflow: WorkflowMetadata::default(),
        ..pass_report
    };
    let rendered_minimal = minimal.to_pretty_json();
    assert!(!rendered_minimal.contains("\"artifacts\""));
    let parsed_minimal: CiStepTimingsReport = serde_json::from_str(&rendered_minimal)
        .map_err(|err| format!("failed to parse minimal report: {err}"))?;
    assert_eq!(parsed_minimal, minimal);
    Ok(())
}

#[test]
fn parsers_metadata_and_path_helpers_cover_edge_cases() -> Result<(), String> {
    assert_eq!(parse_telemetry_dir(None), None);
    assert_eq!(parse_telemetry_dir(Some(OsStr::new("   "))), None);
    assert_eq!(
        parse_telemetry_dir(Some(OsStr::new("/tmp/telem"))),
        Some(PathBuf::from("/tmp/telem"))
    );
    drop(telemetry_dir_from_env());

    let env_map = BTreeMap::from([
        ("GITHUB_REPOSITORY", " dkubb/symbiote ".to_owned()),
        ("GITHUB_WORKFLOW", "CI".to_owned()),
        ("GITHUB_JOB", "   ".to_owned()),
        ("GITHUB_RUN_ID", "42".to_owned()),
        ("RUNNER_OS", "Linux".to_owned()),
    ]);
    let meta = WorkflowMetadata::from_lookup(|k| env_map.get(k).cloned());
    assert_eq!(meta.repository.as_deref(), Some("dkubb/symbiote"));
    assert_eq!(meta.workflow.as_deref(), Some("CI"));
    assert_eq!(meta.job, None);
    assert_eq!(meta.run_id.as_deref(), Some("42"));
    assert_eq!(meta.runner_os.as_deref(), Some("Linux"));
    assert_eq!(meta.runner_arch, None);
    drop(WorkflowMetadata::from_env());

    // Git identity parsing: SHA-1 (40), SHA-256 (64), non-UTF-8, empty, 1-line, 3-line, invalid hex.
    let sha1_a = "a".repeat(40);
    let sha1_b = "b".repeat(40);
    assert_eq!(
        parse_git_identities(format!("{sha1_a}\n{sha1_b}\n").as_bytes()),
        Ok((sha1_a.clone(), sha1_b.clone()))
    );
    let sha256_a = "0".repeat(64);
    let sha256_b = "f".repeat(64);
    assert_eq!(
        parse_git_identities(format!("{sha256_a}\n{sha256_b}\n").as_bytes()),
        Ok((sha256_a, sha256_b))
    );
    assert!(parse_git_identities(&[0xff]).is_err());
    assert!(parse_git_identities(b"   \n").is_err());
    assert!(parse_git_identities(format!("{sha1_a}\n").as_bytes()).is_err());
    assert!(parse_git_identities(format!("{sha1_a}\n{sha1_b}\n{sha1_a}\n").as_bytes()).is_err());
    assert!(parse_git_identities(format!("not-a-sha\n{sha1_b}\n").as_bytes()).is_err());
    assert!(parse_git_identities(format!("{sha1_a}\nnot-a-tree\n").as_bytes()).is_err());
    let non_hex_40 = "g".repeat(40);
    assert!(parse_git_identities(format!("{non_hex_40}\n{sha1_b}\n").as_bytes()).is_err());

    // Live git resolution: real repo, non-git dir, nonexistent dir.
    let repo_dir = TempDirGuard::new("git-ok")?;
    init_git_repo(&repo_dir.path)?;
    let (head, tree) = resolve_git_identities(&repo_dir.path)?;
    assert!(matches!(head.len(), 40 | 64));
    assert!(matches!(tree.len(), 40 | 64));

    let non_git = TempDirGuard::new("non-git")?;
    assert!(resolve_git_identities(&non_git.path).is_err());
    assert!(resolve_git_identities(&non_git.path.join("missing")).is_err());
    Ok(())
}

#[test]
fn formatting_junit_paths_and_error_combinator_cover_edge_cases() {
    assert_eq!(duration_to_ms(Duration::from_millis(123)), 123);
    assert_eq!(duration_to_ms(Duration::new(u64::MAX, 999_999_999)), u64::MAX);
    assert_eq!(summarize_error("  short error  "), "short error");
    let long_utf8 = "é".repeat(300);
    let summarized = summarize_error(&long_utf8);
    assert!(summarized.ends_with("..."));
    assert!(summarized.len() <= 515);
    assert_eq!(
        sanitize_artifact_slug("test:schemars/symbiote-plan_v1"),
        "test-schemars-symbiote-plan_v1"
    );

    let root = Path::new("/repo");
    assert_eq!(
        nextest_junit_path(root, false, None),
        PathBuf::from("/repo/target/nextest/default/junit.xml")
    );
    assert_eq!(
        nextest_junit_path(root, true, Some(OsStr::new("ci"))),
        PathBuf::from("/repo/xtask/target/nextest/ci/junit.xml")
    );
    assert_eq!(
        nextest_junit_path(root, false, Some(OsStr::new("   "))),
        PathBuf::from("/repo/target/nextest/default/junit.xml")
    );
    for unsafe_profile in ["/abs/escape", "../escape", "sub\\escape", ".", ".."] {
        assert_eq!(effective_nextest_profile(Some(OsStr::new(unsafe_profile))), "default");
    }
    assert!(is_junit_enabled_profile(Some(OsStr::new("ci"))));
    assert!(!is_junit_enabled_profile(None));
    assert!(!is_junit_enabled_profile(Some(OsStr::new("default"))));

    assert_eq!(combine_primary_and_telemetry(Ok(()), Ok(())), Ok(()));
    assert_eq!(
        combine_primary_and_telemetry(Ok(()), Err("telem fail".to_owned())),
        Err("telem fail".to_owned())
    );
    assert_eq!(
        combine_primary_and_telemetry(Err("gate fail".to_owned()), Ok(())),
        Err("gate fail".to_owned())
    );
    assert_eq!(
        combine_primary_and_telemetry(Err("gate fail".to_owned()), Err("telem fail".to_owned())),
        Err("gate fail".to_owned())
    );
}

#[test]
fn recorder_lifecycle_archives_artifacts_and_handles_filesystem_errors() -> Result<(), String> {
    let tmp = TempDirGuard::new("recorder")?;
    let repo_dir = tmp.path.join("repo");
    fs::create_dir_all(&repo_dir).map_err(|err| format!("mkdir repo: {err}"))?;
    init_git_repo(&repo_dir)?;

    // Disabled recorder performs zero I/O and propagates results verbatim.
    let mut disabled = CiTelemetryRecorder::start(&repo_dir, "ci", None)?;
    disabled.prepare_junit_source(&tmp.path.join("does-not-matter.xml"))?;
    disabled.archive_junit_xml(&tmp.path.join("does-not-matter.xml"), "noop", true)?;
    disabled.archive_coverage_summary("workspace", "fixed", "{}")?;
    assert_eq!(disabled.finish(Ok(())), Ok(()));

    let disabled_err = CiTelemetryRecorder::disabled();
    assert_eq!(disabled_err.finish(Err("boom".to_owned())), Err("boom".to_owned()));

    // Reusing a telemetry directory clears only artifacts recorded by an earlier
    // `ci-step-timings.json`, preserving unrelated user files in the same directory.
    let out_dir = tmp.path.join("telem-pass");
    fs::create_dir_all(out_dir.join("junit")).map_err(|err| format!("mkdir junit: {err}"))?;
    fs::create_dir_all(out_dir.join("coverage")).map_err(|err| format!("mkdir cov: {err}"))?;
    fs::write(out_dir.join("junit/stale.xml"), b"<old/>")
        .map_err(|err| format!("write stale junit: {err}"))?;
    fs::write(out_dir.join("junit/unrelated.xml"), b"<keep/>")
        .map_err(|err| format!("write unrelated junit: {err}"))?;
    fs::write(out_dir.join("coverage/stale.json"), b"{}")
        .map_err(|err| format!("write stale cov: {err}"))?;
    let prior_report = CiStepTimingsReport {
        artifacts: vec![
            "junit/stale.xml".to_owned(),
            "coverage/stale.json".to_owned(),
            "../outside.xml".to_owned(),
            "junit/missing.xml".to_owned(),
        ],
        ..sample_pass_report()
    };
    fs::write(out_dir.join(CI_STEP_TIMINGS_FILE_NAME), prior_report.to_pretty_json())
        .map_err(|err| format!("write stale timings: {err}"))?;

    let mut rec = CiTelemetryRecorder::start(&repo_dir, "ci", Some(&out_dir))?;
    assert!(!out_dir.join("junit/stale.xml").exists());
    assert!(out_dir.join("junit/unrelated.xml").is_file());
    assert!(!out_dir.join("coverage/stale.json").exists());
    assert!(!out_dir.join(CI_STEP_TIMINGS_FILE_NAME).exists());

    let junit_src = tmp.path.join("junit.xml");
    fs::write(&junit_src, b"<stale/>").map_err(|err| format!("write stale junit: {err}"))?;
    rec.prepare_junit_source(&junit_src)?;
    assert!(!junit_src.exists());
    // Preparing a non-existent path is a no-op; missing junit is skipped when optional and fails when required.
    rec.prepare_junit_source(&junit_src)?;
    rec.archive_junit_xml(&junit_src, "missing-optional", false)?;
    assert!(rec.archive_junit_xml(&junit_src, "missing-required", true).is_err());

    rec.record_step("test", None, None, |inner| {
        inner.record_step("test:xtask", Some("test"), Some("xtask"), |leaf| {
            fs::write(&junit_src, b"<testsuites/>")
                .map_err(|err| format!("write fresh junit: {err}"))?;
            leaf.archive_junit_xml(&junit_src, "test-xtask", true)
        })
    })?;
    rec.archive_coverage_summary("xtask", "fixed", "{\"data\":[]}")?;
    rec.finish(Ok(()))?;

    let written = fs::read_to_string(out_dir.join(CI_STEP_TIMINGS_FILE_NAME))
        .map_err(|err| format!("read timings: {err}"))?;
    let parsed: CiStepTimingsReport =
        serde_json::from_str(&written).map_err(|err| format!("parse timings: {err}"))?;
    assert_eq!(parsed.format_version, 1);
    assert_eq!(parsed.command, "ci");
    assert_eq!(parsed.outcome, CiStepOutcome::Passed);
    assert_eq!(parsed.exit_code, 0);
    assert_eq!(parsed.steps.len(), 2);
    assert_eq!(parsed.steps[0].name, "test");
    assert_eq!(parsed.steps[1].name, "test:xtask");
    assert_eq!(parsed.steps[1].parent.as_deref(), Some("test"));
    assert_eq!(parsed.steps[1].crate_name.as_deref(), Some("xtask"));
    assert_eq!(
        parsed.artifacts,
        vec!["coverage/xtask-fixed-summary.json".to_owned(), "junit/test-xtask.xml".to_owned(),]
    );

    // Failed step + failed command still writes `ci-step-timings.json` with `exit_code: 1`.
    let fail_dir = tmp.path.join("telem-fail");
    let mut fail_rec = CiTelemetryRecorder::start(&repo_dir, "deny", Some(&fail_dir))?;
    let step_err = fail_rec.record_step::<()>("deny:workspace", Some("deny"), None, |_| {
        Err("advisory found".to_owned())
    });
    assert_eq!(fail_rec.finish(step_err), Err("advisory found".to_owned()));
    let fail_json = fs::read_to_string(fail_dir.join(CI_STEP_TIMINGS_FILE_NAME))
        .map_err(|err| format!("read fail timings: {err}"))?;
    let parsed_fail: CiStepTimingsReport =
        serde_json::from_str(&fail_json).map_err(|err| format!("parse fail timings: {err}"))?;
    assert_eq!(parsed_fail.outcome, CiStepOutcome::Failed);
    assert_eq!(parsed_fail.exit_code, 1);
    assert_eq!(parsed_fail.steps[0].error.as_deref(), Some("advisory found"));
    Ok(())
}

#[test]
fn recorder_handles_stale_cleanup_and_filesystem_write_errors() -> Result<(), String> {
    let tmp = TempDirGuard::new("recorder-errors")?;
    let repo_dir = tmp.path.join("repo");
    fs::create_dir_all(&repo_dir).map_err(|err| format!("mkdir repo: {err}"))?;
    init_git_repo(&repo_dir)?;

    let file_blocker = tmp.path.join("file-blocker");
    fs::write(&file_blocker, b"x").map_err(|err| format!("write blocker: {err}"))?;
    assert!(
        CiTelemetryRecorder::start_with(
            &repo_dir,
            "ci",
            Some(&tmp.path.join("out")),
            |_| Err("git fail".to_owned()),
            WorkflowMetadata::default,
        )
        .is_err()
    );
    assert!(CiTelemetryRecorder::start(&repo_dir, "ci", Some(&file_blocker)).is_err());

    // Owned artifact relative-path guard rejects traversal, nested, empty, and foreign paths.
    assert!(is_owned_artifact_rel_path("junit/test-xtask.xml"));
    assert!(is_owned_artifact_rel_path("coverage/xtask-fixed-summary.json"));
    for unsafe_rel in [
        "flat.xml",
        "other/a.xml",
        "junit/",
        "junit/nested/a.xml",
        "junit/a\\b.xml",
        "junit/.",
        "junit/..",
    ] {
        assert!(!is_owned_artifact_rel_path(unsafe_rel), "expected rejection for `{unsafe_rel}`");
    }

    // Malformed previous `ci-step-timings.json` is cleared without deleting unrelated files.
    let malformed_dir = tmp.path.join("malformed-prior");
    fs::create_dir_all(&malformed_dir).map_err(|err| format!("mkdir malformed: {err}"))?;
    fs::write(malformed_dir.join(CI_STEP_TIMINGS_FILE_NAME), b"{not-json")
        .map_err(|err| format!("write malformed report: {err}"))?;
    fs::write(malformed_dir.join("keep.txt"), b"keep")
        .map_err(|err| format!("write keep: {err}"))?;
    drop(CiTelemetryRecorder::start(&repo_dir, "ci", Some(&malformed_dir))?);
    assert!(!malformed_dir.join(CI_STEP_TIMINGS_FILE_NAME).exists());
    assert!(malformed_dir.join("keep.txt").is_file());

    // Stale cleanup fails closed if `ci-step-timings.json` or an owned artifact is a directory.
    let bad_report_dir = tmp.path.join("bad-report-clean");
    fs::create_dir_all(bad_report_dir.join(CI_STEP_TIMINGS_FILE_NAME))
        .map_err(|err| format!("mkdir bad report: {err}"))?;
    assert!(CiTelemetryRecorder::start(&repo_dir, "ci", Some(&bad_report_dir)).is_err());

    let bad_owned_dir = tmp.path.join("bad-owned-clean");
    fs::create_dir_all(bad_owned_dir.join("junit/dir-artifact.xml"))
        .map_err(|err| format!("mkdir dir artifact: {err}"))?;
    let dir_report = CiStepTimingsReport {
        artifacts: vec!["junit/dir-artifact.xml".to_owned()],
        ..sample_pass_report()
    };
    fs::write(bad_owned_dir.join(CI_STEP_TIMINGS_FILE_NAME), dir_report.to_pretty_json())
        .map_err(|err| format!("write dir report: {err}"))?;
    assert!(CiTelemetryRecorder::start(&repo_dir, "ci", Some(&bad_owned_dir)).is_err());
    assert!(remove_if_exists_file(&bad_report_dir).is_err());

    let junit_src = tmp.path.join("junit.xml");
    fs::write(&junit_src, b"<testsuites/>").map_err(|err| format!("write junit: {err}"))?;
    let dir_as_file = tmp.path.join("dir-as-file");
    fs::create_dir_all(&dir_as_file).map_err(|err| format!("mkdir dir-as-file: {err}"))?;
    let mut err_rec =
        CiTelemetryRecorder::start(&repo_dir, "ci", Some(&tmp.path.join("telem-err")))?;
    assert!(err_rec.prepare_junit_source(&dir_as_file).is_err());
    assert!(err_rec.archive_junit_xml(&dir_as_file, "bad", false).is_err());

    assert!(write_atomic_file(&file_blocker, "out.json", b"{}").is_err());
    let write_block_dir = tmp.path.join("write-block");
    let tmp_blocker = write_block_dir.join(format!("out.json.tmp.{}", std::process::id()));
    fs::create_dir_all(&tmp_blocker).map_err(|err| format!("mkdir tmp blocker: {err}"))?;
    assert!(write_atomic_file(&write_block_dir, "out.json", b"{}").is_err());
    let rename_block_dir = tmp.path.join("rename-block");
    fs::create_dir_all(rename_block_dir.join("out.json"))
        .map_err(|err| format!("mkdir rename blocker: {err}"))?;
    assert!(write_atomic_file(&rename_block_dir, "out.json", b"{}").is_err());

    let blocked_out = tmp.path.join("blocked-out");
    let mut blocked_rec = CiTelemetryRecorder::start(&repo_dir, "ci", Some(&blocked_out))?;
    fs::write(blocked_out.join("junit"), b"not-a-dir")
        .map_err(|err| format!("write junit blocker: {err}"))?;
    fs::write(blocked_out.join("coverage"), b"not-a-dir")
        .map_err(|err| format!("write cov blocker: {err}"))?;
    assert!(blocked_rec.archive_junit_xml(&junit_src, "blocked", true).is_err());
    assert!(blocked_rec.archive_coverage_summary("xtask", "fixed", "{}").is_err());
    Ok(())
}
