use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_adapter_cli::{
    CliTimeoutSecs, CommandArgs, ExitCode, ProcessExit, ProgramName, WorkingDir,
};
use symbiote_plan::{MaxTaskTries, TaskAttempt, TaskId, TaskTryNumber};

use super::*;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFixture(PathBuf);

impl TempFixture {
    fn new(tag: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("symbiote-gates-unit-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp fixture");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn task_id(raw: &str) -> TaskId {
    TaskId::try_new(raw.to_owned()).expect("valid task id")
}

fn working_dir(path: &Path) -> WorkingDir {
    WorkingDir::try_new(path.to_str().expect("utf8").to_owned()).expect("valid working dir")
}

fn gate_cmd(raw: &str) -> GateCommandLine {
    GateCommandLine::try_new(raw.to_owned()).expect("valid gate cmd")
}

fn gate_spec_cmd(prog: &str, args: &[&str]) -> GateCommandSpec {
    GateCommandSpec {
        fails_before_work: false,
        program: ProgramName::try_new(prog.to_owned()).expect("valid prog"),
        args: CommandArgs::try_new(args.iter().map(|s| (*s).to_owned()).collect())
            .expect("valid args"),
        timeout_secs: None,
    }
}

#[test]
fn gate_spec_format_version_and_bounded_excerpt_limit_cover_boundaries() {
    use core::str::FromStr as _;
    use std::collections::BTreeSet;
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};

    assert_eq!(GateSpecFormatVersion::CURRENT.as_u8(), 1);
    assert_eq!(
        GateSpecFormatVersion::CURRENT.cmp(&GateSpecFormatVersion::CURRENT),
        core::cmp::Ordering::Equal
    );
    assert_eq!(GateSpecFormatVersion::from_str("1").ok(), Some(GateSpecFormatVersion::CURRENT));
    assert!(GateSpecFormatVersion::from_str("0").is_err());
    assert_eq!(GateSpecFormatVersion::CURRENT.to_string(), "1");
    assert_eq!(serde_json::to_string(&GateSpecFormatVersion::CURRENT).ok(), Some("1".to_owned()));
    assert_eq!(
        serde_json::from_str::<GateSpecFormatVersion>("1").ok(),
        Some(GateSpecFormatVersion::CURRENT)
    );
    assert!(serde_json::from_str::<GateSpecFormatVersion>("2").is_err());
    assert!(serde_json::from_str::<GateSpecFormatVersion>("\"1\"").is_err());
    let mut h = DefaultHasher::new();
    GateSpecFormatVersion::CURRENT.hash(&mut h);
    let p1 = GateSpecPath::from_str("/ext/a.json").expect("p1");
    let p2 = GateSpecPath::try_new("/ext/b.json".to_owned()).expect("p2");
    assert!(p1 < p2);
    assert_eq!(p1.to_string(), "/ext/a.json");
    assert_eq!(serde_json::to_string(&p1).ok(), Some("\"/ext/a.json\"".to_owned()));
    assert_eq!(serde_json::from_str::<GateSpecPath>("\"/ext/a.json\"").ok(), Some(p1.clone()));
    assert!(serde_json::from_str::<GateSpecPath>("\"\"").is_err());
    assert!(serde_json::from_str::<GateSpecPath>("123").is_err());
    p1.hash(&mut h);
    let c1 = GateCommandLine::from_str("cargo check").expect("c1");
    let c2 = GateCommandLine::try_new("cargo test".to_owned()).expect("c2");
    assert!(GateCommandLine::try_new("/work/Müller/check --all".to_owned()).is_ok());
    assert!(GateCommandLine::try_new("/work/\u{202e}/check".to_owned()).is_err());
    assert!(GateSpecPath::try_new("/work/Müller/gates.json".to_owned()).is_ok());
    assert!(GateSpecPath::try_new("/work/\u{202e}/gates.json".to_owned()).is_err());
    assert!(c1 < c2);
    assert_eq!(c1.to_string(), "cargo check");
    assert_eq!(serde_json::to_string(&c1).ok(), Some("\"cargo check\"".to_owned()));
    assert_eq!(serde_json::from_str::<GateCommandLine>("\"cargo check\"").ok(), Some(c1.clone()));
    assert!(serde_json::from_str::<GateCommandLine>("\"\"").is_err());
    assert!(serde_json::from_str::<GateCommandLine>("123").is_err());
    c1.hash(&mut h);
    let _ = h.finish();
    let mut set = BTreeSet::new();
    let _ = set.insert(c1);
    let _ = set.insert(c2);
    assert_eq!(set.len(), 2);
    assert_eq!(bounded_excerpt_limit(0, 10), 0);
    assert_eq!(bounded_excerpt_limit(10, 10), 10);
    assert_eq!(bounded_excerpt_limit(25, 10), 10);
}

#[test]
fn parse_command_line_and_display_command_cover_empty_args_and_invalid_bounds() {
    let bare = GateCommandSpec::parse_command_line(&gate_cmd("true")).expect("bare cmd");
    assert_eq!(bare.display_command(), "true");

    let with_args =
        GateCommandSpec::parse_command_line(&gate_cmd("cargo test --all")).expect("cmd with args");
    assert_eq!(with_args.display_command(), "cargo test --all");

    let too_many_args = format!("cargo {}", vec!["x"; 300].join(" "));
    let line = GateCommandLine::try_new(too_many_args).expect("line within 4096 bytes");
    let err = GateCommandSpec::parse_command_line(&line).expect_err("too many args rejected");
    assert!(matches!(err, AppError::InvalidConfig { field: "gate_cmd", .. }));

    let long_prog = "a".repeat(300);
    let line = GateCommandLine::try_new(long_prog).expect("line within 4096 bytes");
    let err = GateCommandSpec::parse_command_line(&line).expect_err("oversized program rejected");
    assert!(matches!(err, AppError::InvalidConfig { field: "gate_cmd", .. }));
}

#[test]
fn resolve_commands_enforces_count_bounds_and_immutable_authority_rules() {
    let root = TempFixture::new("cmd-auth");
    let workdir = root.path().join("work");
    let external = root.path().join("ext");
    fs::create_dir_all(&workdir).expect("mkdir work");
    fs::create_dir_all(&external).expect("mkdir ext");
    let protected =
        vec![working_dir(&workdir), working_dir(Path::new("/nonexistent-symbiote-protected-dir"))];
    let tasks = vec![task_id("T-1")];

    // Empty command list rejected.
    let empty_cfg = GateCliConfig {
        source: GateSpecSource::Commands(Vec::new()),
        max_tries: MaxTaskTries::const_new::<2>(),
    };
    assert!(matches!(
        ResolvedGatePolicy::resolve(&empty_cfg, &tasks, &protected),
        Err(AppError::InvalidConfig { field: "gate_cmd", .. })
    ));

    // > MAX_GATE_COMMANDS rejected.
    let too_many_cfg = GateCliConfig {
        source: GateSpecSource::Commands(vec![gate_cmd("true"); MAX_GATE_COMMANDS + 1]),
        max_tries: MaxTaskTries::const_new::<2>(),
    };
    assert!(matches!(
        ResolvedGatePolicy::resolve(&too_many_cfg, &tasks, &protected),
        Err(AppError::InvalidConfig { field: "gate_cmd", .. })
    ));

    // Relative executable, parent-dir traversal, tilde, Windows separators, and inside-workdir paths rejected.
    let bad_cmds = [
        "./gate.sh".to_owned(),
        "scripts/gate.sh".to_owned(),
        "scripts\\gate.bat".to_owned(),
        "cargo --config ../other.toml".to_owned(),
        "cargo --config=~/secret.toml".to_owned(),
        "cargo ~".to_owned(),
        "cargo .".to_owned(),
        "cargo ./script.sh".to_owned(),
        "cargo .\\script.bat".to_owned(),
        "cargo ..\\script.bat".to_owned(),
        "cargo ..".to_owned(),
        format!("{}/gate.sh", workdir.display()),
        format!("sh {}/script.sh", workdir.display()),
        format!("sh --file={}/script.sh", workdir.display()),
        format!("{}/../work/gate.sh", external.display()),
    ];
    for bad in bad_cmds {
        let cfg = GateCliConfig {
            source: GateSpecSource::Commands(vec![gate_cmd(&bad)]),
            max_tries: MaxTaskTries::const_new::<2>(),
        };
        let err = ResolvedGatePolicy::resolve(&cfg, &tasks, &protected)
            .expect_err(&format!("must reject `{bad}`"));
        assert!(matches!(err, AppError::InvalidConfig { field: "gate_cmd", .. }), "{err:?}");
    }

    // External absolute executable and external absolute argument path succeed.
    let ext_script = external.join("check.sh");
    fs::write(&ext_script, "#!/bin/sh\nexit 0\n").expect("write script");
    let good_cfg = GateCliConfig {
        source: GateSpecSource::Commands(vec![gate_cmd(&format!(
            "{} --cfg={}",
            ext_script.display(),
            ext_script.display()
        ))]),
        max_tries: MaxTaskTries::const_new::<2>(),
    };
    let policy =
        ResolvedGatePolicy::resolve(&good_cfg, &tasks, &protected).expect("valid external");
    assert_eq!(policy.commands_for_task(&task_id("T-1")).len(), 1);
    assert!(policy.persisted().gate_spec_digest.is_none());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let work_script = workdir.join("evil.sh");
        fs::write(&work_script, "#!/bin/sh\nexit 0\n").expect("write work script");
        let link_in_ext = external.join("escape_link.sh");
        symlink(&work_script, &link_in_ext).expect("symlink");
        let symlink_cfg = GateCliConfig {
            source: GateSpecSource::Commands(vec![gate_cmd(&link_in_ext.display().to_string())]),
            max_tries: MaxTaskTries::const_new::<2>(),
        };
        let err = ResolvedGatePolicy::resolve(&symlink_cfg, &tasks, &protected)
            .expect_err("symlink resolving into workdir must fail");
        assert!(matches!(err, AppError::InvalidConfig { field: "gate_cmd", .. }));
    }
}

