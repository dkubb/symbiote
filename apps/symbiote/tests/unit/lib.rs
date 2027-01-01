use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use symbiote_adapter_cli::FakeProcessRunner;

use super::{AppError, CliParseError, execute_command_with, parse_cli_args, run_cli};

const MAX_EXCLUSIVE_TEMP_DIR_ATTEMPTS: usize = 64;

struct ExclusiveTempDir {
    path: PathBuf,
}

impl ExclusiveTempDir {
    fn create_in(
        base: &Path,
        prefix: &str,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("{prefix}-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "failed to create exclusive temp dir `{prefix}` under `{}` after {max_attempts} attempts",
                base.display()
            ),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ExclusiveTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

mod execute_command_with {
    use super::*;

    #[test]
    fn dispatches_demo_dst_schema_and_all_three_providers_with_fakes() {
        #[cfg(feature = "sim")]
        {
            let demo_cmd = parse_cli_args(["demo", "--seed", "1", "--chaos", "--json"]);
            assert!(demo_cmd.is_ok());
            if let Ok(cmd) = demo_cmd {
                let output = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                assert!(output.is_ok());
                if let Ok(raw) = output {
                    let val = serde_json::from_str::<Value>(&raw);
                    assert!(val.is_ok());
                    if let Ok(v) = val {
                        assert_eq!(v["seed"], 1);
                        assert_eq!(v["splices_admitted"], 2);
                    }
                }
            }

            let dst_cmd = parse_cli_args(["dst", "--start-seed", "1", "--seeds", "2", "--json"]);
            assert!(dst_cmd.is_ok());
            if let Ok(cmd) = dst_cmd {
                let output = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                assert!(output.is_ok());
                if let Ok(raw) = output {
                    let val = serde_json::from_str::<Value>(&raw);
                    assert!(val.is_ok());
                    if let Ok(v) = val {
                        assert_eq!(v["seeds_executed"], 2);
                        assert_eq!(v["oracle_failures"], 0);
                    }
                }
            }
        }

        let schema_cmd = parse_cli_args(["schema"]);
        assert!(schema_cmd.is_ok());
        if let Ok(cmd) = schema_cmd {
            let output = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
            assert!(output.is_ok());
            if let Ok(raw) = output {
                assert!(serde_json::from_str::<Value>(&raw).is_ok());
            }
        }
    }

    #[test]
    fn dispatches_run_for_agy_codex_and_openresponses_over_fake_runner() {
        // agy
        let mut agy_runner = FakeProcessRunner::new();
        for note in ["p1", "v1"] {
            agy_runner.push_stdout(
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": [note] }
                })
                .to_string(),
            );
        }
        let agy_cmd = parse_cli_args(["run", "--provider", "agy", "--goal", "g", "--json"]);
        assert!(agy_cmd.is_ok());
        if let Ok(cmd) = agy_cmd {
            let res = execute_command_with(&cmd, agy_runner, |_| None);
            assert!(res.is_ok());
            if let Ok(raw) = res {
                let parsed = serde_json::from_str::<Value>(&raw);
                assert_eq!(
                    parsed.ok().and_then(|v| v["provider"].as_str().map(ToOwned::to_owned)),
                    Some("agy".to_owned())
                );
            }
        }

        // codex
        let mut codex_runner = FakeProcessRunner::new();
        for note in ["p2", "v2"] {
            codex_runner.push_stdout(
                json!({
                    "type": "item.completed",
                    "item": {
                        "type": "agent_message",
                        "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                    }
                })
                .to_string(),
            );
        }
        let codex_cmd =
            parse_cli_args(["run", "--provider", "codex", "--goal", "g", "--model", "gpt-5.4"]);
        assert!(codex_cmd.is_ok());
        if let Ok(cmd) = codex_cmd {
            let res = execute_command_with(&cmd, codex_runner, |_| None);
            assert!(res.is_ok());
            if let Ok(text) = res {
                assert!(text.contains("provider: codex"));
                assert!(text.contains("final_context: [g, p2, v2]"));
            }
        }

        // openresponses via CurlHttpTransport<FakeProcessRunner>
        let mut curl_runner = FakeProcessRunner::new();
        for note in ["p3", "v3"] {
            let body = json!({
                "id": "resp-1",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "content": [{
                        "type": "output_text",
                        "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                    }]
                }]
            });
            curl_runner.push_stdout(format!("{body}\n200"));
        }
        let llm_cmd =
            parse_cli_args(["run", "--provider", "openresponses", "--goal", "g", "--json"]);
        assert!(llm_cmd.is_ok());
        if let Ok(cmd) = llm_cmd {
            let res = execute_command_with(&cmd, curl_runner, |key| match key {
                "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
                "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
                "OPENRESPONSES_API_KEY" => Some("sk-secret-env".to_owned()),
                _ => None,
            });
            assert!(res.is_ok());
            if let Ok(raw) = res {
                assert!(!raw.contains("sk-secret-env"));
                let parsed = serde_json::from_str::<Value>(&raw);
                assert_eq!(
                    parsed.ok().and_then(|v| v["provider"].as_str().map(ToOwned::to_owned)),
                    Some("openresponses".to_owned())
                );
            }
        }
    }

    #[test]
    fn forwards_worker_mode_workspace_write_to_agy_and_codex_run_commands() {
        let mut agy_fake = FakeProcessRunner::new();
        for note in ["p1", "v1"] {
            agy_fake.push_stdout(
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": [note] }
                })
                .to_string(),
            );
        }
        let agy_shared = symbiote_adapter_cli::SharedProcessRunner::new(agy_fake);
        let agy_cmd = parse_cli_args([
            "run",
            "--provider",
            "agy",
            "--goal",
            "edit",
            "--worker-mode",
            "workspace-write",
        ]);
        assert!(agy_cmd.is_ok());
        if let Ok(cmd) = agy_cmd {
            assert!(execute_command_with(&cmd, agy_shared.clone(), |_| None).is_ok());
            let recorded = agy_shared.inspect(|r| r.recorded().to_vec()).unwrap_or_default();
            assert_eq!(recorded.len(), 2);
            for spec in recorded {
                assert_eq!(
                    &spec.args.as_slice()[..5],
                    &["--sandbox", "--output-format", "json", "--mode", "auto"]
                );
            }
        }

