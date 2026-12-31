use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;

use proptest::prelude::*;

use super::{
    CanaryCommandRunner, CanaryDefectSpec, SystemCanaryRunner, defect_spec,
    extract_logged_replay_command, inject_planted_defect, parse_args, parse_replay_command_args,
    run, run_with_deps, verify_babl_f_report, verify_replay_output,
    verify_signal_log_and_extract_replay, verify_watch_report,
};
use crate::domain::{
    CanaryWindowSize, DstCanarySelection, DstCanaryTarget, MAX_CANARY_PASS_BUDGET_SECS,
    MAX_CANARY_WINDOW_SIZE, MIN_CANARY_PASS_BUDGET_SECS, MIN_CANARY_WINDOW_SIZE,
};
use crate::merge_pr::CommandOutput;

const SAMPLE_COMMIT: &str = "abcdef0123456789abcdef0123456789abcdef01";
const SAMPLE_HEX: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct FailWriter {
    fail_after_newlines: usize,
    seen_newlines: usize,
}

impl io::Write for FailWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.seen_newlines >= self.fail_after_newlines {
            return Err(io::Error::other("injected write failure"));
        }
        for &b in buf {
            if b == b'\n' {
                self.seen_newlines += 1;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn ok_out(stdout: impl Into<String>) -> CommandOutput {
    CommandOutput { status_code: Some(0), stdout: stdout.into(), stderr: String::new() }
}

fn err_out(stdout: impl Into<String>, stderr: impl Into<String>) -> CommandOutput {
    CommandOutput { status_code: Some(1), stdout: stdout.into(), stderr: stderr.into() }
}

fn replay_for(spec: CanaryDefectSpec, seed: u64) -> String {
    format!(
        "cargo xtask dst --profile bounded --start-seed {seed} --seeds 1 --trials 8 --filter 'test(=seed_window::{})'",
        spec.track
    )
}

fn watch_json_for(commit_oid: &str, w: CanaryWindowSize) -> String {
    let c = u64::from(w.as_u8());
    let w2 = w.second_window_start();
    let w2_next = w.second_window_next();
    serde_json::json!({
        "format_version": 2,
        "stop_reason": "max_cycles_reached",
        "cycles_executed": 2,
        "passes": [
            { "commit_oid": commit_oid, "pass": "static_verify", "outcome": "passed" },
            {
                "commit_oid": commit_oid,
                "pass": "dst_sweep",
                "outcome": "passed",
                "seed_window": { "start_seed": 0, "seed_count": c, "next_seed": w2 }
            },
            {
                "commit_oid": commit_oid,
                "pass": "dst_sweep",
                "outcome": "oracle_failed",
                "seed_window": { "start_seed": w2, "seed_count": c, "next_seed": w2_next }
            }
        ]
    })
    .to_string()
}

fn signal_jsonl_for(commit_oid: &str, spec: CanaryDefectSpec, w: CanaryWindowSize) -> String {
    let seed = w.target_seed();
    let c = u64::from(w.as_u8());
    let w2 = w.second_window_start();
    let w2_next = w.second_window_next();
    let replay = replay_for(spec, seed);
    let summary = format!(
        "sym watch dst_sweep failed: track={} seed={seed} trials=8 repeats=true artifact=sha256:{SAMPLE_HEX} replay=\"{replay}\" error={}",
        spec.track, spec.defect_marker
    );
    let pass_line = serde_json::json!({
        "format_version": 2,
        "event": {
            "commit_oid": commit_oid,
            "source": "static_verify",
            "status": "observed",
            "body": { "kind": "observation", "summary": "ok" }
        }
    });
    let fail_line = serde_json::json!({
        "format_version": 2,
        "event": {
            "commit_oid": commit_oid,
            "source": "dst_sweep",
            "status": "observed",
            "body": {
                "kind": "observation",
                "summary": summary,
                "witness": {
                    "witness_kind": "dst_seed",
                    "seed": seed,
                    "scenario": "@SIM-30",
                    "artifact_digest": format!("sha256:{SAMPLE_HEX}"),
                }
            }
        },
        "seed_window": { "start_seed": w2, "seed_count": c, "next_seed": w2_next }
    });
    format!("\n{pass_line}\n{fail_line}\n")
}

fn babl_f_json_for(spec: CanaryDefectSpec, seed: u64) -> String {
    let summary = format!("track={} seed={seed} error={}", spec.track, spec.defect_marker);
    serde_json::json!({
        "format_version": 1,
        "subcommand": "report",
        "total_events": 3,
        "clusters": [{
            "sample_summary": summary,
            "representative_witness": {
                "witness_kind": "dst_seed",
                "seed": seed,
                "scenario": "@SIM-30",
                "artifact_digest": format!("sha256:{SAMPLE_HEX}"),
            }
        }],
        "orthogonal_challenges": [{
            "kind": "disconfirming_counterexample",
            "summary": summary,
            "witness": {
                "witness_kind": "dst_seed",
                "seed": seed,
                "scenario": "@SIM-30",
                "artifact_digest": format!("sha256:{SAMPLE_HEX}"),
            }
        }]
    })
    .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropFault {
    None,
    BuildStderr,
    BuildStdoutOnly,
    BuildSpawnErr,
    WorktreeAdd,
    OmitFile,
    BadAnchor,
    ReadonlyFile,
    GitAdd,
    GitCommit,
    RevParse,
    WatchFail,
    BadWatch,
    SkipLog,
    BadLog,
    BadReplay,
    ReplayOk,
    ReplayErr,
    BablFFail,
    BadBabl,
}

const ALL_PROP_FAULTS: &[PropFault] = &[
    PropFault::BuildStderr,
    PropFault::BuildStdoutOnly,
    PropFault::BuildSpawnErr,
    PropFault::WorktreeAdd,
    PropFault::OmitFile,
    PropFault::BadAnchor,
    PropFault::ReadonlyFile,
    PropFault::GitAdd,
    PropFault::GitCommit,
    PropFault::RevParse,
    PropFault::WatchFail,
    PropFault::BadWatch,
    PropFault::SkipLog,
    PropFault::BadLog,
    PropFault::BadReplay,
    PropFault::ReplayOk,
    PropFault::ReplayErr,
    PropFault::BablFFail,
    PropFault::BadBabl,
];

struct PropRunner {
    window_size: CanaryWindowSize,
    targets: VecDeque<DstCanaryTarget>,
    current: Option<DstCanaryTarget>,
    fault: PropFault,
}

impl PropRunner {
    fn new(targets: &[DstCanaryTarget], window_size: CanaryWindowSize, fault: PropFault) -> Self {
        Self { window_size, targets: targets.iter().copied().collect(), current: None, fault }
    }

    fn handle_wt_add(&mut self, wt_dir: &Path) -> Result<CommandOutput, String> {
        if self.fault == PropFault::WorktreeAdd {
            return Ok(err_out("", "wt fail"));
        }
        let target = self.targets.pop_front().unwrap_or(DstCanaryTarget::Kernel);
        self.current = Some(target);
        let spec = defect_spec(target);
        let file_path = wt_dir.join(spec.relative_path);
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if self.fault != PropFault::OmitFile {
            let content = if self.fault == PropFault::BadAnchor {
                "// missing\n".to_owned()
            } else {
                format!("{}\n", spec.anchor)
            };
            fs::write(&file_path, content).map_err(|e| e.to_string())?;
            if self.fault == PropFault::ReadonlyFile {
                let mut perms = fs::metadata(&file_path).map_err(|e| e.to_string())?.permissions();
                perms.set_readonly(true);
                fs::set_permissions(&file_path, perms).map_err(|e| e.to_string())?;
            }
        }
        Ok(ok_out(""))
    }

    fn handle_watch(&self, args: &[&str], spec: CanaryDefectSpec) -> Result<CommandOutput, String> {
        if self.fault == PropFault::WatchFail {
            return Ok(err_out("", "watch fail"));
        }
        if self.fault != PropFault::SkipLog
            && let Some(pos) = args.iter().position(|&a| a == "--signal-log")
            && let Some(log_raw) = args.get(pos + 1)
        {
            let log_path = Path::new(log_raw);
            let jsonl = match self.fault {
                PropFault::BadLog => "{bad".to_owned(),
                PropFault::BadReplay => signal_jsonl_for(SAMPLE_COMMIT, spec, self.window_size)
                    .replace(&replay_for(spec, self.window_size.target_seed()), "git status"),
                _ => signal_jsonl_for(SAMPLE_COMMIT, spec, self.window_size),
            };
            fs::write(log_path, jsonl).map_err(|e| e.to_string())?;
            if let Some(parent) = log_path.parent() {
                let art_dir = parent.join("artifacts");
                fs::create_dir_all(&art_dir).map_err(|e| e.to_string())?;
                fs::write(art_dir.join(format!("sha256_{SAMPLE_HEX}")), "log")
                    .map_err(|e| e.to_string())?;
            }
        }
        if self.fault == PropFault::BadWatch {
            return Ok(ok_out("{}"));
        }
        Ok(ok_out(watch_json_for(SAMPLE_COMMIT, self.window_size)))
    }
}

impl CanaryCommandRunner for PropRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[&str],
        _cwd: &Path,
        _envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        let spec = defect_spec(self.current.unwrap_or(DstCanaryTarget::Kernel));
        match (program, args.first().copied(), args.get(1).copied()) {
            ("cargo", Some("build"), _) => match self.fault {
                PropFault::BuildSpawnErr => Err("spawn fail".to_owned()),
                PropFault::BuildStdoutOnly => Ok(err_out("build failed", "")),
                PropFault::BuildStderr => Ok(err_out("", "build failed")),
                _ => Ok(ok_out("ok")),
            },
            ("git", Some("worktree"), Some("add")) => self.handle_wt_add(Path::new(args[4])),
            ("git", Some("add"), _) => {
                Ok(if self.fault == PropFault::GitAdd { err_out("", "add") } else { ok_out("") })
            }
            ("git", Some("rev-parse"), _) => Ok(if self.fault == PropFault::RevParse {
                err_out("", "rev")
            } else {
                ok_out(format!("{SAMPLE_COMMIT}\n"))
            }),
            ("git", _, _) if args.contains(&"commit") => {
                Ok(if self.fault == PropFault::GitCommit {
                    err_out("", "commit")
                } else {
                    ok_out("")
                })
            }
            ("git", _, _) => Ok(ok_out("")),
            (_, Some("watch"), _) => self.handle_watch(args, spec),
            ("cargo", Some("xtask"), Some("dst")) => match self.fault {
                PropFault::ReplayErr => Err("spawn fail".to_owned()),
                PropFault::ReplayOk => Ok(ok_out("pass")),
                _ => {
                    let seed = self.window_size.target_seed();
                    let replay = replay_for(spec, seed);
                    Ok(err_out(
                        "",
                        format!(
                            "DST-FAILURE track={} seed={seed} trials=8 repeats=true replay=\"{replay}\" error={}\n",
                            spec.track, spec.defect_marker
                        ),
                    ))
                }
            },
            (_, Some("babl-f"), _) => match self.fault {
                PropFault::BablFFail => Ok(err_out("", "babl fail")),
                PropFault::BadBabl => Ok(ok_out("{}")),
                _ => Ok(ok_out(babl_f_json_for(spec, self.window_size.target_seed()))),
            },
            _ => Err("unexpected call".to_owned()),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn parse_args_and_defect_injection_preserve_all_bounds(
        sel_idx in 0usize..4,
        win_raw in MIN_CANARY_WINDOW_SIZE..=MAX_CANARY_WINDOW_SIZE,
        budget_raw in MIN_CANARY_PASS_BUDGET_SECS..=MAX_CANARY_PASS_BUDGET_SECS,
        use_eq in any::<bool>(),
        dry_run in any::<bool>(),
    ) {
        let sel = DstCanarySelection::members()[sel_idx];
        prop_assert!(parse_args(&[]).is_ok());

        let mut args = if use_eq {
            vec![
                format!("--target={}", sel.as_str()),
                format!("--seeds-per-window={win_raw}"),
                format!("--pass-budget-secs={budget_raw}"),
            ]
        } else {
            vec![
                "--target".to_owned(),
                sel.as_str().to_owned(),
                "--seeds-per-window".to_owned(),
                win_raw.to_string(),
                "--pass-budget-secs".to_owned(),
                budget_raw.to_string(),
            ]
        };
        if dry_run {
            args.push("--dry-run".to_owned());
        }
        let parsed = parse_args(&args);
        prop_assert!(parsed.is_ok());
        if let Ok(cfg) = parsed {
            prop_assert_eq!(cfg.selection, sel);
            prop_assert_eq!(cfg.window_size.as_u8(), win_raw);
            prop_assert_eq!(cfg.pass_budget.as_u16(), budget_raw);
            prop_assert_eq!(cfg.dry_run, dry_run);
        }

        for bad in [
            vec!["--target"],
            vec!["--target=nope"],
            vec!["--target=kernel", "--target=app"],
            vec!["--seeds-per-window"],
            vec!["--seeds-per-window=abc"],
            vec!["--seeds-per-window=0"],
            vec!["--seeds-per-window=17"],
            vec!["--seeds-per-window=2", "--seeds-per-window=3"],
            vec!["--pass-budget-secs"],
            vec!["--pass-budget-secs=abc"],
            vec!["--pass-budget-secs=29"],
            vec!["--pass-budget-secs=3601"],
            vec!["--pass-budget-secs=60", "--pass-budget-secs=90"],
            vec!["--bad"],
        ] {
            let owned: Vec<String> = bad.into_iter().map(str::to_owned).collect();
            prop_assert!(parse_args(&owned).is_err());
        }

        for &target in DstCanaryTarget::members() {
            let spec = defect_spec(target);
            let win = CanaryWindowSize::from_u8(win_raw).unwrap_or_else(CanaryWindowSize::default_window);
            let seed = win.target_seed();
            let src = format!("// header\n{}\n", spec.anchor);
            let mutated = inject_planted_defect(&src, target, seed);
            prop_assert!(mutated.as_ref().is_ok_and(|s| s.contains(spec.defect_marker)));
            prop_assert!(inject_planted_defect("missing", target, seed).is_err());
            let dup = format!("{}\n{}\n", spec.anchor, spec.anchor);
            prop_assert!(inject_planted_defect(&dup, target, seed).is_err());
        }
    }

    #[test]
    fn verifiers_and_scripted_runner_cover_all_success_and_error_paths(
        win_raw in 1u8..=4,
        case_id in 0u64..1000,
    ) {
        let w = CanaryWindowSize::from_u8(win_raw).unwrap_or_else(CanaryWindowSize::default_window);
        let seed = w.target_seed();
        let spec = defect_spec(DstCanaryTarget::Kernel);
        let tmp = std::env::temp_dir().join(format!(
            "xtask-dst-canary-prop-{}-{case_id}-{win_raw}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&tmp));
        prop_assert!(fs::create_dir_all(&tmp).is_ok());

        prop_assert!(run(&tmp, &["--dry-run".to_owned()]).is_ok());
        prop_assert!(run(&tmp, &["--invalid".to_owned()]).is_err());
        let mut sys = SystemCanaryRunner;
        prop_assert!(sys.run("sh", &["-c", "echo $P"], &tmp, &[("P", "v")]).is_ok_and(|o| o.success()));
        #[cfg(unix)]
        {
            let env_out = sys.run("env", &[], &tmp, &[]).map_err(TestCaseError::fail)?;
            prop_assert!(env_out.success());
            prop_assert!(
                !env_out.stdout.lines().any(|line| line.starts_with("CARGO_TARGET_DIR="))
            );
            let explicit_out = sys
                .run(
                    "sh",
                    &["-c", "printf %s \"$CARGO_TARGET_DIR\""],
                    &tmp,
                    &[("CARGO_TARGET_DIR", "/isolated/target")],
                )
                .map_err(TestCaseError::fail)?;
            prop_assert!(explicit_out.success());
            prop_assert_eq!(explicit_out.stdout, "/isolated/target");
        }
        prop_assert!(sys.run("/nonexistent-symbiote-canary-prop", &[], &tmp, &[]).is_err());

        let wj = watch_json_for(SAMPLE_COMMIT, w);
        let no_passes = r#"{"format_version":2,"stop_reason":"max_cycles_reached","cycles_executed":2}"#;
        prop_assert!(verify_watch_report(&wj, SAMPLE_COMMIT, w).is_ok());
        for bad_w in [
            "bad".to_owned(),
            wj.replace("\"format_version\":2", "\"format_version\":9"),
            wj.replace("max_cycles_reached", "interrupted"),
            wj.replace("\"cycles_executed\":2", "\"cycles_executed\":3"),
            no_passes.to_owned(),
            wj.replace("static_verify", "other"),
            wj.replace("\"start_seed\":0", "\"start_seed\":99"),
            wj.replace("\"outcome\":\"oracle_failed\"", "\"outcome\":\"passed\""),
        ] {
            prop_assert!(verify_watch_report(&bad_w, SAMPLE_COMMIT, w).is_err());
        }

        let replay = replay_for(spec, seed);
        let with_replay = format!("replay=\"{replay}\"");
        prop_assert_eq!(extract_logged_replay_command(&with_replay), Ok(replay.clone()));
        prop_assert!(extract_logged_replay_command("none").is_err());
        prop_assert!(extract_logged_replay_command("replay=\"open").is_err());
        prop_assert!(extract_logged_replay_command("replay=\"\"").is_err());
        prop_assert!(parse_replay_command_args(&replay).is_ok());
        prop_assert!(parse_replay_command_args("cargo  xtask dst --seeds 1").is_ok());
        prop_assert!(parse_replay_command_args("").is_err());
        prop_assert!(parse_replay_command_args("cargo xtask dst 'open").is_err());
        prop_assert!(parse_replay_command_args("cargo verify").is_err());

        let log_path = tmp.join("babl-f-signals.jsonl");
        let art_dir = tmp.join("artifacts");
        prop_assert!(fs::create_dir_all(&art_dir).is_ok());
        let art_file = art_dir.join(format!("sha256_{SAMPLE_HEX}"));
        prop_assert!(fs::write(&art_file, "out").is_ok());
        let jsonl = signal_jsonl_for(SAMPLE_COMMIT, spec, w);
        prop_assert!(verify_signal_log_and_extract_replay(&jsonl, SAMPLE_COMMIT, spec, w, &log_path).is_ok());
        let fail_rec_str = jsonl.lines().nth(2).unwrap_or("{}");
        let mut no_summary_val: serde_json::Value =
            serde_json::from_str(fail_rec_str).unwrap_or(serde_json::Value::Null);
        drop(no_summary_val["event"]["body"].as_object_mut().and_then(|m| m.remove("summary")));
        let mut no_digest_val: serde_json::Value =
            serde_json::from_str(fail_rec_str).unwrap_or(serde_json::Value::Null);
        drop(
            no_digest_val["event"]["body"]["witness"]
                .as_object_mut()
                .and_then(|m| m.remove("artifact_digest")),
        );
        for bad_j in [
            "{bad".to_owned(),
            String::new(),
            jsonl.replace(&format!("\"start_seed\":{}", w.second_window_start()), "\"start_seed\":99"),
            no_summary_val.to_string(),
            jsonl.replace("repeats=true", "repeats=false"),
            jsonl.replace("replay=\\\"", "other=\\\""),
            jsonl.replace("sha256:", "md5:"),
            no_digest_val.to_string(),
        ] {
            prop_assert!(verify_signal_log_and_extract_replay(&bad_j, SAMPLE_COMMIT, spec, w, &log_path).is_err());
        }
        prop_assert!(fs::remove_file(&art_file).is_ok());
        prop_assert!(verify_signal_log_and_extract_replay(&jsonl, SAMPLE_COMMIT, spec, w, &log_path).is_err());
        prop_assert!(verify_signal_log_and_extract_replay(&jsonl, SAMPLE_COMMIT, spec, w, Path::new("babl-f-signals.jsonl")).is_err());

        let fail_line = format!("DST-FAILURE track={} seed={seed} trials=8 repeats=true error={}", spec.track, spec.defect_marker);
        prop_assert!(verify_replay_output(&err_out(&fail_line, ""), spec, seed).is_ok());
        prop_assert!(verify_replay_output(&err_out("", &fail_line), spec, seed).is_ok());
        prop_assert!(verify_replay_output(&ok_out(&fail_line), spec, seed).is_err());
        prop_assert!(verify_replay_output(&err_out("other", ""), spec, seed).is_err());

        let bj = babl_f_json_for(spec, seed);
        let no_clusters = r#"{"format_version":1,"subcommand":"report"}"#;
        prop_assert!(verify_babl_f_report(&bj, spec, seed).is_ok());
        for bad_b in [
            "bad".to_owned(),
            bj.replace("\"format_version\":1", "\"format_version\":9"),
            bj.replace("\"subcommand\":\"report\"", "\"subcommand\":\"propose\""),
            no_clusters.to_owned(),
            bj.replace("\"clusters\":[", "\"clusters\":[],\"z\":["),
            bj.replace("\"orthogonal_challenges\":[", "\"z\":["),
            bj.replace("disconfirming_counterexample", "other"),
        ] {
            prop_assert!(verify_babl_f_report(&bad_b, spec, seed).is_err());
        }

        let scratch = tmp.join("scratch");
        prop_assert!(fs::create_dir_all(&scratch).is_ok());
        let win_arg = format!("--seeds-per-window={win_raw}");
        let mut r = PropRunner::new(DstCanaryTarget::members(), w, PropFault::None);
        prop_assert!(run_with_deps(&tmp, std::slice::from_ref(&win_arg), &scratch, &mut r, &mut Vec::new()).is_ok());

        let mut r_dry = PropRunner::new(&[], w, PropFault::None);
        let mut fw0 = FailWriter { fail_after_newlines: 0, seen_newlines: 0 };
        let mut fw1 = FailWriter { fail_after_newlines: 1, seen_newlines: 0 };
        prop_assert!(run_with_deps(&tmp, &["--dry-run".to_owned()], &scratch, &mut r_dry, &mut fw0).is_err());
        prop_assert!(run_with_deps(&tmp, &["--dry-run".to_owned()], &scratch, &mut r_dry, &mut fw1).is_err());

        let mut r_out = PropRunner::new(&[DstCanaryTarget::Kernel], w, PropFault::None);
        let mut fw2 = FailWriter { fail_after_newlines: 1, seen_newlines: 0 };
        prop_assert!(run_with_deps(&tmp, &["--target=kernel".to_owned(), win_arg.clone()], &scratch, &mut r_out, &mut fw2).is_err());

        for &fault in ALL_PROP_FAULTS {
            let mut rf = PropRunner::new(&[DstCanaryTarget::Kernel], w, fault);
            prop_assert!(run_with_deps(&tmp, &["--target=kernel".to_owned(), win_arg.clone()], &scratch, &mut rf, &mut Vec::new()).is_err());
        }

        let blocker = tmp.join("file-blocker");
        prop_assert!(fs::write(&blocker, "x").is_ok());
        let mut rf_d = PropRunner::new(&[DstCanaryTarget::Kernel], w, PropFault::None);
        prop_assert!(run_with_deps(&tmp, &["--target=kernel".to_owned(), win_arg], &blocker, &mut rf_d, &mut Vec::new()).is_err());

        drop(fs::remove_dir_all(&tmp));
    }
}