#[test]
fn resolve_manifest_file_covers_io_schema_bounds_and_task_coverage_errors() {
    let root = TempFixture::new("manifest");
    let workdir = root.path().join("work");
    let ext = root.path().join("ext");
    fs::create_dir_all(&workdir).expect("mkdir work");
    fs::create_dir_all(&ext).expect("mkdir ext");
    let protected =
        vec![working_dir(&workdir), working_dir(Path::new("/nonexistent-symbiote-protected-dir"))];
    let tasks = vec![task_id("T-1"), task_id("T-2")];

    let resolve_path = |p: &Path| {
        let cfg = GateCliConfig {
            source: GateSpecSource::ManifestFile(
                GateSpecPath::try_new(p.to_str().expect("utf8").to_owned()).expect("spec path"),
            ),
            max_tries: MaxTaskTries::const_new::<3>(),
        };
        ResolvedGatePolicy::resolve(&cfg, &tasks, &protected)
    };

    // Missing file -> InvalidConfig.
    let missing = ext.join("missing.json");
    assert!(matches!(
        resolve_path(&missing),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));

    // Directory instead of regular file -> InvalidConfig.
    assert!(matches!(resolve_path(&ext), Err(AppError::InvalidConfig { field: "gate_spec", .. })));

    // Parent traversal in manifest path -> InvalidConfig.
    let trav = ext.join("../ext/gates.json");
    assert!(matches!(resolve_path(&trav), Err(AppError::InvalidConfig { field: "gate_spec", .. })));

    // Oversized manifest -> InvalidConfig.
    let huge = ext.join("huge.json");
    fs::write(&huge, vec![b' '; MAX_GATE_SPEC_BYTES + 1]).expect("write huge");
    assert!(matches!(resolve_path(&huge), Err(AppError::InvalidConfig { field: "gate_spec", .. })));

    // Invalid JSON -> InvalidConfig.
    let bad_json = ext.join("bad.json");
    fs::write(&bad_json, "{not-json").expect("write bad json");
    assert!(matches!(
        resolve_path(&bad_json),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let dangling = ext.join("dangling.json");
        symlink(ext.join("does-not-exist.json"), &dangling).expect("dangling symlink");
        assert!(matches!(resolve_path(&dangling), Err(AppError::Io { .. })));
    }
}

#[test]
fn resolve_manifest_file_enforces_command_bounds_and_task_coverage() {
    let root = TempFixture::new("manifest-bounds");
    let workdir = root.path().join("work");
    let ext = root.path().join("ext");
    fs::create_dir_all(&workdir).expect("mkdir work");
    fs::create_dir_all(&ext).expect("mkdir ext");
    let protected = vec![working_dir(&workdir)];
    let tasks = vec![task_id("T-1"), task_id("T-2")];
    let resolve_path = |p: &Path| {
        let cfg = GateCliConfig {
            source: GateSpecSource::ManifestFile(
                GateSpecPath::try_new(p.to_str().expect("utf8").to_owned()).expect("spec path"),
            ),
            max_tries: MaxTaskTries::const_new::<3>(),
        };
        ResolvedGatePolicy::resolve(&cfg, &tasks, &protected)
    };

    // Too many default gates -> InvalidConfig.
    let many_gates: Vec<serde_json::Value> =
        (0..=MAX_GATE_COMMANDS).map(|_| serde_json::json!({ "program": "true" })).collect();
    let too_many_default = ext.join("too_many_default.json");
    fs::write(
        &too_many_default,
        serde_json::json!({ "format_version": 1, "gates": many_gates }).to_string(),
    )
    .expect("write");
    assert!(matches!(
        resolve_path(&too_many_default),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));

    // Empty per-task gate override -> InvalidConfig.
    let empty_task = ext.join("empty_task.json");
    fs::write(
        &empty_task,
        serde_json::json!({
            "format_version": 1,
            "gates": [{ "program": "true" }],
            "task_gates": { "T-1": [] }
        })
        .to_string(),
    )
    .expect("write");
    assert!(matches!(
        resolve_path(&empty_task),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));

    // Oversized per-task gate override -> InvalidConfig.
    let too_many_task = ext.join("too_many_task.json");
    fs::write(
        &too_many_task,
        serde_json::json!({
            "format_version": 1,
            "gates": [{ "program": "true" }],
            "task_gates": { "T-1": many_gates }
        })
        .to_string(),
    )
    .expect("write");
    assert!(matches!(
        resolve_path(&too_many_task),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));

    // Missing coverage for T-2 when default gates are empty -> InvalidConfig.
    let uncovered = ext.join("uncovered.json");
    fs::write(
        &uncovered,
        serde_json::json!({
            "format_version": 1,
            "gates": [],
            "task_gates": { "T-1": [{ "program": "true" }] }
        })
        .to_string(),
    )
    .expect("write");
    assert!(matches!(
        resolve_path(&uncovered),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));
}

#[test]
fn resolve_manifest_file_validates_commands_and_per_task_overrides() {
    let root = TempFixture::new("manifest-cmds");
    let workdir = root.path().join("work");
    let ext = root.path().join("ext");
    fs::create_dir_all(&workdir).expect("mkdir work");
    fs::create_dir_all(&ext).expect("mkdir ext");
    let protected = vec![working_dir(&workdir)];
    let tasks = vec![task_id("T-1"), task_id("T-2")];
    let resolve_path = |p: &Path| {
        let cfg = GateCliConfig {
            source: GateSpecSource::ManifestFile(
                GateSpecPath::try_new(p.to_str().expect("utf8").to_owned()).expect("spec path"),
            ),
            max_tries: MaxTaskTries::const_new::<3>(),
        };
        ResolvedGatePolicy::resolve(&cfg, &tasks, &protected)
    };

    // Invalid command inside manifest default gates and per-task gates -> InvalidConfig.
    let bad_default_cmd = ext.join("bad_default_cmd.json");
    fs::write(
        &bad_default_cmd,
        serde_json::json!({ "format_version": 1, "gates": [{ "program": "./local.sh" }] })
            .to_string(),
    )
    .expect("write");
    assert!(matches!(
        resolve_path(&bad_default_cmd),
        Err(AppError::InvalidConfig { field: "gate_cmd", .. })
    ));

    let bad_task_cmd = ext.join("bad_task_cmd.json");
    fs::write(
        &bad_task_cmd,
        serde_json::json!({
            "format_version": 1,
            "gates": [{ "program": "true" }],
            "task_gates": { "T-1": [{ "program": "./local.sh" }] }
        })
        .to_string(),
    )
    .expect("write");
    assert!(matches!(
        resolve_path(&bad_task_cmd),
        Err(AppError::InvalidConfig { field: "gate_cmd", .. })
    ));

    // Valid manifest with per-task override succeeds and computes digest.
    let valid = ext.join("valid.json");
    fs::write(
        &valid,
        serde_json::json!({
            "format_version": 1,
            "gates": [{ "program": "cargo", "args": ["test"] }],
            "task_gates": { "T-2": [{ "program": "cargo", "args": ["clippy"], "timeout_secs": 30 }] }
        })
        .to_string(),
    )
    .expect("write");
    let resolved = resolve_path(&valid).expect("valid manifest");
    assert!(resolved.persisted().gate_spec_digest.is_some());
    assert_eq!(resolved.commands_for_task(&task_id("T-1"))[0].display_command(), "cargo test");
    assert_eq!(resolved.commands_for_task(&task_id("T-2"))[0].display_command(), "cargo clippy");
}

/// `T-BUG-GATE-FILE-DROPS-COMMANDS`: two entries for one task are accepted, and
/// the commands of the first one never run.
#[test]
fn a_second_entry_for_a_task_replaces_the_commands_of_the_first() {
    let root = TempFixture::new("manifest-two-entries");
    let workdir = root.path().join("work");
    fs::create_dir_all(&workdir).expect("mkdir work");
    let path = root.path().join("gates.json");
    let commands_of_t1 = |second_key: &str| {
        let manifest = format!(
            r#"{{"format_version": 1, "gates": [{{"program": "make"}}], "task_gates": {{
                "T-1": [{{"program": "cargo", "args": ["test"], "fails_before_work": true}}],
                "{second_key}": [{{"program": "true"}}]}}}}"#
        );
        fs::write(&path, manifest).expect("write");
        let config = GateCliConfig {
            source: GateSpecSource::ManifestFile(
                GateSpecPath::try_new(path.to_str().expect("utf8").to_owned()).expect("spec path"),
            ),
            max_tries: MaxTaskTries::const_new::<3>(),
        };
        let policy =
            ResolvedGatePolicy::resolve(&config, &[task_id("T-1")], &[working_dir(&workdir)])
                .expect("the gate file is accepted");
        let commands: Vec<_> = policy
            .commands_for_task(&task_id("T-1"))
            .iter()
            .map(GateCommandSpec::display_command)
            .collect();
        (commands, policy.trials_for_task(&task_id("T-1")).count())
    };

    assert_eq!(commands_of_t1("T-2"), (vec!["cargo test".to_owned()], 1));
    // The same key twice, and a key that differs only by a space.
    assert_eq!(commands_of_t1("T-1"), (vec!["true".to_owned()], 0));
    assert_eq!(commands_of_t1("T-1 "), (vec!["true".to_owned()], 0));
}

