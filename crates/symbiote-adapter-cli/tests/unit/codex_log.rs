mod capture {
    mod default {
        use symbiote_adapter_cli::{ProcessExit, ProcessOutput, worker_log::test_support::full};

        #[test]
        fn keeps_the_whole_output_of_an_ordinary_command() {
            let text = "last";
            assert_eq!(
                full(text.as_bytes(), b"err", 1),
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, text, "err"))
            );
        }
    }

    mod append {
        use symbiote_adapter_cli::worker_log::test_support::{
            check_limit, check_turn, escaped_command_tag, invalid_lines, worker,
        };
        use symbiote_adapter_cli::{
            CommandArgs, ProcessError, ProcessExit, ProcessOutput, ProcessRunner as _,
        };

        #[test]
        fn skips_an_oversized_command_with_a_long_list() {
            let event = r#"{"type":"agent_message","text":"valid"}"#;
            let command = symbiote_adapter_cli::worker_log::test_support::command_with_a_long_list(
                50_000, 4_194_304,
            );
            let (mut runner, spec) = worker(format!("{command}\n{event}").as_bytes(), b"", 8192);

            let result = runner.run(&spec);

            assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, event, "")));
        }

        #[test]
        fn accounts_for_both_streams() {
            check_limit(4096, 4900);
        }

        #[test]
        fn preserves_the_gateway_answer() {
            check_turn(3, "answer");
        }

        #[test]
        fn skips_a_large_command_after_the_answer_even_when_the_tag_comes_last() {
            let answer = r#"{"type":"agent_message","text":"last"}"#;
            let output = r#"\"agent_message\"\\🦀"#.repeat(200_000);
            let tag = escaped_command_tag();
            let stdout = format!(
                "{answer}\n{{\"item\": {{\"aggregated_output\":\"{output}\",\"type\":\"{tag}\"}},\"type\":\"item.completed\"}}"
            );
            let (mut runner, spec) = worker(stdout.as_bytes(), b"", 4093);

            let result = runner.run(&spec);

            assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")));
        }

        #[test]
        fn accepts_an_answer_exactly_at_the_line_limit() {
            let prefix = r#"{"type":"agent_message","text":""#;
            let answer = format!("{prefix}{}\"}}", "a".repeat(4_194_304 - prefix.len() - 2));
            let stdout = format!("{{\"type\":\"turn.started\"}}\n{answer}\n");
            let (mut runner, spec) = worker(stdout.as_bytes(), b"", 8192);

            let result = runner.run(&spec);

            assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")));
        }

        #[test]
        fn keeps_the_last_answer_after_a_large_command_and_noisy_stderr() {
            let answer = r#"{"type":"agent_message","text":"done 🦀"}"#;
            let stdout = format!(
                "{{\"type\":\"item.completed\",\"item\":{{\"type\":\"command_execution\",\"aggregated_output\":\"{}\"}}}}\n{answer}\r\n{{\"type\":\"turn.completed\"}}",
                "x".repeat(5_000_000)
            );
            let (mut runner, spec) = worker(stdout.as_bytes(), &vec![0xff; 5_000_000], 8191);

            let result = runner.run(&spec);

            assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")));
        }

        #[test]
        fn rejects_unbounded_plain_text_and_unrecognizable_large_lines() {
            for (line, error) in invalid_lines(1) {
                let (mut runner, spec) = worker(&line, b"", 8192);

                let result = runner.run(&spec);

                assert_eq!(result, Err(ProcessError::IoFailed(error.to_owned())));
            }
        }

        #[test]
        fn preserves_full_capture_limits_for_other_commands() {
            let (mut runner, mut spec) = worker(&vec![b'a'; 4_194_305], b"", 8192);
            spec.args = CommandArgs::from_array(["diff".to_owned()]).expect("valid arg");

            let result = runner.run(&spec);

            assert_eq!(
                result,
                Err(ProcessError::IoFailed(
                    "process output stream exceeded 4194304 byte limit".to_owned(),
                ))
            );
        }

        #[test]
        fn rejects_an_oversized_answer_instead_of_returning_a_stale_one() {
            let old = r#"{"type":"agent_message","text":"old"}"#;
            let padding = "a".repeat(4_194_304);
            for line in [
                format!(r#"{{"type":"agent_message","text":"{padding}"}}"#),
                format!(r#"{{"type":"turn.failed","error":{{"message":"{padding}"}}}}"#),
                format!(
                    r#"{{"item":{{"type":"command_execution","text":"{padding}"}},"type":"error"}}"#
                ),
                format!(
                    r#"{{"type":"item.completed","item":{{"text":"{padding}","type":"agent_message"}}}}"#
                ),
                format!(
                    r#"{{"type":"item.completed","item":{{"type":"command_execution","aggregated_output":"{padding}"#
                ),
            ] {
                let stdout = format!("{old}\n{line}");
                let (mut runner, spec) = worker(stdout.as_bytes(), b"", 8192);

                let result = runner.run(&spec);

                assert_eq!(
                    result,
                    Err(ProcessError::IoFailed(
                        "Codex worker stdout line exceeded 4194304 byte limit".to_owned(),
                    ))
                );
            }
        }

        #[test]
        fn preserves_turn_failures_and_retry_state_across_chunk_boundaries() {
            let answer = r#"{"type":"agent_message","text":"fresh"}"#;
            let error = r#"{"type":"error","message":"retry"}"#;
            let failed = r#"{"type":"turn.failed","error":{"message":"failed"}}"#;
            let started = r#"{"type":"turn.started"}"#;
            let completed = r#"{"type":"turn.completed"}"#;
            for (log, expected) in [
                (format!("{answer}\n{error}\n{completed}"), answer),
                (format!("{error}\n{answer}"), error),
                (format!("{answer}\n{started}"), started),
                (format!("{failed}\n{answer}\n{completed}"), failed),
                (format!("{answer}\n{{broken\n{answer}"), "{broken"),
                (format!("\r\n{answer}\n\n{answer}\n"), answer),
                (format!("{answer}\n[]\n{answer}"), "{"),
                ("plain\nanswer".to_owned(), "plain\nanswer"),
                (String::new(), ""),
            ] {
                let (mut runner, spec) = worker(log.as_bytes(), b"progress", 1);

                let result = runner.run(&spec);

                assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, expected, "")));
            }
        }
    }

    mod end_of_output {
        use symbiote_adapter_cli::{
            ProcessError, ProcessExit, ProcessOutput, ProcessRunner as _,
            worker_log::test_support::worker,
        };

        #[test]
        fn checks_the_unterminated_line_at_eof() {
            let width = 4096;
            let answer = r#"{"type":"agent_message","text":"last"}"#;
            let log = format!("{{\"type\":\"turn.started\"}}\n{answer}");
            let (mut runner, spec) = worker(log.as_bytes(), b"noise", width);
            assert_eq!(runner.run(&spec), Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")));
            let mut unterminated = vec![b'x'; 4_194_305];
            unterminated[0] = b'"';
            let (mut runner, spec) = worker(&unterminated, b"", width);
            assert_eq!(
                runner.run(&spec),
                Err(ProcessError::IoFailed(
                    "Codex worker stdout line exceeded 4194304 byte limit".to_owned()
                ))
            );
        }
    }

    mod len {
        use symbiote_adapter_cli::worker_log::test_support::progress;

        #[test]
        fn counts_skipped_commands_and_stderr() {
            let n = 100;
            let log = "{\"type\":\"turn.started\"}\n".repeat(n);
            for codex in [true, false] {
                assert_eq!(progress(log.as_bytes(), b"trace", codex), (log.len() + 5) as u64);
            }
        }
    }

    mod into_bytes {
        use symbiote_adapter_cli::{
            ProcessExit, ProcessOutput, ProcessRunner as _,
            worker_log::test_support::{full, worker},
        };

        #[test]
        fn keeps_both_pipes_only_for_full_capture() {
            let text = "résultat".to_owned();
            let (mut runner, spec) = worker(text.as_bytes(), b"noise", 1);
            assert_eq!(runner.run(&spec), Ok(ProcessOutput::new(ProcessExit::SUCCESS, &text, "")));
            assert_eq!(
                full(text.as_bytes(), b"noise", 1),
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, &text, "noise"))
            );
        }
    }
}