        let mut codex_fake = FakeProcessRunner::new();
        for note in ["p2", "v2"] {
            codex_fake.push_stdout(
                json!({
                    "type": "item.completed",
                    "item": {
                        "type": "agent_message",
                        "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                    }
                })
                .to_string(),
            );
        }
        let codex_shared = symbiote_adapter_cli::SharedProcessRunner::new(codex_fake);
        let codex_cmd = parse_cli_args([
            "run",
            "--provider",
            "codex",
            "--goal",
            "edit",
            "--worker-mode",
            "workspace-write",
        ]);
        assert!(codex_cmd.is_ok());
        if let Ok(cmd) = codex_cmd {
            assert!(execute_command_with(&cmd, codex_shared.clone(), |_| None).is_ok());
            let recorded = codex_shared.inspect(|r| r.recorded().to_vec()).unwrap_or_default();
            assert_eq!(recorded.len(), 2);
            for spec in recorded {
                assert_eq!(
                    &spec.args.as_slice()[..7],
                    &[
                        "exec",
                        "--json",
                        "--ephemeral",
                        "--sandbox",
                        "workspace-write",
                        "--color",
                        "never",
                    ]
                );
            }
        }
    }

    struct StubHandle;

    impl symbiote_adapter_cli::SpawnedProcess for StubHandle {
        fn try_wait(
            &mut self,
        ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessError>
        {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), symbiote_adapter_cli::ProcessError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct ForwardingSpyRunner {
        ceiling: Option<symbiote_adapter_cli::CliTimeoutSecs>,
        last_budget_ms: Option<u64>,
        last_timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
        last_env_policy: Option<symbiote_adapter_cli::ChildEnvPolicy>,
        last_cancelled: Option<bool>,
        next_stop_mode: u8,
    }

    impl symbiote_adapter_cli::ProcessRunner for ForwardingSpyRunner {
        fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
            self.ceiling
        }

        fn run(
            &mut self,
            _spec: &symbiote_adapter_cli::CommandSpec,
        ) -> Result<symbiote_adapter_cli::ProcessOutput, symbiote_adapter_cli::ProcessError>
        {
            Ok(symbiote_adapter_cli::ProcessOutput::new(
                symbiote_adapter_cli::ProcessExit::SUCCESS,
                "run".to_owned(),
                String::new(),
            ))
        }

        fn run_with_budget(
            &mut self,
            _spec: &symbiote_adapter_cli::CommandSpec,
            timeout: symbiote_adapter_cli::CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<symbiote_adapter_cli::ProcessOutput, symbiote_adapter_cli::ProcessError>
        {
            self.last_timeout = Some(timeout);
            self.last_budget_ms = Some(budget_ms);
            Ok(symbiote_adapter_cli::ProcessOutput::new(
                symbiote_adapter_cli::ProcessExit::SUCCESS,
                "budget".to_owned(),
                String::new(),
            ))
        }

        fn run_cancellable_with_budget(
            &mut self,
            spec: &symbiote_adapter_cli::CommandSpec,
            timeout: symbiote_adapter_cli::CliTimeoutSecs,
            budget_ms: u64,
            _cancelled: &std::sync::atomic::AtomicBool,
        ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessError>
        {
            self.run_with_budget(spec, timeout, budget_ms).map(Some)
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &symbiote_adapter_cli::CommandSpec,
            timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
            _cancelled: Option<&std::sync::atomic::AtomicBool>,
        ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessFailure>
        {
            self.last_timeout = timeout;
            self.last_budget_ms = budget_ms;
            match self.next_stop_mode {
                0 => Ok(Some(symbiote_adapter_cli::ProcessOutput::new(
                    symbiote_adapter_cli::ProcessExit::SUCCESS,
                    "stop-ok".to_owned(),
                    String::new(),
                ))),
                1 => Ok(None),
                _ => Err(symbiote_adapter_cli::ProcessFailure::with_unconfirmed_stop(
                    symbiote_adapter_cli::ProcessError::UnconfirmedTermination(
                        "still alive".to_owned(),
                    ),
                    symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(StubHandle)),
                )),
            }
        }

        fn run_with_env_policy(
            &mut self,
            spec: &symbiote_adapter_cli::CommandSpec,
            env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
            timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
            cancelled: Option<&std::sync::atomic::AtomicBool>,
        ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessFailure>
        {
            self.last_env_policy = Some(env_policy.clone());
            self.last_cancelled =
                cancelled.map(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
            self.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
        }
    }

    #[test]
    fn dyn_process_runner_forwards_run_cancellable_to_inner_runner() {
        use std::sync::atomic::AtomicBool;
        use symbiote_adapter_cli::{
            CommandArgs, CommandSpec, CommandStdin, ProcessExit, ProcessOutput, ProcessRunner,
            ProgramName, SharedProcessRunner,
        };

        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("ok");
        let shared = SharedProcessRunner::new(fake);
        let mut inner = shared.clone();
        let spec = CommandSpec {
            program: ProgramName::AGY,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };

        assert_eq!(
            shared.inspect(|_| {
                let mut wrapper = super::super::DynProcessRunner(&mut inner);
                let cancelled = AtomicBool::new(true);
                wrapper.run_cancellable(&spec, &cancelled)
            }),
            Ok(Ok(None))
        );

        let mut wrapper = super::super::DynProcessRunner(&mut inner);
        let active = AtomicBool::new(false);
        assert_eq!(
            wrapper.run_cancellable(&spec, &active),
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())))
        );
    }

    #[test]
    fn dyn_process_runner_and_sync_spawner_forward_run_and_timeout_methods() {
        use std::sync::atomic::AtomicBool;
        use symbiote_adapter_cli::{
            CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessExit, ProcessOutput,
            ProcessRunner, ProcessSpawner, ProgramName, SpawnedProcess,
        };

        let timeout = CliTimeoutSecs::const_new::<9>();
        let spec = CommandSpec {
            program: ProgramName::AGY,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("r1");
        fake.push_stdout("r2");
        fake.push_stdout("r3");
        fake.push_stdout("s1");

        let mut dyn_runner = super::super::DynProcessRunner(&mut fake);
        assert_eq!(
            dyn_runner.run(&spec),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "r1".to_owned(), String::new()))
        );
        assert_eq!(
            dyn_runner.run_with_timeout(&spec, timeout),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "r2".to_owned(), String::new()))
        );
        let not_cancelled = AtomicBool::new(false);
        assert_eq!(
            dyn_runner.run_cancellable_with_timeout(&spec, timeout, &not_cancelled),
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "r3".to_owned(), String::new())))
        );

        let mut sync_spawner = super::super::SyncRunnerSpawner(&mut fake);
        let spawned = sync_spawner.spawn_with_timeout(&spec, timeout);
        assert!(spawned.is_ok());
        if let Ok(mut handle) = spawned {
            assert_eq!(
                handle.try_wait().as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                Ok(Some("s1"))
            );
        }
    }

    #[test]
    fn dyn_process_runner_forwards_ceiling_budget_and_stop_handle() {
        use core::str::FromStr;
        use std::sync::atomic::AtomicBool;
        use symbiote_adapter_cli::{
            CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError, ProcessFailure,
            ProcessRunner, ProgramName,
        };

        let ceiling = CliTimeoutSecs::const_new::<12>();
        let call_timeout = CliTimeoutSecs::const_new::<7>();
        let spec = ProgramName::from_str("echo").ok().map(|program| CommandSpec {
            program,
            args: CommandArgs::default(),
            stdin: CommandStdin::default(),
            working_dir: None,
        });
        assert!(spec.is_some());
        let Some(spec) = spec else {
            return;
        };

        let mut spy = ForwardingSpyRunner { ceiling: Some(ceiling), ..Default::default() };
        let cancel = AtomicBool::new(false);
        {
            let mut dyn_runner = super::super::DynProcessRunner(&mut spy);
            assert_eq!(dyn_runner.max_timeout(), Some(ceiling));
            let out = dyn_runner.run_with_budget(&spec, call_timeout, 432);
            assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("budget"));
            let out_c = dyn_runner.run_cancellable_with_budget(&spec, call_timeout, 321, &cancel);
            assert!(out_c.is_ok());
        }
        assert_eq!(spy.last_timeout, Some(call_timeout));
        assert_eq!(spy.last_budget_ms, Some(321));

        spy.next_stop_mode = 2;
        {
            let mut dyn_runner = super::super::DynProcessRunner(&mut spy);
            let err = dyn_runner.run_with_stop_handle(
                &spec,
                Some(call_timeout),
                Some(210),
                Some(&cancel),
            );
            assert!(matches!(
                err,
                Err(ProcessFailure::Unconfirmed {
                    error: ProcessError::UnconfirmedTermination(_),
                    stop_handle: Some(_)
                })
            ));
        }
        assert_eq!(spy.last_budget_ms, Some(210));
    }

    #[test]
    fn dyn_process_runner_forwards_env_policy_for_direct_and_run_commands() {
        use core::str::FromStr;
        use std::sync::atomic::AtomicBool;
        use symbiote_adapter_cli::{
            ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError,
            ProcessFailure, ProcessRunner, ProgramName, SharedProcessRunner,
        };

        let call_timeout = CliTimeoutSecs::const_new::<7>();
        let spec = ProgramName::from_str("echo").ok().map(|program| CommandSpec {
            program,
            args: CommandArgs::default(),
            stdin: CommandStdin::default(),
            working_dir: None,
        });
        assert!(spec.is_some());
        let Some(spec) = spec else {
            return;
        };

        let mut spy = ForwardingSpyRunner::default();
        let policy = ChildEnvPolicy::codex_operational();
        let cancel = AtomicBool::new(true);
        {
            let mut dyn_runner = super::super::DynProcessRunner(&mut spy);
            let out = dyn_runner.run_with_env_policy(
                &spec,
                &policy,
                Some(call_timeout),
                Some(345),
                Some(&cancel),
            );
            assert_eq!(
                out.as_ref().ok().and_then(|o| o.as_ref().map(|p| p.stdout.as_str())),
                Some("stop-ok")
            );
        }
        assert_eq!(spy.last_env_policy, Some(policy.clone()));
        assert_eq!(spy.last_timeout, Some(call_timeout));
        assert_eq!(spy.last_budget_ms, Some(345));
        assert_eq!(spy.last_cancelled, Some(true));

        spy.next_stop_mode = 2;
        {
            let mut dyn_runner = super::super::DynProcessRunner(&mut spy);
            let err = dyn_runner.run_with_env_policy(
                &spec,
                &ChildEnvPolicy::network_proxy_and_ca(),
                None,
                Some(123),
                None,
            );
            assert!(matches!(
                err,
                Err(ProcessFailure::Unconfirmed {
                    error: ProcessError::UnconfirmedTermination(_),
                    stop_handle: Some(_)
                })
            ));
        }
        assert_eq!(spy.last_env_policy, Some(ChildEnvPolicy::network_proxy_and_ca()));
        assert_eq!(spy.last_cancelled, None);

        // End-to-end `sym run` via execute_command_with forwards provider env policies.
        let mut agy_fake = FakeProcessRunner::new();
        for note in ["p1", "v1"] {
            agy_fake.push_stdout(
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": [note] }
                })
                .to_string(),
            );
        }
        let agy_shared = SharedProcessRunner::new(agy_fake);
        let agy_cmd = parse_cli_args(["run", "--provider", "agy", "--goal", "g"]);
        assert!(agy_cmd.is_ok());
        if let Ok(cmd) = agy_cmd {
            assert!(execute_command_with(&cmd, agy_shared.clone(), |_| None).is_ok());
            let policies =
                agy_shared.inspect(|r| r.recorded_env_policies().to_vec()).unwrap_or_default();
            assert_eq!(policies, vec![ChildEnvPolicy::network_proxy_and_ca(); 2]);
        }

        let mut codex_fake = FakeProcessRunner::new();
        for note in ["p2", "v2"] {
            codex_fake.push_stdout(
                json!({
                    "type": "item.completed",
                    "item": {
                        "type": "agent_message",
                        "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                    }
                })
                .to_string(),
            );
        }
        let codex_shared = SharedProcessRunner::new(codex_fake);
        let codex_cmd = parse_cli_args(["run", "--provider", "codex", "--goal", "g"]);
        assert!(codex_cmd.is_ok());
        if let Ok(cmd) = codex_cmd {
            assert!(execute_command_with(&cmd, codex_shared.clone(), |_| None).is_ok());
            let policies =
                codex_shared.inspect(|r| r.recorded_env_policies().to_vec()).unwrap_or_default();
            assert_eq!(policies, vec![ChildEnvPolicy::codex_operational(); 2]);
        }
    }

    #[test]
    fn sync_runner_spawner_executes_and_handles_completed_or_killed_handles() {
        use symbiote_adapter_cli::{
            CommandArgs, CommandSpec, CommandStdin, ProcessSpawner, ProgramName, SpawnedProcess,
        };

        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("done");
        fake.push_stdout("kill-me");
        let spec = CommandSpec {
            program: ProgramName::AGY,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };

        let mut spawner = super::super::SyncRunnerSpawner(&mut fake);
        let h1 = spawner.spawn(&spec);
        assert!(h1.is_ok());
        if let Ok(mut handle) = h1 {
            assert!(matches!(handle.try_wait(), Ok(Some(out)) if out.stdout == "done"));
            assert!(handle.try_wait().is_err());
        }
        let h2 = spawner.spawn(&spec);
        assert!(h2.is_ok());
        if let Ok(mut handle) = h2 {
            assert_eq!(handle.kill(), Ok(()));
            assert!(handle.try_wait().is_err());
        }
    }

    #[test]
    fn sync_runner_spawner_forwards_ceiling_budget_and_stop_handle() {
        use core::str::FromStr;
        use symbiote_adapter_cli::{
            CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError, ProcessFailure,
            ProcessSpawner, ProgramName, SpawnedProcess,
        };

        let ceiling = CliTimeoutSecs::const_new::<12>();
        let call_timeout = CliTimeoutSecs::const_new::<7>();
        let spec = ProgramName::from_str("echo").ok().map(|program| CommandSpec {
            program,
            args: CommandArgs::default(),
            stdin: CommandStdin::default(),
            working_dir: None,
        });
        assert!(spec.is_some());
        let Some(spec) = spec else {
            return;
        };

        let mut spy = ForwardingSpyRunner { ceiling: Some(ceiling), ..Default::default() };
        spy.next_stop_mode = 0;
        {
            let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
            assert_eq!(spawner.max_timeout(), Some(ceiling));
            let budgeted = spawner.spawn_with_budget(&spec, call_timeout, 555);
            assert!(budgeted.is_ok());
            if let Ok(mut h) = budgeted {
                assert_eq!(
                    h.try_wait().as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                    Ok(Some("budget"))
                );
            }
            let ok_stop = spawner.spawn_with_stop_handle(&spec, Some(call_timeout), Some(666));
            assert!(ok_stop.is_ok());
            if let Ok(mut h) = ok_stop {
                assert_eq!(
                    h.try_wait().as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                    Ok(Some("stop-ok"))
                );
            }
        }
        assert_eq!(spy.last_budget_ms, Some(666));

        spy.next_stop_mode = 1;
        {
            let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
            assert!(matches!(
                spawner.spawn_with_stop_handle(&spec, Some(call_timeout), Some(777)),
                Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
            ));
        }

        spy.next_stop_mode = 2;
        {
            let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
            assert!(matches!(
                spawner.spawn_with_stop_handle(&spec, Some(call_timeout), Some(888)),
                Err(ProcessFailure::Unconfirmed {
                    error: ProcessError::UnconfirmedTermination(_),
                    stop_handle: Some(_)
                })
            ));
        }
    }

    #[test]
    fn sync_runner_spawner_forwards_env_policy_across_all_outcomes() {
        use core::str::FromStr;
        use symbiote_adapter_cli::{
            ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError,
            ProcessFailure, ProcessSpawner, ProgramName, SpawnedProcess,
        };

        let call_timeout = CliTimeoutSecs::const_new::<7>();
        let spec = ProgramName::from_str("echo").ok().map(|program| CommandSpec {
            program,
            args: CommandArgs::default(),
            stdin: CommandStdin::default(),
            working_dir: None,
        });
        assert!(spec.is_some());
        let Some(spec) = spec else {
            return;
        };

        let mut spy = ForwardingSpyRunner::default();
        let codex_policy = ChildEnvPolicy::codex_operational();
        spy.next_stop_mode = 0;
        {
            let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
            let ok_env =
                spawner.spawn_with_env_policy(&spec, &codex_policy, Some(call_timeout), Some(666));
            assert!(ok_env.is_ok());
            if let Ok(mut h) = ok_env {
                assert_eq!(
                    h.try_wait().as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                    Ok(Some("stop-ok"))
                );
            }
        }
        assert_eq!(spy.last_env_policy, Some(codex_policy.clone()));
        assert_eq!(spy.last_timeout, Some(call_timeout));
        assert_eq!(spy.last_budget_ms, Some(666));
        assert_eq!(spy.last_cancelled, None);

        spy.next_stop_mode = 1;
        {
            let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
            assert!(matches!(
                spawner.spawn_with_env_policy(
                    &spec,
                    &ChildEnvPolicy::network_proxy_and_ca(),
                    Some(call_timeout),
                    Some(777),
                ),
                Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
            ));
        }
        assert_eq!(spy.last_env_policy, Some(ChildEnvPolicy::network_proxy_and_ca()));

        spy.next_stop_mode = 2;
        {
            let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
            assert!(matches!(
                spawner.spawn_with_env_policy(&spec, &codex_policy, Some(call_timeout), Some(888),),
                Err(ProcessFailure::Unconfirmed {
                    error: ProcessError::UnconfirmedTermination(_),
                    stop_handle: Some(_)
                })
            ));
        }
        assert_eq!(spy.last_env_policy, Some(codex_policy));
    }

    #[test]
    fn sync_runner_spawner_forwards_run_plan_provider_env_policies() {
        use symbiote_adapter_cli::{ChildEnvPolicy, SharedProcessRunner};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = ExclusiveTempDir::create_in(
            &std::env::temp_dir(),
            "symbiote-lib-sync-spawner-env",
            &COUNTER,
            MAX_EXCLUSIVE_TEMP_DIR_ATTEMPTS,
        );
        assert!(dir.is_ok());
        let Ok(dir) = dir else {
            return;
        };
        let plan_file = dir.path().join("plan.yaml");
        assert!(
            fs::write(&plan_file, "tasks:\n- id: T-1\n  title: First\n  status: pending\n").is_ok()
        );
        let Some(plan_str) = plan_file.to_str() else {
            return;
        };

        let mut agy_fake = FakeProcessRunner::new();
        agy_fake.push_stdout(
            json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["t1-agy"] }
            })
            .to_string(),
        );
        let agy_shared = SharedProcessRunner::new(agy_fake);
        let agy_cmd = parse_cli_args(["run-plan", plan_str, "--provider", "agy", "--json"]);
        assert!(agy_cmd.is_ok());
        if let Ok(cmd) = agy_cmd {
            assert!(execute_command_with(&cmd, agy_shared.clone(), |_| None).is_ok());
            let policies =
                agy_shared.inspect(|r| r.recorded_env_policies().to_vec()).unwrap_or_default();
            assert_eq!(policies, vec![ChildEnvPolicy::network_proxy_and_ca()]);
        }

        let mut codex_fake = FakeProcessRunner::new();
        codex_fake.push_stdout(
            json!({
                "type": "item.completed",
                "item": {
                    "type": "agent_message",
                    "text": json!({ "outcome": 1, "context_delta": ["t1-codex"] }).to_string()
                }
            })
            .to_string(),
        );
        let codex_shared = SharedProcessRunner::new(codex_fake);
        let codex_cmd = parse_cli_args(["run-plan", plan_str, "--provider", "codex", "--json"]);
        assert!(codex_cmd.is_ok());
        if let Ok(cmd) = codex_cmd {
            assert!(execute_command_with(&cmd, codex_shared.clone(), |_| None).is_ok());
            let policies =
                codex_shared.inspect(|r| r.recorded_env_policies().to_vec()).unwrap_or_default();
            assert_eq!(policies, vec![ChildEnvPolicy::codex_operational()]);
        }
    }
}

