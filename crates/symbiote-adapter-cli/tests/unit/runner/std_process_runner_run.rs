use super::*;

mod run {
    use super::*;

    #[test]
    fn releases_a_full_queue_when_starting_the_worker_fails() {
        symbiote_adapter_cli::worker_log::test_support::check_failed_start("last");
    }

    #[cfg(unix)]
    #[test]
    fn returns_the_last_unterminated_line_while_a_descendant_holds_the_pipe() {
        let answer = r#"{"type":"agent_message","text":"last"}"#;
        let log = format!("{{\"type\":\"turn.started\"}}\n{answer}");
        let (mut runner, spec, pipe) =
            symbiote_adapter_cli::worker_log::test_support::held_open(&log);

        let result = runner.run(&spec);

        assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")));
        assert!(!pipe.send_bytes(b"late".to_vec()));
    }

    #[test]
    fn drains_a_full_queue_before_accepting_the_leaders_final_unterminated_line() {
        let answer = r#"{"type":"agent_message","text":"last"}"#;
        let (mut runner, spec, reader) =
            symbiote_adapter_cli::worker_log::test_support::full_queue(answer);

        let result = runner.run(&spec);

        assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")));
        assert_eq!(
            reader.recv_timeout(Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn pipes_stdin_captures_stdout_stderr_working_dir_and_spawn_errors() {
        let mut runner = StdProcessRunner::new();

        let checked = sample_spec("/bin/sh", &["-c", "cat"], "hello-symbiote")
            .zip(sample_spec("/bin/sh", &["-c", "printf ok"], ""))
            .zip(sample_spec("/bin/sh", &["-c", "printf boom >&2; exit 7"], ""))
            .zip(sample_spec("symbiote-nonexistent-binary-999999", &[], ""))
            .zip(
                ProgramName::from_str("/bin/sh")
                    .ok()
                    .zip(CommandArgs::try_new(vec!["-c".to_owned(), "pwd".to_owned()]).ok())
                    .zip(
                        WorkingDir::try_new(std::env::temp_dir().to_string_lossy().into_owned())
                            .ok(),
                    ),
            )
            .map(
                |(
                    (((echo_spec, empty_stdin_spec), fail_spec), missing_spec),
                    ((sh, pwd_args), dir),
                )| {
                    assert_eq!(
                        runner.run(&echo_spec),
                        Ok(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "hello-symbiote".to_owned(),
                            String::new()
                        )
                        .with_stdin_delivery(StdinDeliveryState::Delivered))
                    );
                    assert_eq!(
                        runner.run(&empty_stdin_spec),
                        Ok(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "ok".to_owned(),
                            String::new()
                        ))
                    );

                    let dir_spec = CommandSpec {
                        program: sh,
                        args: pwd_args,
                        stdin: CommandStdin::empty(),
                        working_dir: Some(dir),
                    };
                    assert!(
                        runner
                            .run(&dir_spec)
                            .is_ok_and(|out| { out.exit.is_success() && !out.stdout.is_empty() })
                    );

                    assert_eq!(
                        runner.run(&fail_spec),
                        Ok(ProcessOutput::new(
                            ProcessExit::Exited(ExitCode::const_new::<7>()),
                            String::new(),
                            "boom".to_owned()
                        ))
                    );

                    assert!(matches!(
                        runner.run(&missing_spec),
                        Err(ProcessError::SpawnFailed { ref program, .. })
                            if program == "symbiote-nonexistent-binary-999999"
                    ));
                },
            );
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_exact_output_limit_and_broken_pipe_stdin_parity_with_spawn() {
        let mut runner = StdProcessRunner::new();
        let big_stdin = "x".repeat(98_304);
        let setup = sample_spec(
            "/bin/sh",
            &["-c", "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null; printf ok"],
            &big_stdin,
        )
        .zip(sample_spec(
            "/bin/sh",
            &[
                "-c",
                "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null; printf x >&2",
            ],
            &big_stdin,
        ))
        .zip(sample_spec(
            "/bin/sh",
            &["-c", "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 2>/dev/null; printf x"],
            &big_stdin,
        ))
        .zip(sample_spec("/bin/sh", &["-c", "exec 0<&-; printf ok"], &big_stdin));

        let checked = setup.map(|(((exact_spec, stderr_over), stdout_over), closed_stdin)| {
            let sync_exact = runner.run(&exact_spec);
            assert!(sync_exact.as_ref().is_ok_and(|o| {
                o.exit.is_success()
                    && o.stdout == "ok"
                    && o.stderr.len() == MAX_PROCESS_OUTPUT_BYTES
            }));
            let conc_exact = runner
                .spawn(&exact_spec)
                .and_then(|mut h| poll_until_done(&mut h, Duration::from_secs(10)));
            assert_eq!(conc_exact, sync_exact);

            for over_spec in [&stderr_over, &stdout_over] {
                let sync_over = runner.run(over_spec);
                assert!(matches!(
                    sync_over,
                    Err(ProcessError::IoFailed(ref detail))
                        if detail.contains("byte limit")
                ));
                let conc_over = runner
                    .spawn(over_spec)
                    .and_then(|mut h| poll_until_done(&mut h, Duration::from_secs(10)));
                assert!(matches!(
                    conc_over,
                    Err(ProcessError::IoFailed(ref detail))
                        if detail.contains("byte limit")
                ));
            }

            let sync_broken = runner.run(&closed_stdin);
            assert_eq!(
                sync_broken,
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())
                    .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly))
            );
            let conc_broken = runner
                .spawn(&closed_stdin)
                .and_then(|mut h| poll_until_done(&mut h, Duration::from_secs(10)));
            assert_eq!(conc_broken, sync_broken);

            // Non-zero exit with BrokenPipe preserves the child's exit code
            // rather than masking it as a BrokenPipe stream failure.
            if let Some(nonzero_broken) =
                sample_spec("/bin/sh", &["-c", "exec 0<&-; exit 7"], &big_stdin)
            {
                let out = runner.run(&nonzero_broken);
                assert_eq!(
                    out,
                    Ok(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::const_new::<7>()),
                        String::new(),
                        String::new()
                    )
                    .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly))
                );
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn clears_parent_secrets_and_forwards_safe_allowlist_in_child_process() {
        use std::ffi::{OsStr, OsString};
        use std::process::Command;

        if std::env::var_os("SYMBIOTE_TEST_ENV_CHILD").is_some() {
            assert!(std::env::var_os("OPENAI_API_KEY").is_some());
            assert!(std::env::var_os("OPENRESPONSES_API_KEY").is_some());

            let mut runner = StdProcessRunner::new();
            let checked = sample_spec("sh", &["-c", "printenv"], "").map(|spec| {
                let out = runner.run(&spec);
                assert!(out.as_ref().is_ok_and(|o| {
                    o.exit.is_success()
                        && o.stdout.contains("PATH=")
                        && o.stdout.contains("HOME=")
                        && !o.stdout.contains("OPENAI_API_KEY")
                        && !o.stdout.contains("OPENRESPONSES_API_KEY")
                        && !o.stdout.contains("ANTHROPIC_API_KEY")
                        && !o.stdout.contains("GEMINI_API_KEY")
                        && !o.stdout.contains("GITHUB_TOKEN")
                        && !o.stdout.contains("AWS_SECRET_ACCESS_KEY")
                        && !o.stdout.contains("sk-parent-secret")
                        && !o.stdout.contains("sk-openresponses-secret")
                        && !o.stdout.contains("SYMBIOTE_TEST_ENV_CHILD")
                }));
            });
            assert_eq!(checked, Some(()));
            return;
        }

        // Re-exec this test in a child process whose OS environment carries
        // provider secrets, proving StdProcessRunner clears them end-to-end.
        let exe = std::env::current_exe();
        assert!(exe.is_ok());
        if let Ok(exe_path) = exe {
            let status = Command::new(exe_path)
                .args([
                    "--exact",
                    "runner::tests::std_process_runner::process_runner::run::clears_parent_secrets_and_forwards_safe_allowlist_in_child_process",
                ])
                .env("SYMBIOTE_TEST_ENV_CHILD", "1")
                .env("OPENAI_API_KEY", "sk-parent-secret")
                .env("OPENRESPONSES_API_KEY", "sk-openresponses-secret")
                .env("ANTHROPIC_API_KEY", "sk-anthropic-secret")
                .env("GEMINI_API_KEY", "sk-gemini-secret")
                .env("GITHUB_TOKEN", "ghp-secret")
                .env("AWS_SECRET_ACCESS_KEY", "aws-secret")
                .status();
            assert!(status.is_ok_and(|s| s.success()));
        }

        // Also exercise build_std_command_with_env across every allowlist prefix
        // and a non-UTF-8 Unix key.
        let minimal_policy = ChildEnvPolicy::minimal();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            assert!(!super::super::super::super::is_allowed_child_env_key(
                OsStr::from_bytes(b"\xff"),
                &minimal_policy,
            ));
        }

