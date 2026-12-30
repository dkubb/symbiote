mod child_output_stream {
    mod from_reader {
        #[cfg(unix)]
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(3))]
            #[test]
            fn drains_a_system_pipe_after_exit(text in "[a-z]{1,64}") {
                use symbiote_adapter_cli::worker_log::test_support::{Pipes, with_pipes};
                let (mut runner, spec) = with_pipes(Pipes::after_exit(text.as_bytes()));
                assert_eq!(
                    runner.run(&spec),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, text, ""))
                );
            }
        }

        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ProcessExit, ProcessOutput, ProcessRunner as _, worker_log::test_support::full_queue,
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]
            #[test]
            fn drains_the_last_read_before_eof(text in "[a-z]{1,64}") {
                let answer = format!(r#"{{"type":"agent_message","text":"{text}"}}"#);
                let (mut runner, spec, reader) = full_queue(&answer);
                assert_eq!(
                    runner.run(&spec),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, ""))
                );
                assert_eq!(
                    reader.recv_timeout(std::time::Duration::from_secs(5)),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                );
            }
        }
    }
}

mod output_stream_slot {
    mod ready_ok {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ChildOutputStream, ProcessError, ProcessExit, ProcessOutput, ProcessRunner as _,
            worker_log::test_support::{Pipes, with_pipes},
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(3))]
            #[test]
            fn keeps_complete_outputs_within_the_bound(extra in 1usize..256) {
                let run = |n| {
                    let (mut runner, spec) = with_pipes(Pipes {
                        stdout: Some(ChildOutputStream::ready(vec![b'x'; n])),
                        ..Pipes::default()
                    });
                    runner.run(&spec)
                };
                assert_eq!(
                    run(4_194_304),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, "x".repeat(4_194_304), ""))
                );
                assert_eq!(
                    run(4_194_304 + extra),
                    Err(ProcessError::IoFailed(
                        "process output stream exceeded 4194304 byte limit".to_owned()
                    ))
                );
            }
        }
    }

    mod ready_err {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ChildOutputStream, ProcessError, ProcessRunner as _,
            worker_log::test_support::{Pipes, with_pipes},
        };

        proptest! {
            #[test]
            fn returns_the_reader_error(detail in "[a-z]{1,30}") {
                let (mut runner, spec) = with_pipes(Pipes {
                    stdout: Some(ChildOutputStream::ready_error(detail.clone())),
                    ..Pipes::default()
                });
                assert_eq!(runner.run(&spec), Err(ProcessError::IoFailed(detail)));
            }
        }
    }

    mod observed_bytes {
        use proptest::prelude::*;
        use symbiote_adapter_cli::worker_log::test_support::progress;

        proptest! {
            #[test]
            fn counts_discarded_stderr_while_waiting_for_eof(size in 1usize..8192) {
                assert_eq!(progress(b"partial", &vec![0xff; size], true), 7 + size as u64);
            }
        }
    }

    mod poll {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ChildOutputStream, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner as _,
            SpawnedProcess as _,
            worker_log::test_support::{Pipes, with_pipes},
        };

        proptest! {
            #[test]
            fn waits_for_the_remaining_bytes_or_reports_a_closed_reader(answer in "[a-z]{1,64}") {
                let (tx, stdout) = ChildOutputStream::paired();
                let (mut runner, spec) =
                    with_pipes(Pipes { stdout: Some(stdout), ..Pipes::default() });
                let mut process = runner.spawn(&spec).expect("scripted process");
                assert_eq!(process.try_wait(), Ok(None));
                assert!(tx.send_bytes(answer.as_bytes().to_vec()));
                tx.finish();
                assert_eq!(
                    process.try_wait(),
                    Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")))
                );
                let (tx, stdout) = ChildOutputStream::paired();
                let (mut runner, spec) =
                    with_pipes(Pipes { stdout: Some(stdout), ..Pipes::default() });
                let mut process = runner.spawn(&spec).expect("scripted process");
                drop(tx);
                assert_eq!(
                    process.try_wait(),
                    Err(ProcessError::IoFailed("stdout stream thread disconnected".to_owned()))
                );
            }
        }
    }
}

mod stream_slots {
    mod select_capture {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            CliExecutionMode, CliProviderConfig, ProcessExit, ProcessOutput, ProcessRunner as _,
            PromptText, build_command_spec,
            worker_log::test_support::{Pipes, full, with_pipes, worker},
        };

        proptest! {
            #[test]
            fn recognizes_both_codex_modes_and_keeps_other_commands_intact(width in 1usize..32) {
                let answer = r#"{"type":"agent_message","text":"final"}"#;
                let log = format!("{answer}\n{{\"type\":\"turn.completed\"}}");
                for mode in [CliExecutionMode::ReadOnly, CliExecutionMode::WorkspaceWrite] {
                    let (mut runner, _) = worker(log.as_bytes(), b"noise", width);
                    let mut config = CliProviderConfig::codex();
                    config.execution_mode = mode;
                    let spec = build_command_spec(
                        &config,
                        &PromptText::try_new("hello".to_owned()).expect("short prompt"),
                    )
                    .expect("valid command spec");
                    assert_eq!(
                        runner.run(&spec),
                        Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, ""))
                    );
                }
                assert_eq!(
                    full(log.as_bytes(), b"noise", width),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, log, "noise"))
                );
                let (mut runner, spec) = with_pipes(Pipes::default());
                assert_eq!(runner.run(&spec), Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", "")));
            }
        }
    }

    mod poll_all {
        use proptest::prelude::*;
        use symbiote_adapter_cli::worker_log::test_support::check_streams;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(6))]
            #[test]
            fn resolves_stdin_and_both_output_streams(detail in "[a-z]{1,30}") {
                check_streams(&detail);
            }
        }
    }
}

mod output_limit_exceeded_detail {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        ProcessError,
        worker_log::test_support::{full, run_with_noise},
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]
        #[test]
        fn names_the_limit_for_the_kind_of_stream(extra in 1usize..256) {
            assert_eq!(
                full(&vec![b'.'; 4_194_304 + extra], b"", 8192),
                Err(ProcessError::IoFailed(
                    "process output stream exceeded 4194304 byte limit".to_owned()
                ))
            );
            assert_eq!(
                run_with_noise(b"", 41_943_040 + extra, 8192),
                Err(ProcessError::IoFailed(
                    "Codex worker log exceeded 41943040 byte limit (stdout and stderr)".to_owned()
                ))
            );
        }
    }
}