mod plan_process_runner {
    use symbiote::{ExecutionMode, plan_process_runner};
    use symbiote_adapter_cli::{CliTimeoutSecs, ProcessSpawner};
    use symbiote_runtime::SystemClock;

    #[test]
    fn does_not_end_a_worker_before_the_limit_of_its_task() {
        for mode in [ExecutionMode::Execute, ExecutionMode::DryRun] {
            let runner = plan_process_runner(mode, SystemClock::new());
            assert_eq!(runner.max_timeout(), Some(CliTimeoutSecs::MAX), "{mode:?}");
        }
    }
}

mod run_cli {
    use super::*;
    use symbiote::{BudgetStopResumability, MaxTicks};

    const PLAN: &str = "tests/fixtures/parallel_tasks.yaml";

    #[test]
    fn reports_parallel_tasks_without_starting_workers() -> Result<(), Box<dyn std::error::Error>> {
        let output = run_cli(["run-plan", PLAN, "--dry-run", "--json"])?;
        let summary: Value = serde_json::from_str(&output)?;
        assert_eq!(summary["mode"], "dry-run");
        assert_eq!(summary["task_count"], 2);
        assert_eq!(summary["has_plan_fork"], true);
        Ok(())
    }

    #[test]
    fn stops_at_the_tick_limit_before_dispatching_workers() {
        // The first tick creates the synthetic fork, before either task can run.
        assert_eq!(
            run_cli(["run-plan", PLAN, "--max-ticks", "1"]),
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<1>(),
                resumability: BudgetStopResumability::Transient,
            })
        );
    }

    #[test]
    fn runs_demo_dst_schema_and_rejects_invalid_args() {
        #[cfg(feature = "sim")]
        {
            let demo_out = run_cli(["demo"]);
            assert!(demo_out.is_ok());
            if let Ok(text) = demo_out {
                assert!(text.contains("splices_admitted: 2"));
            }

            let dst_out = run_cli(["dst", "--seeds", "2"]);
            assert!(dst_out.is_ok());
            if let Ok(text) = dst_out {
                assert!(text.contains("seeds_executed: 2"));
                assert!(text.contains("oracle_failures: 0"));
            }
        }

        let schema_out = run_cli(["schema"]);
        assert!(schema_out.is_ok());
        if let Ok(text) = schema_out {
            assert!(serde_json::from_str::<Value>(&text).is_ok());
        }

        assert_eq!(
            run_cli(Vec::<String>::new()),
            Err(AppError::Parse(CliParseError::MissingSubcommand))
        );

        // Appending /responses exceeds the endpoint bound even with a configured environment.
        let url = format!("https://example.org/{}", "a".repeat(2_024));
        let result = run_cli([
            "run",
            "--provider",
            "openresponses",
            "--goal",
            "probe",
            "--model",
            "m",
            "--base-url",
            &url,
        ]);
        assert!(matches!(result, Err(AppError::InvalidConfig { field: "base_url", .. })));
    }
}