        let real_path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
        let synthetic_env: Vec<(OsString, OsString)> = vec![
            (OsString::from("PATH"), real_path),
            (OsString::from("HOME"), OsString::from("/tmp/symbiote-test-home")),
            (OsString::from("LC_ALL"), OsString::from("C")),
            (OsString::from("XDG_CONFIG_HOME"), OsString::from("/tmp/symbiote-xdg")),
            (OsString::from("CARGO_HOME"), OsString::from("/tmp/symbiote-cargo")),
            (OsString::from("RUSTUP_HOME"), OsString::from("/tmp/symbiote-rustup")),
            (OsString::from("OPENAI_API_KEY"), OsString::from("sk-must-not-leak")),
            (OsString::from("OPENRESPONSES_API_KEY"), OsString::from("sk-or-must-not-leak")),
        ];
        let checked = sample_spec("/bin/sh", &["-c", "printenv"], "").map(|spec| {
            let mut cmd = super::super::super::super::build_std_command_with_env(
                &spec,
                &minimal_policy,
                synthetic_env,
            );
            let out = cmd.output();
            assert!(out.as_ref().is_ok_and(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                o.status.success()
                    && text.contains("PATH=")
                    && text.contains("HOME=/tmp/symbiote-test-home")
                    && text.contains("LC_ALL=C")
                    && text.contains("XDG_CONFIG_HOME=/tmp/symbiote-xdg")
                    && text.contains("CARGO_HOME=/tmp/symbiote-cargo")
                    && text.contains("RUSTUP_HOME=/tmp/symbiote-rustup")
                    && !text.contains("OPENAI_API_KEY")
                    && !text.contains("OPENRESPONSES_API_KEY")
                    && !text.contains("sk-must-not-leak")
            }));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn strips_unlisted_lc_and_xdg_keys_while_forwarding_explicit_safe_list() {
        use std::ffi::OsString;

        let minimal_policy = ChildEnvPolicy::minimal();
        let real_path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
        let synthetic_env: Vec<(OsString, OsString)> = vec![
            (OsString::from("PATH"), real_path),
            (OsString::from("LC_ALL"), OsString::from("C")),
            (OsString::from("LC_CTYPE"), OsString::from("UTF-8")),
            (OsString::from("LC_MESSAGES"), OsString::from("C")),
            (OsString::from("XDG_CONFIG_HOME"), OsString::from("/tmp/symbiote-cfg")),
            (OsString::from("XDG_CACHE_HOME"), OsString::from("/tmp/symbiote-cache")),
            (OsString::from("XDG_DATA_HOME"), OsString::from("/tmp/symbiote-data")),
            (OsString::from("XDG_STATE_HOME"), OsString::from("/tmp/symbiote-state")),
            (OsString::from("XDG_RUNTIME_DIR"), OsString::from("/tmp/symbiote-rt")),
            (OsString::from("LC_API_KEY"), OsString::from("sk-lc-must-not-leak")),
            (OsString::from("XDG_TOKEN"), OsString::from("sk-xdg-must-not-leak")),
        ];
        let checked = sample_spec("/bin/sh", &["-c", "printenv"], "").map(|spec| {
            let mut cmd = super::super::super::super::build_std_command_with_env(
                &spec,
                &minimal_policy,
                synthetic_env,
            );
            let out = cmd.output();
            assert!(out.as_ref().is_ok_and(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                o.status.success()
                    && text.contains("LC_ALL=C")
                    && text.contains("LC_CTYPE=UTF-8")
                    && text.contains("LC_MESSAGES=C")
                    && text.contains("XDG_CONFIG_HOME=/tmp/symbiote-cfg")
                    && text.contains("XDG_CACHE_HOME=/tmp/symbiote-cache")
                    && text.contains("XDG_DATA_HOME=/tmp/symbiote-data")
                    && text.contains("XDG_STATE_HOME=/tmp/symbiote-state")
                    && text.contains("XDG_RUNTIME_DIR=/tmp/symbiote-rt")
                    && !text.contains("LC_API_KEY")
                    && !text.contains("XDG_TOKEN")
                    && !text.contains("sk-lc-must-not-leak")
                    && !text.contains("sk-xdg-must-not-leak")
            }));
        });
        assert_eq!(checked, Some(()));
    }
}

