use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    CanaryCommandRunner, CanaryDefectSpec, DstCanaryConfig, ISOLATED_TARGET_SUBDIR,
    SystemCanaryRunner, defect_spec, extract_logged_replay_command, inject_planted_defect,
    parse_args, parse_replay_command_args, run, run_with_deps, verify_babl_f_report,
    verify_replay_output, verify_signal_log_and_extract_replay, verify_watch_report,
};
use crate::domain::{
    CanaryPassBudgetSecs, CanaryWindowSize, DstCanarySelection, DstCanaryTarget,
    MAX_CANARY_PASS_BUDGET_SECS, MAX_CANARY_WINDOW_SIZE, MIN_CANARY_PASS_BUDGET_SECS,
    MIN_CANARY_WINDOW_SIZE,
};
use crate::merge_pr::CommandOutput;

const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const SAMPLE_HEX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, String> {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-xtask-dst-canary-{label}-{}-{id}", std::process::id()));
        drop(fs::remove_dir_all(&path));
        fs::create_dir_all(&path).map_err(|err| err.to_string())?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

struct FailWriter {
    fail_after_newlines: usize,
    seen_newlines: usize,
}

impl FailWriter {
    fn immediate() -> Self {
        Self { fail_after_newlines: 0, seen_newlines: 0 }
    }

    fn after_first_line() -> Self {
        Self { fail_after_newlines: 1, seen_newlines: 0 }
    }
}

impl io::Write for FailWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.seen_newlines >= self.fail_after_newlines {
            return Err(io::Error::other("simulated write failure"));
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

fn s(raw: &str) -> String {
    raw.to_owned()
}

fn ok_out(stdout: impl Into<String>) -> CommandOutput {
    CommandOutput { status_code: Some(0), stdout: stdout.into(), stderr: String::new() }
}

fn err_out(stdout: impl Into<String>, stderr: impl Into<String>) -> CommandOutput {
    CommandOutput { status_code: Some(1), stdout: stdout.into(), stderr: stderr.into() }
}

fn sample_replay_cmd(spec: CanaryDefectSpec, seed: u64) -> String {
    format!(
        "cargo xtask dst --profile bounded --start-seed {seed} --seeds 1 --trials 8 --filter 'test(=seed_window::{})'",
        spec.track
    )
}

fn sample_watch_json(commit_oid: &str, w: CanaryWindowSize) -> String {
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

fn sample_signal_jsonl(commit_oid: &str, spec: CanaryDefectSpec, w: CanaryWindowSize) -> String {
    let seed = w.target_seed();
    let c = u64::from(w.as_u8());
    let w2 = w.second_window_start();
    let w2_next = w.second_window_next();
    let replay = sample_replay_cmd(spec, seed);
    let summary = format!(
        "sym watch dst_sweep failed on commit {}: track={} seed={seed} trials=8 repeats=true artifact=sha256:{SAMPLE_HEX} replay=\"{replay}\" error={}",
        &commit_oid[..12],
        spec.track,
        spec.defect_marker,
    );
    let passing = serde_json::json!({
        "format_version": 2,
        "event": {
            "commit_oid": commit_oid,
            "source": "static_verify",
            "status": "observed",
            "body": { "kind": "observation", "summary": "ok" }
        }
    });
    let failing = serde_json::json!({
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
    format!("\n{passing}\n{failing}\n")
}

fn sample_babl_f_json(spec: CanaryDefectSpec, seed: u64) -> String {
    let summary = format!(
        "sym watch dst_sweep failed: track={} seed={seed} error={}",
        spec.track, spec.defect_marker
    );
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

fn sample_dst_failure_line(spec: CanaryDefectSpec, seed: u64) -> String {
    let replay = sample_replay_cmd(spec, seed);
    format!(
        "DST-FAILURE track={} seed={seed} trials=8 repeats=true replay=\"{replay}\" error={}",
        spec.track, spec.defect_marker
    )
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum FaultMode {
    #[default]
    None,
    BuildStderr,
    BuildStdoutOnly,
    BuildSpawnErr,
    WorktreeAdd,
    OmitTargetFile,
    BadAnchorFile,
    ReadonlyTargetFile,
    GitAdd,
    GitCommit,
    RevParse,
    WatchCmdFail,
    BadWatchJson,
    SkipSignalLog,
    BadSignalLog,
    BadReplayCmd,
    ReplaySucceeds,
    ReplaySpawnErr,
    BablFFail,
    BadBablFJson,
}

#[derive(Default)]
struct ScriptedCanaryRunner {
    calls: Vec<(String, Vec<String>)>,
    fault: FaultMode,
    window_size: Option<CanaryWindowSize>,
    targets_queue: VecDeque<DstCanaryTarget>,
    current_target: Option<DstCanaryTarget>,
}

impl ScriptedCanaryRunner {
    fn for_targets(targets: &[DstCanaryTarget], window_size: CanaryWindowSize) -> Self {
        Self {
            window_size: Some(window_size),
            targets_queue: targets.iter().copied().collect(),
            ..Self::default()
        }
    }

    fn handle_worktree_add(&mut self, wt_dir: &Path) -> Result<CommandOutput, String> {
        if self.fault == FaultMode::WorktreeAdd {
            return Ok(err_out("", "worktree add failed"));
        }
        let target = self.targets_queue.pop_front().unwrap_or(DstCanaryTarget::Kernel);
        self.current_target = Some(target);
        let spec = defect_spec(target);
        let file_path = wt_dir.join(spec.relative_path);
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if self.fault != FaultMode::OmitTargetFile {
            let content = if self.fault == FaultMode::BadAnchorFile {
                "// missing anchor\n".to_owned()
            } else {
                format!("// fixture\n{}\n", spec.anchor)
            };
            fs::write(&file_path, content).map_err(|e| e.to_string())?;
            if self.fault == FaultMode::ReadonlyTargetFile {
                let mut perms = fs::metadata(&file_path).map_err(|e| e.to_string())?.permissions();
                perms.set_readonly(true);
                fs::set_permissions(&file_path, perms).map_err(|e| e.to_string())?;
            }
        }
        Ok(ok_out(""))
    }

    fn handle_watch(
        &self,
        args: &[&str],
        spec: CanaryDefectSpec,
        window_size: CanaryWindowSize,
    ) -> Result<CommandOutput, String> {
        if self.fault == FaultMode::WatchCmdFail {
            return Ok(err_out("", "sym watch failed"));
        }
        if self.fault != FaultMode::SkipSignalLog
            && let Some(pos) = args.iter().position(|&a| a == "--signal-log")
            && let Some(log_raw) = args.get(pos + 1)
        {
            let log_path = Path::new(log_raw);
            let jsonl = match self.fault {
                FaultMode::BadSignalLog => "{bad".to_owned(),
                FaultMode::BadReplayCmd => sample_signal_jsonl(SAMPLE_COMMIT, spec, window_size)
                    .replace(&sample_replay_cmd(spec, window_size.target_seed()), "git status"),
                _ => sample_signal_jsonl(SAMPLE_COMMIT, spec, window_size),
            };
            fs::write(log_path, jsonl).map_err(|e| e.to_string())?;
            if let Some(parent) = log_path.parent() {
                let art_dir = parent.join("artifacts");
                fs::create_dir_all(&art_dir).map_err(|e| e.to_string())?;
                fs::write(art_dir.join(format!("sha256_{SAMPLE_HEX}")), "output")
                    .map_err(|e| e.to_string())?;
            }
        }
        if self.fault == FaultMode::BadWatchJson {
            return Ok(ok_out("{}"));
        }
        Ok(ok_out(sample_watch_json(SAMPLE_COMMIT, window_size)))
    }
}

impl CanaryCommandRunner for ScriptedCanaryRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[&str],
        _cwd: &Path,
        _envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        self.calls.push((program.to_owned(), args.iter().map(|a| (*a).to_owned()).collect()));
        let window_size = self.window_size.unwrap_or_else(CanaryWindowSize::default_window);
        let spec = defect_spec(self.current_target.unwrap_or(DstCanaryTarget::Kernel));

        match (program, args.first().copied(), args.get(1).copied()) {
            ("cargo", Some("build"), _) => match self.fault {
                FaultMode::BuildSpawnErr => Err("build spawn failure".to_owned()),
                FaultMode::BuildStdoutOnly => Ok(err_out("build stdout failure", "")),
                FaultMode::BuildStderr => Ok(err_out("", "build stderr failure")),
                _ => Ok(ok_out("built sym")),
            },
            ("git", Some("worktree"), Some("add")) => self.handle_worktree_add(Path::new(args[4])),
            ("git", Some("add"), _) => Ok(if self.fault == FaultMode::GitAdd {
                err_out("", "git add failed")
            } else {
                ok_out("")
            }),
            ("git", Some("rev-parse"), _) => Ok(if self.fault == FaultMode::RevParse {
                err_out("", "rev-parse failed")
            } else {
                ok_out(format!("{SAMPLE_COMMIT}\n"))
            }),
            ("git", _, _) if args.contains(&"commit") => {
                Ok(if self.fault == FaultMode::GitCommit {
                    err_out("", "git commit failed")
                } else {
                    ok_out("")
                })
            }
            ("git", _, _) => Ok(ok_out("")),
            (_, Some("watch"), _) => self.handle_watch(args, spec, window_size),
            ("cargo", Some("xtask"), Some("dst")) => match self.fault {
                FaultMode::ReplaySpawnErr => Err("simulated replay spawn error".to_owned()),
                FaultMode::ReplaySucceeds => Ok(ok_out("unexpected pass")),
                _ => Ok(err_out(
                    "",
                    format!("{}\n", sample_dst_failure_line(spec, window_size.target_seed())),
                )),
            },
            (_, Some("babl-f"), _) => match self.fault {
                FaultMode::BablFFail => Ok(err_out("", "babl-f report failed")),
                FaultMode::BadBablFJson => Ok(ok_out("{}")),
                _ => Ok(ok_out(sample_babl_f_json(spec, window_size.target_seed()))),
            },
            _ => Err(format!("unexpected scripted call: {program} {args:?}")),
        }
    }
}

#[test]
fn parses_defaults_valid_flags_and_rejects_invalid_arguments() -> Result<(), String> {
    let def = parse_args(&[])?;
    assert_eq!(
        def,
        DstCanaryConfig {
            selection: DstCanarySelection::All,
            window_size: CanaryWindowSize::default_window(),
            pass_budget: CanaryPassBudgetSecs::default_budget(),
            dry_run: false,
        }
    );

    let space = parse_args(&[
        s("--target"),
        s("kernel"),
        s("--seeds-per-window"),
        s("4"),
        s("--pass-budget-secs"),
        s("120"),
        s("--dry-run"),
    ])?;
    assert_eq!(space.selection, DstCanarySelection::Kernel);
    assert_eq!(space.window_size.as_u8(), 4);
    assert_eq!(space.pass_budget.as_u16(), 120);
    assert!(space.dry_run);

    let eq = parse_args(&[
        s("--target=file-store"),
        s("--seeds-per-window=1"),
        s("--pass-budget-secs=30"),
    ])?;
    assert_eq!(eq.selection, DstCanarySelection::FileStore);
    assert_eq!(eq.window_size.as_u8(), MIN_CANARY_WINDOW_SIZE);
    assert_eq!(eq.pass_budget.as_u16(), MIN_CANARY_PASS_BUDGET_SECS);
    assert!(!eq.dry_run);

    let app = parse_args(&[
        s("--target=app"),
        format!("--seeds-per-window={MAX_CANARY_WINDOW_SIZE}"),
        format!("--pass-budget-secs={MAX_CANARY_PASS_BUDGET_SECS}"),
    ])?;
    assert_eq!(app.selection, DstCanarySelection::App);
    assert_eq!(app.window_size.as_u8(), MAX_CANARY_WINDOW_SIZE);
    assert_eq!(app.pass_budget.as_u16(), MAX_CANARY_PASS_BUDGET_SECS);

    let bad_cases: &[(&[&str], &str)] = &[
        (&["--target"], "requires a value"),
        (&["--target=bogus"], "invalid `--target`"),
        (&["--target=kernel", "--target=app"], "duplicate `--target`"),
        (&["--seeds-per-window"], "requires a value"),
        (&["--seeds-per-window=abc"], "invalid `--seeds-per-window`"),
        (&["--seeds-per-window=0"], "out-of-range `--seeds-per-window`"),
        (&["--seeds-per-window=17"], "out-of-range `--seeds-per-window`"),
        (&["--seeds-per-window=2", "--seeds-per-window=3"], "duplicate `--seeds-per-window`"),
        (&["--pass-budget-secs"], "requires a value"),
        (&["--pass-budget-secs=abc"], "invalid `--pass-budget-secs`"),
        (&["--pass-budget-secs=29"], "out-of-range `--pass-budget-secs`"),
        (&["--pass-budget-secs=3601"], "out-of-range `--pass-budget-secs`"),
        (&["--pass-budget-secs=60", "--pass-budget-secs=90"], "duplicate `--pass-budget-secs`"),
        (&["--unknown"], "unsupported dst-canary argument"),
        (&["positional"], "unsupported dst-canary argument"),
    ];
    for &(raw, needle) in bad_cases {
        let owned: Vec<String> = raw.iter().map(|a| (*a).to_owned()).collect();
        let err = parse_args(&owned);
        assert!(
            err.as_ref().is_err_and(|m| m.contains(needle)),
            "expected `{needle}` for {raw:?}, got {err:?}"
        );
    }
    Ok(())
}

#[test]
fn defect_specs_match_real_repository_anchors_and_inject_seed_gated_defects() -> Result<(), String>
{
    let repo_root = crate::resolve_repo_root()?;
    for &target in DstCanaryTarget::members() {
        let spec = defect_spec(target);
        let real_path = repo_root.join(spec.relative_path);
        let source = if real_path.is_file() {
            fs::read_to_string(&real_path)
                .map_err(|e| format!("read {}: {e}", spec.relative_path))?
        } else {
            format!("// standalone fixture\n{}\n", spec.anchor)
        };
        let mutated = inject_planted_defect(&source, target, 3)?;
        assert!(mutated.contains("if seed == 3"));
        assert!(mutated.contains(spec.defect_marker));
        assert_ne!(mutated, source);

        assert!(inject_planted_defect("no matching anchor here", target, 3).is_err());
        let dup = format!("{}\n{}\n", spec.anchor, spec.anchor);
        assert!(inject_planted_defect(&dup, target, 3).is_err());
    }
    Ok(())
}

#[test]
fn watch_report_and_replay_command_verifiers_enforce_every_clause() -> Result<(), String> {
    let w = CanaryWindowSize::default_window();
    let spec = defect_spec(DstCanaryTarget::Kernel);

    let valid_watch = sample_watch_json(SAMPLE_COMMIT, w);
    verify_watch_report(&valid_watch, SAMPLE_COMMIT, w)?;
    for bad in [
        "not json".to_owned(),
        valid_watch.replace("\"format_version\":2", "\"format_version\":1"),
        valid_watch.replace("max_cycles_reached", "interrupted"),
        valid_watch.replace("\"cycles_executed\":2", "\"cycles_executed\":1"),
        r#"{"format_version":2,"stop_reason":"max_cycles_reached","cycles_executed":2}"#.to_owned(),
        valid_watch.replace("static_verify", "other_pass"),
        valid_watch.replace("\"start_seed\":0", "\"start_seed\":9"),
        valid_watch.replace("\"outcome\":\"oracle_failed\"", "\"outcome\":\"passed\""),
    ] {
        assert!(verify_watch_report(&bad, SAMPLE_COMMIT, w).is_err());
    }

    let replay_cmd = sample_replay_cmd(spec, 3);
    assert_eq!(
        extract_logged_replay_command(&format!("prefix replay=\"{replay_cmd}\" error=x")),
        Ok(replay_cmd.clone())
    );
    assert!(extract_logged_replay_command("missing replay").is_err());
    assert!(extract_logged_replay_command("replay=\"unterminated").is_err());
    assert!(extract_logged_replay_command("replay=\"   \"").is_err());

    let parsed = parse_replay_command_args(&replay_cmd)?;
    assert_eq!(
        parsed,
        vec![
            "xtask",
            "dst",
            "--profile",
            "bounded",
            "--start-seed",
            "3",
            "--seeds",
            "1",
            "--trials",
            "8",
            "--filter",
            "test(=seed_window::kernel_commands)",
        ]
    );
    assert!(parse_replay_command_args("   ").is_err());
    assert!(parse_replay_command_args("cargo  xtask dst --seeds 1").is_ok());
    assert!(parse_replay_command_args("cargo xtask dst --filter 'unterminated").is_err());
    assert!(parse_replay_command_args("git status").is_err());
    assert!(parse_replay_command_args("cargo xtask verify").is_err());

    let failure_line = sample_dst_failure_line(spec, 3);
    verify_replay_output(&err_out(&failure_line, ""), spec, 3)?;
    verify_replay_output(&err_out("", &failure_line), spec, 3)?;
    assert!(verify_replay_output(&ok_out(&failure_line), spec, 3).is_err());
    assert!(verify_replay_output(&err_out("some other failure", ""), spec, 3).is_err());
    Ok(())
}

#[test]
fn signal_log_and_babl_f_report_verifiers_enforce_every_clause() -> Result<(), String> {
    let w = CanaryWindowSize::default_window();
    let spec = defect_spec(DstCanaryTarget::Kernel);
    let replay_cmd = sample_replay_cmd(spec, 3);

    let tmp = TempDir::new("signal-log")?;
    let log_path = tmp.path().join("babl-f-signals.jsonl");
    let art_dir = tmp.path().join("artifacts");
    fs::create_dir_all(&art_dir).map_err(|e| e.to_string())?;
    let art_file = art_dir.join(format!("sha256_{SAMPLE_HEX}"));
    fs::write(&art_file, "pass output").map_err(|e| e.to_string())?;

    let valid_jsonl = sample_signal_jsonl(SAMPLE_COMMIT, spec, w);
    let (got_replay, got_digest) =
        verify_signal_log_and_extract_replay(&valid_jsonl, SAMPLE_COMMIT, spec, w, &log_path)?;
    assert_eq!(got_replay, replay_cmd);
    assert_eq!(got_digest, format!("sha256:{SAMPLE_HEX}"));

    let mut no_summary_val: serde_json::Value =
        serde_json::from_str(valid_jsonl.lines().nth(2).unwrap_or("{}"))
            .map_err(|e| e.to_string())?;
    drop(no_summary_val["event"]["body"].as_object_mut().and_then(|m| m.remove("summary")));
    let mut no_digest_val: serde_json::Value =
        serde_json::from_str(valid_jsonl.lines().nth(2).unwrap_or("{}"))
            .map_err(|e| e.to_string())?;
    drop(
        no_digest_val["event"]["body"]["witness"]
            .as_object_mut()
            .and_then(|m| m.remove("artifact_digest")),
    );

    for bad_jsonl in [
        "{bad".to_owned(),
        String::new(),
        valid_jsonl.replace("\"start_seed\":2", "\"start_seed\":0"),
        no_summary_val.to_string(),
        valid_jsonl.replace("repeats=true", "repeats=false"),
        valid_jsonl.replace("replay=\\\"", "other=\\\""),
        valid_jsonl.replace("sha256:", "fnv1a128:"),
        no_digest_val.to_string(),
    ] {
        assert!(
            verify_signal_log_and_extract_replay(&bad_jsonl, SAMPLE_COMMIT, spec, w, &log_path)
                .is_err()
        );
    }
    fs::remove_file(&art_file).map_err(|e| e.to_string())?;
    assert!(
        verify_signal_log_and_extract_replay(&valid_jsonl, SAMPLE_COMMIT, spec, w, &log_path)
            .is_err()
    );
    assert!(
        verify_signal_log_and_extract_replay(
            &valid_jsonl,
            SAMPLE_COMMIT,
            spec,
            w,
            Path::new("babl-f-signals.jsonl")
        )
        .is_err()
    );

    let valid_babl = sample_babl_f_json(spec, 3);
    verify_babl_f_report(&valid_babl, spec, 3)?;
    for bad_babl in [
        "not json".to_owned(),
        valid_babl.replace("\"format_version\":1", "\"format_version\":2"),
        valid_babl.replace("\"subcommand\":\"report\"", "\"subcommand\":\"propose\""),
        r#"{"format_version":1,"subcommand":"report"}"#.to_owned(),
        valid_babl.replace("\"clusters\":[", "\"clusters\":[],\"ignored\":["),
        valid_babl.replace("\"orthogonal_challenges\":[", "\"x\":["),
        valid_babl.replace("disconfirming_counterexample", "foreign_pack_finding"),
    ] {
        assert!(verify_babl_f_report(&bad_babl, spec, 3).is_err());
    }
    Ok(())
}

#[test]
fn scripted_end_to_end_run_covers_all_three_tracks_and_dry_run() -> Result<(), String> {
    let tmp = TempDir::new("e2e")?;
    let scratch_parent = tmp.path().join("scratch");
    fs::create_dir_all(&scratch_parent).map_err(|e| e.to_string())?;

    run(tmp.path(), &[s("--dry-run")])?;
    assert!(run(tmp.path(), &[s("--bogus")]).is_err());

    let mut sys_runner = SystemCanaryRunner;
    let out = sys_runner.run(
        "sh",
        &["-c", "echo $CANARY_ENV_TEST"],
        tmp.path(),
        &[("CANARY_ENV_TEST", "ok")],
    )?;
    assert!(out.success());
    assert_eq!(out.stdout.trim(), "ok");
    #[cfg(unix)]
    {
        let env_out = sys_runner.run("env", &[], tmp.path(), &[])?;
        assert!(env_out.success());
        assert!(
            !env_out.stdout.lines().any(|line| line.starts_with("CARGO_TARGET_DIR=")),
            "SystemCanaryRunner must strip inherited CARGO_TARGET_DIR"
        );
        let explicit_out = sys_runner.run(
            "sh",
            &["-c", "printf %s \"$CARGO_TARGET_DIR\""],
            tmp.path(),
            &[("CARGO_TARGET_DIR", "/isolated/target")],
        )?;
        assert!(explicit_out.success());
        assert_eq!(explicit_out.stdout, "/isolated/target");
    }
    assert!(
        sys_runner.run("/nonexistent-symbiote-canary-program-xyz", &[], tmp.path(), &[]).is_err()
    );

    let mut dry_runner = ScriptedCanaryRunner::default();
    assert!(
        run_with_deps(
            tmp.path(),
            &[s("--dry-run")],
            &scratch_parent,
            &mut dry_runner,
            &mut FailWriter::immediate(),
        )
        .is_err()
    );
    assert!(
        run_with_deps(
            tmp.path(),
            &[s("--dry-run")],
            &scratch_parent,
            &mut dry_runner,
            &mut FailWriter::after_first_line(),
        )
        .is_err()
    );
    assert_eq!(dry_runner.calls.len(), 0);

    let mut runner = ScriptedCanaryRunner::for_targets(
        DstCanaryTarget::members(),
        CanaryWindowSize::default_window(),
    );
    let mut buf = Vec::new();
    run_with_deps(tmp.path(), &[], &scratch_parent, &mut runner, &mut buf)?;
    let rendered = String::from_utf8_lossy(&buf);
    assert!(rendered.contains("PASSED target=kernel track=kernel_commands seed=3"));
    assert!(rendered.contains("PASSED target=file-store track=durable_worlds seed=3"));
    assert!(rendered.contains("PASSED target=app track=app_crash_and_resume seed=3"));
    assert_eq!(
        runner
            .calls
            .iter()
            .filter(|(p, a)| p == "git" && a.first().map(String::as_str) == Some("branch"))
            .count(),
        3
    );
    let _ = ISOLATED_TARGET_SUBDIR;
    Ok(())
}

#[test]
fn scripted_error_paths_always_clean_up_disposable_worktree() -> Result<(), String> {
    let tmp = TempDir::new("e2e-err")?;
    let scratch_parent = tmp.path().join("scratch");
    fs::create_dir_all(&scratch_parent).map_err(|e| e.to_string())?;

    let mut r_out = ScriptedCanaryRunner::for_targets(
        &[DstCanaryTarget::Kernel],
        CanaryWindowSize::default_window(),
    );
    assert!(
        run_with_deps(
            tmp.path(),
            &[s("--target=kernel")],
            &scratch_parent,
            &mut r_out,
            &mut FailWriter::after_first_line(),
        )
        .is_err()
    );

    let all_faults = [
        FaultMode::BuildStdoutOnly,
        FaultMode::BuildStderr,
        FaultMode::BuildSpawnErr,
        FaultMode::WorktreeAdd,
        FaultMode::OmitTargetFile,
        FaultMode::BadAnchorFile,
        FaultMode::ReadonlyTargetFile,
        FaultMode::GitAdd,
        FaultMode::GitCommit,
        FaultMode::RevParse,
        FaultMode::WatchCmdFail,
        FaultMode::BadWatchJson,
        FaultMode::SkipSignalLog,
        FaultMode::BadSignalLog,
        FaultMode::BadReplayCmd,
        FaultMode::ReplaySucceeds,
        FaultMode::ReplaySpawnErr,
        FaultMode::BablFFail,
        FaultMode::BadBablFJson,
    ];
    for fault in all_faults {
        let mut r = ScriptedCanaryRunner::for_targets(
            &[DstCanaryTarget::Kernel],
            CanaryWindowSize::default_window(),
        );
        r.fault = fault;
        assert!(
            run_with_deps(
                tmp.path(),
                &[s("--target=kernel")],
                &scratch_parent,
                &mut r,
                &mut Vec::new(),
            )
            .is_err(),
            "fault `{fault:?}` should fail"
        );
        if !matches!(
            fault,
            FaultMode::BuildStdoutOnly | FaultMode::BuildStderr | FaultMode::BuildSpawnErr
        ) {
            assert!(
                r.calls
                    .iter()
                    .any(|(p, a)| p == "git" && a.first().map(String::as_str) == Some("branch")),
                "cleanup must delete temp branch when `{fault:?}` fails"
            );
        }
    }

    let file_parent = tmp.path().join("not-a-dir");
    fs::write(&file_parent, "blocker").map_err(|e| e.to_string())?;
    let mut r_dir = ScriptedCanaryRunner::for_targets(
        &[DstCanaryTarget::Kernel],
        CanaryWindowSize::default_window(),
    );
    assert!(
        run_with_deps(
            tmp.path(),
            &[s("--target=kernel")],
            &file_parent,
            &mut r_dir,
            &mut Vec::new(),
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn dst_canary_is_never_wired_into_xtask_ci() -> Result<(), String> {
    let repo_root = crate::resolve_repo_root()?;
    let main_src = fs::read_to_string(repo_root.join("xtask/src/main.rs"))
        .map_err(|err| format!("failed to read xtask/src/main.rs: {err}"))?;
    let (_, ci_arm) = main_src
        .split_once("TaskCommand::Ci =>")
        .ok_or("missing TaskCommand::Ci match arm in xtask/src/main.rs")?;
    let ci_block = ci_arm.split("\n    }\n").next().unwrap_or(ci_arm);
    assert!(
        !ci_block.contains("dst_canary"),
        "cargo xtask dst-canary must remain opt-in and never run inside cargo xtask ci"
    );
    Ok(())
}