mod execute_run_plan_command {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static CMD_PLAN_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_CMD_PLAN_DIR_ATTEMPTS: usize = 64;

    struct TempCmdDir {
        path: PathBuf,
    }

    impl TempCmdDir {
        fn new() -> io::Result<Self> {
            Self::create_in(&std::env::temp_dir(), &CMD_PLAN_COUNTER, MAX_CMD_PLAN_DIR_ATTEMPTS)
        }

        fn create_in(base: &Path, counter: &AtomicU64, max_attempts: usize) -> io::Result<Self> {
            let pid = std::process::id();
            for _ in 0..max_attempts {
                let seq = counter.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("symbiote-lib-run-plan-{pid}-{seq}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Ok(Self { path }),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "failed to create exclusive command temp dir under `{}` after {max_attempts} attempts",
                    base.display()
                ),
            ))
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempCmdDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    #[test]
    fn dispatches_run_plan_dry_run_and_execute_via_execute_command_with() {
        let tmp = TempCmdDir::new();
        assert!(tmp.is_ok());
        let Ok(tmp) = tmp else {
            return;
        };
        let dir = tmp.path();
        let plan_file = dir.join("plan.yaml");
        assert!(
            fs::write(&plan_file, "tasks:\n- id: T-1\n  title: First\n  status: pending\n",)
                .is_ok()
        );
        if let Some(path_str) = plan_file.to_str() {
            let dry_cmd = parse_cli_args(["run-plan", path_str, "--dry-run", "--json"]);
            assert!(dry_cmd.is_ok());
            if let Ok(cmd) = dry_cmd {
                let dry_out = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                assert!(dry_out.is_ok());
                if let Ok(raw) = dry_out {
                    let parsed = serde_json::from_str::<Value>(&raw);
                    assert_eq!(parsed.ok().map(|v| v["mode"].clone()), Some(json!("dry-run")));
                }
            }

            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": ["t1-ok"] }
                })
                .to_string(),
            );
            let exec_cmd = parse_cli_args([
                "run-plan",
                path_str,
                "--state-dir",
                dir.join("state").to_str().unwrap_or("state"),
                "--json",
            ]);
            assert!(exec_cmd.is_ok());
            if let Ok(cmd) = exec_cmd {
                let exec_out = execute_command_with(&cmd, runner, |_| None);
                assert!(exec_out.is_ok());
                if let Ok(raw) = exec_out {
                    let parsed = serde_json::from_str::<Value>(&raw);
                    assert_eq!(parsed.ok().map(|v| v["mode"].clone()), Some(json!("execute")));
                }
            }