#[test]
fn validate_persisted_gate_loop_config_checks_all_bounds() {
    let valid_cmd = gate_spec_cmd("cargo", &["test"]);

    let empty = PersistedGateLoopConfig {
        max_tries: MaxTaskTries::const_new::<2>(),
        gate_spec_digest: None,
        default_gates: Vec::new(),
        task_gates: BTreeMap::new(),
    };
    assert!(matches!(
        validate_persisted_gate_loop_config(&empty),
        Err(AppError::InvalidConfig { field: "gate_loop", .. })
    ));

    let too_many_default = PersistedGateLoopConfig {
        max_tries: MaxTaskTries::const_new::<2>(),
        gate_spec_digest: None,
        default_gates: vec![valid_cmd.clone(); MAX_GATE_COMMANDS + 1],
        task_gates: BTreeMap::new(),
    };
    assert!(matches!(
        validate_persisted_gate_loop_config(&too_many_default),
        Err(AppError::InvalidConfig { field: "gate_loop", .. })
    ));

    let mut bad_task_gates = BTreeMap::new();
    drop(bad_task_gates.insert(task_id("T-1"), Vec::new()));
    let empty_override = PersistedGateLoopConfig {
        max_tries: MaxTaskTries::const_new::<2>(),
        gate_spec_digest: None,
        default_gates: vec![valid_cmd.clone()],
        task_gates: bad_task_gates,
    };
    assert!(matches!(
        validate_persisted_gate_loop_config(&empty_override),
        Err(AppError::InvalidConfig { field: "gate_loop", .. })
    ));

    let mut valid_task_gates = BTreeMap::new();
    drop(valid_task_gates.insert(task_id("T-1"), vec![valid_cmd.clone()]));
    let ok_cfg = PersistedGateLoopConfig {
        max_tries: MaxTaskTries::const_new::<2>(),
        gate_spec_digest: None,
        default_gates: vec![valid_cmd.clone()],
        task_gates: valid_task_gates,
    };
    assert!(validate_persisted_gate_loop_config(&ok_cfg).is_ok());

    let mut over_task_gates = BTreeMap::new();
    drop(over_task_gates.insert(task_id("T-1"), vec![valid_cmd; MAX_GATE_COMMANDS + 1]));
    let over_override = PersistedGateLoopConfig {
        max_tries: MaxTaskTries::const_new::<2>(),
        gate_spec_digest: None,
        default_gates: Vec::new(),
        task_gates: over_task_gates,
    };
    assert!(matches!(
        validate_persisted_gate_loop_config(&over_override),
        Err(AppError::InvalidConfig { field: "gate_loop", .. })
    ));

    // Gate-loop compiled plan fails closed when routed with gate_policy == None.
    let root = TempFixture::new("route-no-policy");
    let plan_file = root.path().join("plan.yaml");
    fs::write(&plan_file, "tasks:\n- id: T-1\n  title: Alpha\n  status: pending\n").expect("write");
    let plan_path =
        crate::PlanPath::try_new(plan_file.to_str().expect("utf8").to_owned()).expect("path");
    let compiled = crate::load_and_compile_plan_with_mode(
        &plan_path,
        crate::PlanFilterMode::All,
        symbiote_plan::CompileMode::GateLoop(MaxTaskTries::const_new::<2>()),
    )
    .expect("compile");
    let res = crate::plan_runner::routing::build_plan_router_with_gates(
        &plan_path,
        &compiled,
        crate::ExecutionMode::DryRun,
        None,
    );
    assert!(matches!(res, Err(AppError::InvalidConfig { field: "gate_loop", .. })));
}