mod run_with_env_policy {
    use super::*;

    #[test]
    fn forwards_scoped_proxy_ca_and_declared_secrets_without_leaking_values() {
        use std::ffi::OsString;

        const PROXY_CRED_CANARY: &str = "http://svc:PXY_CANARY_9821@proxy.local:8080";
        const OPENAI_CANARY: &str = "sk-openai-canary-4411";
        const GEMINI_CANARY: &str = "gm-gemini-canary-7733";
        const UNDECLARED_CANARY: &str = "aws-undeclared-canary-5509";

        let real_path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
        let parent_env: Vec<(OsString, OsString)> = vec![
            (OsString::from("PATH"), real_path),
            (OsString::from("HTTPS_PROXY"), OsString::from(PROXY_CRED_CANARY)),
            (OsString::from("https_proxy"), OsString::from(PROXY_CRED_CANARY)),
            (OsString::from("NO_PROXY"), OsString::from("localhost,127.0.0.1")),
            (OsString::from("SSL_CERT_FILE"), OsString::from("/etc/ssl/corp.pem")),
            (OsString::from("CURL_CA_BUNDLE"), OsString::from("/etc/ssl/curl.pem")),
            (OsString::from("CODEX_HOME"), OsString::from("/tmp/codex-home")),
            (OsString::from("NODE_EXTRA_CA_CERTS"), OsString::from("/tmp/node-ca.pem")),
            (OsString::from("OPENAI_API_KEY"), OsString::from(OPENAI_CANARY)),
            (OsString::from("GEMINI_API_KEY"), OsString::from(GEMINI_CANARY)),
            (OsString::from("AWS_SECRET_ACCESS_KEY"), OsString::from(UNDECLARED_CANARY)),
        ];

        let checked = sample_spec("/bin/sh", &["-c", "printenv"], "")
            .zip(OperationalEnvVarName::try_new("NODE_EXTRA_CA_CERTS").ok())
            .zip(SecretEnvVarName::try_new("OPENAI_API_KEY").ok())
            .map(|((spec, node_ca), openai_key)| {
                let proxy_ca = ChildEnvPolicy::network_proxy_and_ca();
                let out_proxy = super::super::super::super::build_std_command_with_env(
                    &spec,
                    &proxy_ca,
                    parent_env.clone(),
                )
                .output();
                assert!(out_proxy.as_ref().is_ok_and(|o| {
                    let text = String::from_utf8_lossy(&o.stdout);
                    o.status.success()
                        && text.contains(&format!("HTTPS_PROXY={PROXY_CRED_CANARY}"))
                        && text.contains(&format!("https_proxy={PROXY_CRED_CANARY}"))
                        && text.contains("NO_PROXY=localhost,127.0.0.1")
                        && text.contains("SSL_CERT_FILE=/etc/ssl/corp.pem")
                        && text.contains("CURL_CA_BUNDLE=/etc/ssl/curl.pem")
                        && !text.contains("CODEX_HOME")
                        && !text.contains("OPENAI_API_KEY")
                        && !text.contains("GEMINI_API_KEY")
                        && !text.contains("AWS_SECRET_ACCESS_KEY")
                        && !text.contains(OPENAI_CANARY)
                        && !text.contains(GEMINI_CANARY)
                        && !text.contains(UNDECLARED_CANARY)
                }));

                let provider_a = ChildEnvPolicy::codex_operational()
                    .try_with_operational_var(node_ca)
                    .and_then(|p| p.try_with_secret_var(openai_key));
                assert!(provider_a.is_ok());
                let out_a = provider_a.as_ref().ok().and_then(|policy| {
                    // Debug/Display/CommandSpec must never contain parent secret or proxy values
                    let dbg_policy = format!("{policy:?}");
                    let dbg_spec = format!("{spec:?}");
                    assert!(!dbg_policy.contains(OPENAI_CANARY));
                    assert!(!dbg_policy.contains(PROXY_CRED_CANARY));
                    assert!(!dbg_spec.contains(OPENAI_CANARY));
                    assert!(!dbg_spec.contains(PROXY_CRED_CANARY));

                    super::super::super::super::build_std_command_with_env(
                        &spec,
                        policy,
                        parent_env.clone(),
                    )
                    .output()
                    .ok()
                });
                assert!(out_a.as_ref().is_some_and(|o| {
                    let text = String::from_utf8_lossy(&o.stdout);
                    o.status.success()
                        && text.contains("CODEX_HOME=/tmp/codex-home")
                        && text.contains("NODE_EXTRA_CA_CERTS=/tmp/node-ca.pem")
                        && text.contains(&format!("OPENAI_API_KEY={OPENAI_CANARY}"))
                        && !text.contains("GEMINI_API_KEY")
                        && !text.contains(GEMINI_CANARY)
                        && !text.contains(UNDECLARED_CANARY)
                }));

                let mut runner = StdProcessRunner::new();
                let direct = runner.run_with_env_policy(
                    &spec,
                    &proxy_ca,
                    Some(CliTimeoutSecs::const_new::<5>()),
                    None,
                    None,
                );
                assert!(direct.as_ref().is_ok_and(|opt| {
                    opt.as_ref().is_some_and(|o| o.exit.is_success() && o.stdout.contains("PATH="))
                }));
                assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
            });
        assert_eq!(checked, Some(()));
    }
}