mod line {
    mod default {
        use symbiote_adapter_cli::{
            ProcessExit, ProcessOutput, ProcessRunner as _, worker_log::test_support::worker,
        };

        #[test]
        fn starts_each_line_with_an_empty_buffer() {
            let width = 3;
            let direct = r#"{"outcome":1,"context_delta":[]}"#;
            let log = format!("\r\n {direct}\r\n");
            let (mut runner, spec) = worker(log.as_bytes(), b"", width);
            assert_eq!(
                runner.run(&spec),
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, format!(" {direct}"), ""))
            );
        }
    }
}

mod limit_summary {
    use symbiote_adapter_cli::{ProcessError, worker_log::test_support::failure};

    #[test]
    fn reports_only_exact_limit_messages() {
        let extra = " SECRET";
        for limit in [
            "process output stream exceeded 4194304 byte limit",
            "Codex worker stdout line exceeded 4194304 byte limit",
            "Codex worker log exceeded 41943040 byte limit (stdout and stderr)",
        ] {
            assert_eq!(failure(ProcessError::IoFailed(limit.to_owned())).summary(), limit);
            assert_eq!(
                failure(ProcessError::IoFailed(format!("{limit}{extra}"))).summary(),
                "failed to poll local CLI subprocess"
            );
        }
    }
}
