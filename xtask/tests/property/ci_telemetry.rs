#![expect(
    clippy::disallowed_methods,
    reason = "property tests create isolated temp directories and git fixtures"
)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use proptest::prelude::*;

use super::{
    CI_STEP_TIMINGS_FILE_NAME, CI_STEP_TIMINGS_FORMAT_VERSION, CiStepOutcome, CiStepTiming,
    CiStepTimingsReport, CiTelemetryRecorder, WorkflowMetadata, combine_primary_and_telemetry,
    duration_to_ms, effective_nextest_profile, is_junit_enabled_profile,
    is_owned_artifact_rel_path, nextest_junit_path, parse_git_identities, parse_telemetry_dir,
    resolve_git_identities, sanitize_artifact_slug, summarize_error, telemetry_dir_from_env,
    write_atomic_file,
};

fn fresh_temp_dir(label: &str) -> std::path::PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir()
        .join(format!("xtask-ci-telem-prop-{label}-{}-{id}", std::process::id()));
    drop(fs::remove_dir_all(&path));
    drop(fs::create_dir_all(&path));
    path
}

fn init_repo(dir: &Path) -> bool {
    let run = |args: &[&str]| {
        Command::new("git")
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
            .is_ok_and(|out| out.status.success())
    };
    run(&["init", "-q"])
        && fs::write(dir.join("f.txt"), "hi\n").is_ok()
        && run(&["add", "f.txt"])
        && run(&["commit", "-qm", "Add f"])
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn ci_telemetry_preserves_roundtrip_and_fail_closed_contracts(
        slug in "[a-zA-Z0-9:./ _-]{1,24}",
        duration_ms in 0u64..100_000,
        passed in any::<bool>(),
        xtask in any::<bool>(),
        llvm_cov in any::<bool>(),
    ) {
        // Pure parsers and helpers.
        prop_assert_eq!(parse_telemetry_dir(None), None);
        prop_assert_eq!(parse_telemetry_dir(Some(OsStr::new("  "))), None);
        prop_assert!(parse_telemetry_dir(Some(OsStr::new("/tmp/x"))).is_some());
        drop(telemetry_dir_from_env());

        let map = BTreeMap::from([
            ("GITHUB_REPOSITORY", " dkubb/symbiote ".to_owned()),
            ("GITHUB_WORKFLOW", "CI".to_owned()),
            ("GITHUB_JOB", " ".to_owned()),
            ("GITHUB_RUN_ID", "77".to_owned()),
            ("GITHUB_RUN_ATTEMPT", "1".to_owned()),
            ("GITHUB_REF_NAME", "main".to_owned()),
            ("GITHUB_EVENT_NAME", "pull_request".to_owned()),
            ("RUNNER_OS", "Linux".to_owned()),
            ("RUNNER_ARCH", "X64".to_owned()),
        ]);
        let workflow = WorkflowMetadata::from_lookup(|k| map.get(k).cloned());
        drop(WorkflowMetadata::from_env());
        prop_assert_eq!(workflow.repository.as_deref(), Some("dkubb/symbiote"));
        prop_assert!(workflow.job.is_none());

        // Git OID parsing: 40-char, 64-char, and every failure arm.
        let oid40_a = "1".repeat(40);
        let oid40_b = "2".repeat(40);
        let oid64_a = "a".repeat(64);
        let oid64_b = "b".repeat(64);
        let valid_40 = format!("{oid40_a}\n{oid40_b}\n");
        let valid_64 = format!("{oid64_a}\n{oid64_b}\n");
        let one_line = format!("{oid40_a}\n");
        let three_lines = format!("{oid40_a}\n{oid40_b}\n{oid40_a}\n");
        let bad_first = format!("bad\n{oid40_b}\n");
        let bad_second = format!("{oid40_a}\nbad\n");
        let non_hex = format!("{}\n{oid40_b}\n", "z".repeat(40));
        prop_assert!(parse_git_identities(valid_40.as_bytes()).is_ok());
        prop_assert!(parse_git_identities(valid_64.as_bytes()).is_ok());
        prop_assert!(parse_git_identities(&[0xff]).is_err());
        prop_assert!(parse_git_identities(b"").is_err());
        prop_assert!(parse_git_identities(one_line.as_bytes()).is_err());
        prop_assert!(parse_git_identities(three_lines.as_bytes()).is_err());
        prop_assert!(parse_git_identities(bad_first.as_bytes()).is_err());
        prop_assert!(parse_git_identities(bad_second.as_bytes()).is_err());
        prop_assert!(parse_git_identities(non_hex.as_bytes()).is_err());

        // Duration, error summary, slug sanitization.
        prop_assert_eq!(duration_to_ms(Duration::from_millis(duration_ms)), duration_ms);
        prop_assert_eq!(duration_to_ms(Duration::new(u64::MAX, 999_999_999)), u64::MAX);
        prop_assert_eq!(summarize_error(" ok "), "ok");
        prop_assert!(summarize_error(&"é".repeat(300)).ends_with("..."));
        let safe_slug = sanitize_artifact_slug(&slug);
        prop_assert!(safe_slug.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')));

        // JUnit path matrix.
        let root = Path::new("/repo");
        drop(nextest_junit_path(root, xtask, None));
        drop(nextest_junit_path(root, !xtask, Some(OsStr::new("ci"))));
        drop(nextest_junit_path(root, true, Some(OsStr::new(" "))));
        for unsafe_profile in ["/abs", "../up", "a\\b", ".", ".."] {
            prop_assert_eq!(effective_nextest_profile(Some(OsStr::new(unsafe_profile))), "default");
        }
        prop_assert!(is_junit_enabled_profile(Some(OsStr::new("ci"))));
        prop_assert!(!is_junit_enabled_profile(None));
        let _ = llvm_cov;

        // Error combination matrix.
        prop_assert!(combine_primary_and_telemetry(Ok(()), Ok(())).is_ok());
        prop_assert!(combine_primary_and_telemetry(Ok(()), Err("t".to_owned())).is_err());
        prop_assert!(combine_primary_and_telemetry(Err("p".to_owned()), Ok(())).is_err());
        prop_assert!(combine_primary_and_telemetry(Err("p".to_owned()), Err("t".to_owned())).is_err());

        // Report roundtrip for both passed and failed, with and without artifacts.
        let outcome = if passed { CiStepOutcome::Passed } else { CiStepOutcome::Failed };
        let report = CiStepTimingsReport {
            format_version: CI_STEP_TIMINGS_FORMAT_VERSION,
            command: "ci".to_owned(),
            commit_sha: oid40_a,
            tree_hash: oid40_b,
            workflow,
            outcome,
            exit_code: u8::from(!passed),
            total_duration_ms: duration_ms,
            steps: vec![CiStepTiming {
                name: safe_slug.clone(),
                parent: Some("test".to_owned()),
                crate_name: Some("xtask".to_owned()),
                duration_ms,
                outcome,
                error: (!passed).then(|| "failed".to_owned()),
            }],
            artifacts: if passed { vec!["junit/x.xml".to_owned()] } else { Vec::new() },
        };
        let rendered = report.to_pretty_json();
        let reparsed: Result<CiStepTimingsReport, _> = serde_json::from_str(&rendered);
        prop_assert_eq!(reparsed.ok(), Some(report));

        // Live recorder lifecycle & filesystem error arms.
        let tmp = fresh_temp_dir("life");
        let repo = tmp.join("repo");
        drop(fs::create_dir_all(&repo));
        prop_assert!(init_repo(&repo));
        prop_assert!(resolve_git_identities(&repo).is_ok());
        prop_assert!(resolve_git_identities(&tmp).is_err());
        prop_assert!(resolve_git_identities(&tmp.join("missing")).is_err());

        // Disabled path.
        let mut disabled = CiTelemetryRecorder::start(&repo, "ci", None).unwrap_or_else(|_| CiTelemetryRecorder::disabled());
        prop_assert!(disabled.prepare_junit_source(&tmp.join("none.xml")).is_ok());
        prop_assert!(disabled.archive_junit_xml(&tmp.join("none.xml"), &safe_slug, true).is_ok());
        let empty_json = "{}";
        let disabled_cov = disabled.archive_coverage_summary("xtask", "fixed", empty_json);
        prop_assert!(disabled_cov.is_ok());
        prop_assert!(disabled.finish(Ok(())).is_ok());

        // Owned artifact relative-path guard.
        prop_assert!(is_owned_artifact_rel_path("junit/a.xml"));
        prop_assert!(is_owned_artifact_rel_path("coverage/a.json"));
        for bad_rel in ["flat", "other/a", "junit/", "junit/a/b", "junit/a\\b", "junit/.", "junit/.."] {
            prop_assert!(!is_owned_artifact_rel_path(bad_rel));
        }

        // Start error paths (git fail, blocker file, stale cleanup errors).
        prop_assert!(
            CiTelemetryRecorder::start_with(
                &repo,
                "ci",
                Some(&tmp.join("o")),
                |_| Err("no git".to_owned()),
                WorkflowMetadata::default,
            )
            .is_err()
        );
        let blocker = tmp.join("blocker");
        drop(fs::write(&blocker, b"x"));
        prop_assert!(CiTelemetryRecorder::start(&repo, "ci", Some(&blocker)).is_err());

        let bad_r = tmp.join("bad-r");
        drop(fs::create_dir_all(bad_r.join(CI_STEP_TIMINGS_FILE_NAME)));
        prop_assert!(CiTelemetryRecorder::start(&repo, "ci", Some(&bad_r)).is_err());

        let bad_owned = tmp.join("bad-owned");
        drop(fs::create_dir_all(bad_owned.join("junit/blocked.xml")));
        let bad_owned_json = CiStepTimingsReport {
            format_version: CI_STEP_TIMINGS_FORMAT_VERSION,
            command: "ci".to_owned(),
            commit_sha: "1".repeat(40),
            tree_hash: "2".repeat(40),
            workflow: WorkflowMetadata::default(),
            outcome: CiStepOutcome::Passed,
            exit_code: 0,
            total_duration_ms: 1,
            steps: Vec::new(),
            artifacts: vec!["junit/blocked.xml".to_owned()],
        }
        .to_pretty_json();
        drop(fs::write(bad_owned.join(CI_STEP_TIMINGS_FILE_NAME), bad_owned_json));
        prop_assert!(CiTelemetryRecorder::start(&repo, "ci", Some(&bad_owned)).is_err());

        // Malformed previous report is cleaned safely without deleting unrelated files.
        let mal_dir = tmp.join("mal-dir");
        drop(fs::create_dir_all(&mal_dir));
        drop(fs::write(mal_dir.join(CI_STEP_TIMINGS_FILE_NAME), b"{bad"));
        drop(fs::write(mal_dir.join("unrelated.txt"), b"ok"));
        prop_assert!(CiTelemetryRecorder::start(&repo, "ci", Some(&mal_dir)).is_ok());
        prop_assert!(mal_dir.join("unrelated.txt").is_file());

        // Enabled path: surgical owned-only stale cleanup on reuse, pass and fail + prepare/archive/write errors.
        let out_dir = tmp.join("out");
        drop(fs::create_dir_all(out_dir.join("junit")));
        drop(fs::create_dir_all(out_dir.join("coverage")));
        drop(fs::write(out_dir.join("junit/old.xml"), b"<old/>"));
        drop(fs::write(out_dir.join("junit/unrelated.xml"), b"<keep/>"));
        drop(fs::write(out_dir.join("coverage/old.json"), empty_json.as_bytes()));
        let prev_json = CiStepTimingsReport {
            format_version: CI_STEP_TIMINGS_FORMAT_VERSION,
            command: "ci".to_owned(),
            commit_sha: "1".repeat(40),
            tree_hash: "2".repeat(40),
            workflow: WorkflowMetadata::default(),
            outcome: CiStepOutcome::Passed,
            exit_code: 0,
            total_duration_ms: 1,
            steps: Vec::new(),
            artifacts: vec![
                "junit/old.xml".to_owned(),
                "junit/missing.xml".to_owned(),
                "coverage/old.json".to_owned(),
                "../ignored".to_owned(),
            ],
        }
        .to_pretty_json();
        drop(fs::write(out_dir.join(CI_STEP_TIMINGS_FILE_NAME), prev_json));
        let rec_res = CiTelemetryRecorder::start(&repo, "ci", Some(&out_dir));
        prop_assert!(rec_res.is_ok());
        prop_assert!(!out_dir.join("junit/old.xml").exists());
        prop_assert!(out_dir.join("junit/unrelated.xml").is_file());
        if let Ok(mut rec) = rec_res {
            let junit = tmp.join("junit.xml");
            drop(fs::write(&junit, b"<stale/>"));
            prop_assert!(rec.prepare_junit_source(&junit).is_ok());
            prop_assert!(rec.prepare_junit_source(&junit).is_ok());
            prop_assert!(rec.archive_junit_xml(&junit, &safe_slug, false).is_ok());
            prop_assert!(rec.archive_junit_xml(&junit, &safe_slug, true).is_err());
            drop(fs::write(&junit, b"<testsuites/>"));
            let step_res = rec.record_step("step", None, None, |r| {
                r.archive_junit_xml(&junit, &safe_slug, true)?;
                r.archive_coverage_summary("xtask", "fixed", empty_json)?;
                if passed { Ok(()) } else { Err("step boom".to_owned()) }
            });
            let finished = rec.finish(step_res);
            prop_assert_eq!(finished.is_ok(), passed);
            prop_assert!(out_dir.join(CI_STEP_TIMINGS_FILE_NAME).is_file());
        }

        // Directory error paths & atomic write failures.
        let dir_as_file = tmp.join("dirfile");
        drop(fs::create_dir_all(&dir_as_file));
        if let Ok(mut erec) = CiTelemetryRecorder::start(&repo, "ci", Some(&tmp.join("eout"))) {
            prop_assert!(erec.prepare_junit_source(&dir_as_file).is_err());
            prop_assert!(erec.archive_junit_xml(&dir_as_file, "x", false).is_err());
        }
        let blocker_write = write_atomic_file(&blocker, "a.json", empty_json.as_bytes());
        prop_assert!(blocker_write.is_err());
        let wblock = tmp.join("wblock");
        drop(fs::create_dir_all(wblock.join(format!("a.json.tmp.{}", std::process::id()))));
        let wblock_write = write_atomic_file(&wblock, "a.json", empty_json.as_bytes());
        prop_assert!(wblock_write.is_err());
        let rblock = tmp.join("rblock");
        drop(fs::create_dir_all(rblock.join("a.json")));
        let rblock_write = write_atomic_file(&rblock, "a.json", empty_json.as_bytes());
        prop_assert!(rblock_write.is_err());

        let bout = tmp.join("bout");
        if let Ok(mut brec) = CiTelemetryRecorder::start(&repo, "ci", Some(&bout)) {
            drop(fs::write(bout.join("junit"), b"x"));
            drop(fs::write(bout.join("coverage"), b"x"));
            let junit = tmp.join("j2.xml");
            drop(fs::write(&junit, b"<t/>"));
            prop_assert!(brec.archive_junit_xml(&junit, "x", true).is_err());
            let cov_err = brec.archive_coverage_summary("xtask", "fixed", empty_json);
            prop_assert!(cov_err.is_err());
        }

        drop(fs::remove_dir_all(&tmp));
    }
}