mod max_timeout {
    use super::*;

    #[test]
    fn returns_configured_runner_timeout() {
        let runner = StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<12>());
        assert_eq!(ProcessRunner::max_timeout(&runner), Some(CliTimeoutSecs::const_new::<12>()));
    }
}

mod run_with_timeout {
    use super::*;

    #[test]
    fn runs_command_under_explicit_timeout() {
        let mut runner = StdProcessRunner::new();
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            let out = runner.run_with_timeout(&spec, CliTimeoutSecs::const_new::<5>());
            assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
        });
        assert_eq!(checked, Some(()));
    }
}

mod run_with_budget {
    use super::*;

    #[test]
    fn fails_closed_on_zero_budget_and_succeeds_within_budget() {
        let mut runner = StdProcessRunner::new();
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            assert!(matches!(
                runner.run_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 0),
                Err(ProcessError::TimedOut { .. })
            ));
            let out = runner.run_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 5_000);
            assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
        });
        assert_eq!(checked, Some(()));
    }
}

mod run_cancellable {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn skips_spawn_when_already_cancelled() {
        let mut runner = StdProcessRunner::new();
        let cancelled = AtomicBool::new(true);
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            assert_eq!(runner.run_cancellable(&spec, &cancelled), Ok(None));
        });
        assert_eq!(checked, Some(()));
    }
}