#[test]
fn gate_context_formatters_bound_utf8_output_and_handle_signals_and_timeouts() {
    let tid = task_id("T-FMT");
    let attempt =
        TaskAttempt::try_new(TaskTryNumber::const_new::<2>(), MaxTaskTries::const_new::<3>())
            .expect("valid attempt");
    let cmd = gate_spec_cmd("cargo", &["test"]);

    let pass = format_gate_pass_context(&tid, attempt, 2);
    assert_eq!(pass, "gate_passed task=T-FMT try=2/3 commands=2");

    // Multi-byte UTF-8 stderr & stdout exceeding MAX_GATE_EXCERPT_BYTES stay valid UTF-8 and bounded.
    let long_utf8 = "é".repeat(2_000);
    let fail = format_gate_failure_context(
        &tid,
        attempt,
        &cmd,
        ProcessExit::Exited(ExitCode::const_new::<7>()),
        &long_utf8,
        &long_utf8,
    );
    assert!(fail.contains("exit=code_7"));
    assert!(fail.contains("stderr:\n"));
    assert!(fail.contains("stdout:\n"));
    assert!(fail.len() <= MAX_GATE_FEEDBACK_BYTES);

    // Signal termination + empty stdout/stderr.
    let signaled =
        format_gate_failure_context(&tid, attempt, &cmd, ProcessExit::Signaled, "   ", "");
    assert!(signaled.contains("exit=terminated_by_signal"));
    assert!(!signaled.contains("stderr:"));
    assert!(!signaled.contains("stdout:"));

    // Timeout formatting and MAX_GATE_FEEDBACK_BYTES truncation.
    let timeout_msg =
        format_gate_timeout_context(&tid, attempt, &cmd, CliTimeoutSecs::const_new::<45>());
    assert!(timeout_msg.contains("exit=timed_out"));
    assert!(timeout_msg.contains("timeout=PT45S"));
    assert!(timeout_msg.len() <= MAX_GATE_FEEDBACK_BYTES);

    let wide_args: Vec<String> = (0..64).map(|_| "z".repeat(40)).collect();
    let wide_cmd = GateCommandSpec {
        fails_before_work: false,
        program: ProgramName::try_new("cargo".to_owned()).expect("prog"),
        args: CommandArgs::try_new(wide_args).expect("args"),
        timeout_secs: None,
    };
    let truncated = format_gate_failure_context(
        &tid,
        attempt,
        &wide_cmd,
        ProcessExit::Exited(ExitCode::const_new::<1>()),
        &long_utf8,
        &long_utf8,
    );
    assert!(truncated.len() <= MAX_GATE_FEEDBACK_BYTES);
    assert!(truncated.len() >= MAX_GATE_FEEDBACK_BYTES - 3);
}