            if let Some(state_str) = dir.join("state").to_str() {
                let status_cmd = parse_cli_args(["status", state_str, "--json"]);
                assert!(status_cmd.is_ok());
                if let Ok(cmd) = status_cmd {
                    let status_out = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                    assert!(status_out.is_ok());
                    if let Ok(raw) = status_out {
                        let parsed = serde_json::from_str::<Value>(&raw);
                        assert_eq!(
                            parsed.ok().map(|v| v["disposition"].clone()),
                            Some(json!("completed"))
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn temp_cmd_dir_preserves_preexisting_marker_on_collision_and_early_error() {
        let sandbox = TempCmdDir::new();
        assert!(sandbox.is_ok());
        let Ok(sandbox) = sandbox else {
            return;
        };
        let pid = std::process::id();
        let colliding = sandbox.path().join(format!("symbiote-lib-run-plan-{pid}-0"));
        let marker = colliding.join("owner");
        assert!(fs::create_dir(&colliding).is_ok());
        assert!(fs::write(&marker, b"previous owner").is_ok());

        assert!(TempCmdDir::create_in(sandbox.path(), &AtomicU64::new(0), 1).is_err());
        assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

        let owned = TempCmdDir::create_in(sandbox.path(), &AtomicU64::new(0), 4);
        assert!(owned.is_ok());
        if let Ok(dir) = owned {
            let owned_path = dir.path().to_path_buf();
            assert_ne!(owned_path, colliding);
            let bad_plan = owned_path.join("bad.yaml");
            assert!(fs::write(&bad_plan, "not: [valid").is_ok());
            let raw = bad_plan.to_str();
            assert!(raw.is_some());
            if let Some(raw) = raw {
                let parsed = parse_cli_args(["run-plan", raw, "--dry-run"]);
                assert!(parsed.is_ok());
                if let Ok(cmd) = parsed {
                    assert!(
                        execute_command_with(&cmd, FakeProcessRunner::new(), |_| None).is_err()
                    );
                }
            }
            drop(dir);
            assert!(!owned_path.exists());
        }
        assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
    }
}

mod execute_plan_with_spawner {
    use symbiote_adapter_cli::ThreadedProcessSpawner;

    use super::super::{
        CatalogMode, CliExecutionMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks,
        OutputFormat, PlanExecutionOutput, PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode,
        RunPlanOptions, execute_plan_with_spawner,
    };
    use super::*;

    #[test]
    fn delegates_to_composition_root_system_clock_for_dry_run() {
        static EXEC_PLAN_COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = ExclusiveTempDir::create_in(
            &std::env::temp_dir(),
            "symbiote-lib-exec-plan",
            &EXEC_PLAN_COUNTER,
            MAX_EXCLUSIVE_TEMP_DIR_ATTEMPTS,
        );
        assert!(dir.is_ok());
        let Ok(dir) = dir else {
            return;
        };
        let plan_file = dir.path().join("plan.yaml");
        let write_ok = std::fs::write(
            &plan_file,
            "tasks:\n  - id: T-1\n    title: Check\n    status: pending\n    depends_on: []\n",
        );
        assert!(write_ok.is_ok());
        if let Some(raw) = plan_file.to_str()
            && let Ok(plan_path) = PlanPath::try_new(raw.to_owned())
        {
            let opts = RunPlanOptions {
                plan_path,
                provider: CliProviderChoice::Agy,
                worker_mode: CliExecutionMode::ReadOnly,
                env_passthrough: crate::CliEnvPassthrough::empty(),
                model: None,
                capacity: crate::PlanCapacity::Explicit(
                    symbiote_scheduler::Capacity::const_new::<1>(),
                ),
                filter: PlanFilterMode::Runnable,
                catalog: CatalogMode::None,
                state_dir: None,
                resume: ResumeMode::Fresh,
                execution_mode: ExecutionMode::DryRun,
                max_ticks: MaxTicks::const_new::<16>(),
                poll_ms: PollIntervalMs::const_new::<1>(),
                max_blocked_polls: MaxBlockedPolls::const_new::<16>(),
                task_timeout: None,
                liveness_timeout_secs: None,
                build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                gate_config: None,
                format: OutputFormat::Json,
            };
            let out = execute_plan_with_spawner(
                &opts,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            );
            assert!(matches!(out, Ok(PlanExecutionOutput::DryRun(_))));
        }
    }
}

mod execute_command_with_ports_tests {
    use core::num::NonZeroU32;
    use std::sync::Arc;

    use serde_json::json;
    use symbiote_adapter_cli::FakeProcessRunner;
    use symbiote_runtime::{
        EpochMillis, ManualClock, ManualDrainWait, ManualTempIdPort, MonotonicInstant,
    };

    use super::super::{
        execute_command_with_clock_and_temp_id, execute_command_with_ports, parse_cli_args,
    };
    use super::*;

    #[test]
    fn drives_run_plan_and_codex_run_deterministically_through_injected_ports() -> Result<(), String>
    {
        static PORTS_CMD_COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = ExclusiveTempDir::create_in(
            &std::env::temp_dir(),
            "symbiote-lib-cmd-ports",
            &PORTS_CMD_COUNTER,
            MAX_EXCLUSIVE_TEMP_DIR_ATTEMPTS,
        )
        .map_err(|err| format!("temp dir: {err}"))?;
        let plan_file = dir.path().join("plan.yaml");
        std::fs::write(
            &plan_file,
            "tasks:\n  - id: T-1\n    title: Run\n    status: pending\n    depends_on: []\n",
        )
        .map_err(|err| format!("write plan: {err}"))?;
        let state_dir = dir.path().join("state");

        let clock = Arc::new(ManualClock::at_epoch(
            MonotonicInstant::ZERO,
            EpochMillis::from_millis(1_700_000_000_000),
        ));
        let temp_id = Arc::new(
            ManualTempIdPort::new(dir.path(), NonZeroU32::MIN.saturating_add(54))
                .with_initial_seq(200),
        );
        let drain_wait = Arc::new(ManualDrainWait::new(Arc::clone(&clock)));

        let mut plan_runner = FakeProcessRunner::new();
        plan_runner.push_stdout(
            json!({
                "type": "item.completed",
                "item": {
                    "type": "agent_message",
                    "text": json!({ "outcome": 1, "context_delta": ["cli-plan-ok"] }).to_string()
                }
            })
            .to_string(),
        );
        let plan_str = plan_file.to_str().ok_or("utf8 plan path")?;
        let state_str = state_dir.to_str().ok_or("utf8 state dir")?;
        let plan_cmd = parse_cli_args([
            "run-plan",
            plan_str,
            "--provider",
            "codex",
            "--state-dir",
            state_str,
            "--json",
        ])
        .map_err(|err| format!("parse plan cmd: {err}"))?;
        let rendered = execute_command_with_ports(
            &plan_cmd,
            plan_runner,
            |_| None,
            clock.as_ref(),
            temp_id.as_ref(),
            drain_wait.as_ref(),
        )
        .map_err(|err| format!("execute plan cmd: {err}"))?;
        assert!(rendered.contains("cli-plan-ok"));
        // Durable logs, plan_bindings.json, artifacts, and Codex schema temp dir all used ManualTempIdPort.
        let seq_after_plan = temp_id.peek_next_seq();
        assert!(seq_after_plan >= 205, "expected seq >= 205, got {seq_after_plan}");

        // Also verify execute_command_with_clock_and_temp_id on `run --provider codex`.
        let mut run_runner = FakeProcessRunner::new();
        for note in ["p1", "v1"] {
            run_runner.push_stdout(
                json!({
                    "type": "item.completed",
                    "item": {
                        "type": "agent_message",
                        "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                    }
                })
                .to_string(),
            );
        }
        let run_cmd = parse_cli_args(["run", "--provider", "codex", "--goal", "ship", "--json"])
            .map_err(|err| format!("parse run cmd: {err}"))?;
        let run_out = execute_command_with_clock_and_temp_id(
            &run_cmd,
            run_runner,
            |_| None,
            clock.as_ref(),
            temp_id.as_ref(),
        )
        .map_err(|err| format!("execute run cmd: {err}"))?;
        assert!(run_out.contains("v1"));
        assert!(temp_id.peek_next_seq() > seq_after_plan);
        Ok(())
    }

    #[test]
    fn execute_command_propagates_openresponses_session_and_reconcile_errors() -> Result<(), String>
    {
        static WATCH_CMD_COUNTER: AtomicU64 = AtomicU64::new(0);
        let open_cmd = parse_cli_args([
            "run",
            "--provider",
            "openresponses",
            "--goal",
            "fail",
            "--max-ticks",
            "1",
        ])
        .map_err(|err| format!("parse openresponses cmd: {err}"))?;
        let env_lookup = |key: &str| match key {
            "OPENRESPONSES_BASE_URL" => Some("https://api.example.invalid/v1/responses".to_owned()),
            "OPENRESPONSES_MODEL" => Some("gpt-5".to_owned()),
            "OPENRESPONSES_API_KEY" => Some("test-key".to_owned()),
            _ => None,
        };
        let open_err = execute_command_with(&open_cmd, FakeProcessRunner::new(), env_lookup);
        assert!(matches!(open_err, Err(AppError::TickBudgetExceeded { .. })));

        let rec_cmd = parse_cli_args([
            "reconcile",
            "--state-dir",
            "/nonexistent/symbiote-unit-reconcile-dir",
            "--all",
            "--evidence",
            "confirmed stopped",
        ])
        .map_err(|err| format!("parse reconcile cmd: {err}"))?;
        let rec_err = execute_command_with(&rec_cmd, FakeProcessRunner::new(), |_| None);
        assert!(matches!(rec_err, Err(AppError::InvalidConfig { field: "state_dir", .. })));

        let help_cmd = parse_cli_args(["--help"]).map_err(|err| format!("parse help: {err}"))?;
        let help_out = execute_command_with(&help_cmd, FakeProcessRunner::new(), |_| None)
            .map_err(|err| format!("execute help: {err}"))?;
        assert!(help_out.contains("watch"));

        let missing_status_cmd =
            parse_cli_args(["status", "/nonexistent/symbiote-unit-status-dir"])
                .map_err(|err| format!("parse status: {err}"))?;
        assert!(
            execute_command_with(&missing_status_cmd, FakeProcessRunner::new(), |_| None).is_err()
        );

        // Watch command through execute_command_with_ports (Ok and Err paths)
        let wdir = ExclusiveTempDir::create_in(
            &std::env::temp_dir(),
            "symbiote-lib-watch-cmd",
            &WATCH_CMD_COUNTER,
            MAX_EXCLUSIVE_TEMP_DIR_ATTEMPTS,
        )
        .map_err(|err| format!("watch temp dir: {err}"))?;
        let scratch = wdir.path().join("scratch");
        let scratch_str = scratch.to_str().ok_or("utf8 scratch")?;
        let watch_cmd = parse_cli_args([
            "watch",
            "--scratch-dir",
            scratch_str,
            "--max-passes",
            "1",
            "--once",
            "--json",
        ])
        .map_err(|err| format!("parse watch cmd: {err}"))?;
        let mut watch_runner = FakeProcessRunner::new();
        watch_runner.push_stdout(format!("{}\n", wdir.path().join("common-git").display()));
        watch_runner.push_stdout("0123456789abcdef0123456789abcdef01234567\n");
        watch_runner.push_stdout("");
        watch_runner.push_stdout("verify ok");
        watch_runner.push_stdout("");
        watch_runner.push_stdout("");
        let clock = Arc::new(ManualClock::new());
        let temp_id = Arc::new(ManualTempIdPort::new(wdir.path(), NonZeroU32::MIN));
        let drain_wait = Arc::new(ManualDrainWait::new(Arc::clone(&clock)));
        let watch_out = execute_command_with_ports(
            &watch_cmd,
            watch_runner,
            |_| None,
            clock.as_ref(),
            temp_id.as_ref(),
            drain_wait.as_ref(),
        )
        .map_err(|err| format!("execute watch cmd: {err}"))?;
        assert!(watch_out.contains("\"format_version\": 2"));

        let mut bad_runner = FakeProcessRunner::new();
        bad_runner.push_stdout(format!("{}\n", wdir.path().join("common-git").display()));
        bad_runner.push_stdout("not-a-valid-oid");
        let watch_err = execute_command_with_ports(
            &watch_cmd,
            bad_runner,
            |_| None,
            clock.as_ref(),
            temp_id.as_ref(),
            drain_wait.as_ref(),
        );
        assert!(watch_err.is_err());
        Ok(())
    }

    #[test]
    fn execute_command_dispatches_babl_f_ok_and_err() -> Result<(), String> {
        static BABL_CMD_COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = ExclusiveTempDir::create_in(
            &std::env::temp_dir(),
            "symbiote-lib-babl-f",
            &BABL_CMD_COUNTER,
            MAX_EXCLUSIVE_TEMP_DIR_ATTEMPTS,
        )
        .map_err(|err| format!("babl temp dir: {err}"))?;
        let clock = Arc::new(ManualClock::new());
        let temp_id = Arc::new(ManualTempIdPort::new(dir.path(), NonZeroU32::MIN));
        let drain_wait = Arc::new(ManualDrainWait::new(Arc::clone(&clock)));

        let babl_log = dir.path().join("babl.jsonl");
        std::fs::write(&babl_log, "").map_err(|err| format!("write babl log: {err}"))?;
        let babl_str = babl_log.to_str().ok_or("utf8 babl log")?;
        let babl_cmd = parse_cli_args(["babl-f", "report", "--signal-log", babl_str, "--json"])
            .map_err(|err| format!("parse babl cmd: {err}"))?;
        let babl_out = execute_command_with_ports(
            &babl_cmd,
            FakeProcessRunner::new(),
            |_| None,
            clock.as_ref(),
            temp_id.as_ref(),
            drain_wait.as_ref(),
        )
        .map_err(|err| format!("execute babl cmd: {err}"))?;
        assert!(babl_out.contains("\"subcommand\": \"report\""));
        if let crate::CliCommand::BablF(ref inner) = babl_cmd {
            assert!(crate::execute_babl_f(inner).is_ok());
        }

        let missing_babl = dir.path().join("missing-babl.jsonl");
        let missing_str = missing_babl.to_str().ok_or("utf8 missing babl")?;
        let babl_missing_cmd = parse_cli_args(["babl-f", "report", "--signal-log", missing_str])
            .map_err(|err| format!("parse missing babl cmd: {err}"))?;
        let babl_err = execute_command_with_ports(
            &babl_missing_cmd,
            FakeProcessRunner::new(),
            |_| None,
            clock.as_ref(),
            temp_id.as_ref(),
            drain_wait.as_ref(),
        );
        assert!(babl_err.is_err());
        Ok(())
    }
}

mod run_cli_os_with_progress_and_interrupt {
    use core::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn babl_f_report_response_to_pre_set_interrupt() -> Result<(), String> {
        static INTERRUPT_BABL_COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = ExclusiveTempDir::create_in(
            &std::env::temp_dir(),
            "symbiote-lib-interrupt-babl-f",
            &INTERRUPT_BABL_COUNTER,
            MAX_EXCLUSIVE_TEMP_DIR_ATTEMPTS,
        )
        .map_err(|err| format!("babl interrupt temp dir: {err}"))?;
        let babl_log = dir.path().join("babl.jsonl");
        fs::write(&babl_log, "").map_err(|err| format!("write babl log: {err}"))?;
        let babl_str = babl_log.to_str().ok_or("utf8 babl log")?;
        let interrupt = AtomicBool::new(true);

        let result = symbiote::run_cli_os_with_progress_and_interrupt(
            ["babl-f", "report", "--signal-log", babl_str, "--json"],
            &interrupt,
            |_| {},
        );

        let err = match result {
            Err(err) => err,
            Ok(out) => return Err(format!("expected babl-f to stop on interrupt, got: {out}")),
        };
        assert!(matches!(
            err,
            AppError::Interrupted {
                resumability: symbiote::InterruptResumability::Clean(
                    symbiote::BudgetStopResumability::Transient,
                ),
            }
        ));
        assert_eq!(err.cli_exit_code(), symbiote::CliExitCode::Interrupted);
        Ok(())
    }

    const TEST_REVIEW_PACK_YAML: &str = r#"schema_version: 1
pack_id: signal-test-pack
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

    #[test]
    fn review_response_to_pre_set_interrupt() -> Result<(), String> {
        static INTERRUPT_REVIEW_COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = ExclusiveTempDir::create_in(
            &std::env::temp_dir(),
            "symbiote-lib-interrupt-review",
            &INTERRUPT_REVIEW_COUNTER,
            MAX_EXCLUSIVE_TEMP_DIR_ATTEMPTS,
        )
        .map_err(|err| format!("review interrupt temp dir: {err}"))?;
        let pack = dir.path().join("pack");
        let rubrics = pack.join("rubrics");
        fs::create_dir_all(&rubrics).map_err(|err| format!("rubrics dir: {err}"))?;
        fs::write(pack.join("babl-f.pack.yaml"), TEST_REVIEW_PACK_YAML)
            .map_err(|err| format!("write pack yaml: {err}"))?;
        for name in ["l1.md", "l2.md", "l3.md", "l4.md"] {
            fs::write(rubrics.join(name), "# Rubric\n")
                .map_err(|err| format!("write rubric {name}: {err}"))?;
        }
        let prefs = dir.path().join("prefs.md");
        fs::write(&prefs, "").map_err(|err| format!("write prefs: {err}"))?;
        let output_log = dir.path().join("signals.jsonl");
        let pack_str = pack.to_str().ok_or("utf8 pack path")?;
        let prefs_str = prefs.to_str().ok_or("utf8 prefs path")?;
        let log_str = output_log.to_str().ok_or("utf8 output log path")?;
        let interrupt = AtomicBool::new(true);

        let result = symbiote::run_cli_os_with_progress_and_interrupt(
            [
                "review",
                "--pack",
                pack_str,
                "--stratum",
                "L1",
                "--rev",
                "HEAD~1..HEAD",
                "--preferences",
                prefs_str,
                "--output-log",
                log_str,
                "--json",
            ],
            &interrupt,
            |_| {},
        );

        let err = match result {
            Err(err) => err,
            Ok(out) => return Err(format!("expected review to stop on interrupt, got: {out}")),
        };
        assert!(matches!(
            err,
            AppError::Interrupted {
                resumability: symbiote::InterruptResumability::Clean(
                    symbiote::BudgetStopResumability::Transient,
                ),
            }
        ));
        assert_eq!(err.cli_exit_code(), symbiote::CliExitCode::Interrupted);
        assert!(!output_log.exists(), "review must not write signal log after interrupt");
        Ok(())
    }
}