mod run_cancellable_with_timeout {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn runs_command_when_not_cancelled() {
        let mut runner = StdProcessRunner::new();
        let cancelled = AtomicBool::new(false);
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            let out = runner.run_cancellable_with_timeout(
                &spec,
                CliTimeoutSecs::const_new::<5>(),
                &cancelled,
            );
            assert!(out.as_ref().is_ok_and(|opt| opt.as_ref().is_some_and(|o| o.stdout == "ok")));
        });
        assert_eq!(checked, Some(()));
    }
}

mod run_cancellable_with_budget {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn skips_spawn_when_cancelled_and_enforces_zero_budget() {
        let mut runner = StdProcessRunner::new();
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            assert_eq!(
                runner.run_cancellable_with_budget(
                    &spec,
                    CliTimeoutSecs::const_new::<5>(),
                    5_000,
                    &AtomicBool::new(true),
                ),
                Ok(None)
            );
            assert!(matches!(
                runner.run_cancellable_with_budget(
                    &spec,
                    CliTimeoutSecs::const_new::<5>(),
                    0,
                    &AtomicBool::new(false),
                ),
                Err(ProcessError::TimedOut { .. })
            ));
        });
        assert_eq!(checked, Some(()));
    }
}

mod run_with_stop_handle {
    use super::*;

    #[test]
    fn runs_command_and_returns_output_on_success() {
        let mut runner = StdProcessRunner::new();
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            let out = runner.run_with_stop_handle(
                &spec,
                Some(CliTimeoutSecs::const_new::<5>()),
                Some(5_000),
                None,
            );
            assert!(out.as_ref().is_ok_and(|opt| opt.as_ref().is_some_and(|o| o.stdout == "ok")));
        });
        assert_eq!(checked, Some(()));
    }
}