struct FailingGateReader;

impl std::io::Read for FailingGateReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("simulated read error"))
    }
}

fn failing_gate_digest(_: &[u8]) -> Result<ArtifactDigest, symbiote_kernel::ArtifactDigestError> {
    ArtifactDigest::try_new("not-valid-hex".to_owned())
}

fn failing_absolute(_: &Path) -> std::io::Result<PathBuf> {
    Err(std::io::Error::other("simulated cwd failure"))
}

#[test]
fn gate_spec_io_and_digest_error_helpers_fail_closed() {
    assert!(matches!(
        read_gate_spec_bytes(&mut FailingGateReader, Path::new("/ext/gates.json")),
        Err(AppError::Io { operation: "read gate spec file", .. })
    ));
    assert!(matches!(
        digest_gate_spec_with(b"abc", Path::new("/ext/gates.json"), failing_gate_digest),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));
    assert_eq!(
        lexical_absolute_with(Path::new("rel/dir"), failing_absolute),
        PathBuf::from("rel/dir")
    );

    // GateSpecSource::Commands rejects workspace-relative command paths.
    let root = TempFixture::new("cmd-authority-and-digest");
    let workdir = root.path().join("work");
    let ext = root.path().join("ext");
    fs::create_dir_all(&workdir).expect("mkdir work");
    fs::create_dir_all(&ext).expect("mkdir ext");
    let canon_work = fs::canonicalize(&workdir).expect("canon work");
    let protected = vec![working_dir(&canon_work)];
    let bad_cmd_cfg = GateCliConfig {
        source: GateSpecSource::Commands(vec![
            GateCommandLine::try_new(format!("{}/run.sh", canon_work.display())).expect("cmd line"),
        ]),
        max_tries: MaxTaskTries::const_new::<2>(),
    };
    assert!(matches!(
        ResolvedGatePolicy::resolve(&bad_cmd_cfg, &[task_id("T-1")], &protected),
        Err(AppError::InvalidConfig { field: "gate_cmd", .. })
    ));

    // GateSpecSource::Commands also propagates parse_command_line errors (oversized program name).
    let over_args_cmd = GateCliConfig {
        source: GateSpecSource::Commands(vec![
            GateCommandLine::try_new("a".repeat(300)).expect("cmd line"),
        ]),
        max_tries: MaxTaskTries::const_new::<2>(),
    };
    assert!(matches!(
        ResolvedGatePolicy::resolve(&over_args_cmd, &[task_id("T-1")], &protected),
        Err(AppError::InvalidConfig { field: "gate_cmd", .. })
    ));

    // resolve_manifest_file_with propagates digester errors cleanly.
    let valid = ext.join("valid.json");
    fs::write(
        &valid,
        serde_json::json!({ "format_version": 1, "gates": [{ "program": "true" }] }).to_string(),
    )
    .expect("write");
    let spec_path = GateSpecPath::try_new(valid.to_str().expect("utf8").to_owned()).expect("path");
    assert!(matches!(
        resolve_manifest_file_with(
            &spec_path,
            MaxTaskTries::const_new::<2>(),
            &[task_id("T-1")],
            std::slice::from_ref(&canon_work),
            failing_gate_digest,
        ),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));

    // Canonical protected dir avoids duplicate entry while symlinked dir adds canonical alias.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let alias = root.path().join("work-alias");
        symlink(&canon_work, &alias).expect("symlink");
        // Passing the symlink alone appends its distinct canonical target.
        let alias_only = canonical_protected_paths(&[working_dir(&alias)]);
        assert!(alias_only.iter().any(|p| p == &alias));
        assert!(alias_only.iter().any(|p| p == &canon_work));
        // Passing canonical first avoids duplicating it when the symlink resolves to it.
        let dirs = vec![working_dir(&canon_work), working_dir(&alias)];
        let expanded = canonical_protected_paths(&dirs);
        assert!(expanded.iter().any(|p| p == &canon_work));
        assert!(expanded.iter().any(|p| p == &alias));
    }

    // Exercise TaskAttempt serde deserialization in symbiote-plan/serde.
    let map_ok: TaskAttempt =
        serde_json::from_str(r#"{"try_number":1,"max_tries":2}"#).expect("map attempt");
    assert_eq!(map_ok.try_number().as_u8(), 1);
    assert_eq!(map_ok.max_tries().as_u8(), 2);
    assert!(serde_json::from_str::<TaskAttempt>(r#"{"try_number":3,"max_tries":2}"#).is_err());
    assert!(serde_json::from_str::<TaskAttempt>("[1, 2]").is_err());
}

#[test]
fn prepare_plan_execution_and_bindings_cover_gate_loop_unit_paths() {
    use super::super::bindings::{
        SessionRunConfig, build_persisted_plan_bindings_with_gates, decode_plan_bindings_bytes,
    };
    use super::super::prepare_plan_execution;
    use crate::cli::{
        CatalogMode, CliEnvPassthrough, CliProviderChoice, ExecutionMode, MaxBlockedPolls,
        MaxTicks, PlanCapacity, PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode,
        RunPlanOptions,
    };
    use symbiote_adapter_cli::{BuildCacheConfig, CliExecutionMode};
    use symbiote_scheduler::Capacity;

    let root = TempFixture::new("prepare-gate-loop");
    let plan_dir = root.path().join("repo");
    let wt_dir = root.path().join("wt-a");
    fs::create_dir_all(&plan_dir).expect("mkdir repo");
    fs::create_dir_all(&wt_dir).expect("mkdir wt");
    let plan_file = plan_dir.join("plan.yaml");
    fs::write(
        &plan_file,
        format!(
            "tasks:\n  - id: T-A\n    title: Alpha\n    status: pending\n    git_worktree_path: {}\n  - id: T-B\n    title: Beta\n    status: pending\n    depends_on: [T-A]\n",
            wt_dir.display()
        ),
    )
    .expect("write plan");

    let gate_cfg = GateCliConfig {
        source: GateSpecSource::Commands(vec![
            GateCommandLine::try_new("true".to_owned()).expect("cmd"),
        ]),
        max_tries: MaxTaskTries::const_new::<2>(),
    };
    let options = RunPlanOptions {
        plan_path: PlanPath::try_new(plan_file.to_str().expect("utf8").to_owned()).expect("plan"),
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::WorkspaceWrite,
        env_passthrough: CliEnvPassthrough::default(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
        filter: PlanFilterMode::All,
        catalog: CatalogMode::None,
        state_dir: None,
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<64>(),
        poll_ms: PollIntervalMs::const_new::<10>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<10>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: BuildCacheConfig::Disabled,
        gate_config: Some(gate_cfg),
        format: crate::cli::OutputFormat::Text,
    };

    let prepared = prepare_plan_execution(&options)
        .expect("prepare ok")
        .expect("execute mode returns prepared tuple");
    let (compiled, steps, _router, gate_routes, persisted, _provider_cfg, cap, _target) = *prepared;
    assert_eq!(gate_routes.len(), 4);
    assert!(persisted.run_config.gate_loop.is_some());

    // Cover PersistedPlanBindings structural mismatch on `gate_loop` and corrupt decode validation.
    let base_dir = working_dir(&fs::canonicalize(&plan_dir).expect("canon repo"));
    let other_bindings =
        build_persisted_plan_bindings_with_gates(&compiled, &steps, &options, cap, &base_dir, None);
    let cfg_with_gates = SessionRunConfig {
        worker_mode: options.worker_mode,
        catalog: options.catalog,
        provider: options.provider,
        model: options.model.clone(),
        base_dir: base_dir.clone(),
        capacity: cap,
        task_timeout: symbiote::TaskTimeout::DEFAULT,
        pass_env: Vec::new(),
        pass_secret_env: Vec::new(),
        gate_loop: persisted.run_config.gate_loop.clone(),
    };
    let cfg_without_gates = SessionRunConfig { gate_loop: None, ..cfg_with_gates.clone() };
    assert!(cfg_with_gates.verify_structural_match(&cfg_without_gates).is_err());
    assert!(other_bindings.run_config.gate_loop.is_none());

    // Corrupt persisted `gate_loop` (empty default_gates and task_gates) fails decode cleanly.
    let mut bad_json: serde_json::Value =
        serde_json::to_value(&persisted).expect("serialize bindings");
    bad_json["gate_loop"]["default_gates"] = serde_json::json!([]);
    bad_json["gate_loop"]["task_gates"] = serde_json::json!({});
    let bad_bytes = serde_json::to_vec(&bad_json).expect("to_vec");
    assert!(matches!(
        decode_plan_bindings_bytes(&bad_bytes, Path::new("/tmp/plan_bindings.json")),
        Err(AppError::InvalidConfig { field: "gate_loop", .. })
    ));
}

#[test]
fn open_session_persistence_and_dangling_context_log_cover_unit_paths() {
    let root = TempFixture::new("persistence-and-ctx");
    let state_dir_path = root.path().join("state");
    fs::create_dir_all(&state_dir_path).expect("mkdir state");
    let state_dir_dom =
        crate::cli::StateDirPath::try_new(state_dir_path.to_str().expect("utf8").to_owned())
            .expect("state dir");
    let temp_id = symbiote_runtime::OsTempIdPort::new();
    let mut open_anchor = super::super::platform::PlanDirAnchor::open;
    let (persistence, _anchor) = super::super::open_session_persistence_and_anchor_with_dyn(
        &state_dir_dom,
        &temp_id,
        &mut open_anchor,
    )
    .expect("open persistence and anchor ok");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(root.path().join("missing-context-log"), persistence.context_log_path())
            .expect("dangling context.log symlink");
        let ro_persistence =
            symbiote_runtime::SessionPersistence::open_readonly(state_dir_dom.as_str())
                .expect("open readonly persistence");
        assert!(matches!(
            super::super::load_readonly_context_log(&state_dir_dom, &ro_persistence),
            super::super::LoadedContextLog::Unreadable(_)
        ));
    }
}

#[test]
fn step_synthetic_in_doubt_recovery_recovers_gate_pass_step() {
    use symbiote_atlas::InMemoryPatternCatalog;
    use symbiote_context::{Context, ContextStore};
    use symbiote_kernel::{Fact, SessionId};
    use symbiote_petri::GuardTag;
    use symbiote_plan::{PlanFilter, PlanStepKind, PlanTask, TaskGraph, TaskStatus, TaskTitle};
    use symbiote_runtime::{Coordinator, DeterministicEnv, InMemoryEventLogStore, TickOutcome};
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};
    use symbiote_sim::{CapabilityBehavior, FaultProfile, SimSeed, SimWorker};

    let graph = TaskGraph::try_new(vec![PlanTask::new(
        task_id("T-1"),
        TaskTitle::try_new("One".to_owned()).expect("title"),
        TaskStatus::Pending,
    )])
    .expect("graph");
    let compiled = graph
        .compile_with_gate_loop(PlanFilter::All, MaxTaskTries::const_new::<1>())
        .expect("plan");
    let gate_pass_tid = compiled
        .bindings()
        .values()
        .find_map(|b| (b.kind() == PlanStepKind::GatePass).then_some(b.transition_id()))
        .expect("gate_pass transition");

    let mut worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
    for &cap in compiled.bindings().keys() {
        let _ = worker.register_capability(cap, CapabilityBehavior::ok("ok"));
    }

    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    drop(
        coord
            .start_session(
                SessionId::const_new::<1>(),
                compiled.workflow().clone(),
                Context::empty(),
                GuardTag::const_new::<1>(),
            )
            .expect("start"),
    );

    let mut gate_pass_job = None;
    for _ in 0..64 {
        match coord.tick().expect("tick") {
            TickOutcome::Progressed(accepted) => match accepted.payload() {
                Fact::JobCreated { job, transition, .. } if *transition == gate_pass_tid => {
                    gate_pass_job = Some(*job);
                }
                Fact::JobSubmitted { job, .. } if Some(*job) == gate_pass_job => break,
                _ => {}
            },
            TickOutcome::Blocked(_) => {
                let _ = coord.worker_mut().step_delivery();
            }
            _ => {}
        }
    }
    assert!(gate_pass_job.is_some());

    let store = coord.store().clone();
    let contexts = coord.contexts().clone();
    let mut recovered = Coordinator::recover(
        store,
        InMemoryPatternCatalog::new(),
        SimWorker::new(SimSeed(2), FaultProfile::clean()),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        contexts,
    )
    .expect("recover coordinator");
    let in_doubt_tick = recovered.tick().expect("tick marks GatePass InDoubt");
    assert!(matches!(
        in_doubt_tick,
        TickOutcome::Progressed(ref accepted) if matches!(accepted.payload(), Fact::JobInDoubt { .. })
    ));

    let ev_fact =
        super::super::execution::step_synthetic_in_doubt_recovery_dyn(&mut recovered, &compiled)
            .expect("record evidence")
            .expect("evidence accepted");
    assert!(matches!(ev_fact.payload(), Fact::RetryEvidenceRecorded { .. }));

    let retry_fact =
        super::super::execution::step_synthetic_in_doubt_recovery_dyn(&mut recovered, &compiled)
            .expect("retry gate pass")
            .expect("retry accepted");
    assert!(matches!(retry_fact.payload(), Fact::JobRetried { .. }));

    assert!(
        super::super::execution::step_synthetic_in_doubt_recovery_dyn(&mut recovered, &compiled)
            .expect("no more synthetic in-doubt")
            .is_none()
    );
}
