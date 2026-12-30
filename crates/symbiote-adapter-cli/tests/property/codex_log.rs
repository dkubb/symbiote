mod capture {
    mod default {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{ProcessExit, ProcessOutput, worker_log::test_support::full};

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(3))]
            #[test]
            fn keeps_the_whole_output_of_an_ordinary_command(text in "[a-z]{1,64}") {
                assert_eq!(
                    full(text.as_bytes(), b"err", 1),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, text, "err"))
                );
            }
        }
    }

    mod append {
        use proptest::prelude::*;
        use symbiote_adapter_cli::worker_log::test_support::{
            check_limit, check_turn, command_with_a_long_list, escaped_command_tag, invalid_lines,
            worker,
        };
        use symbiote_adapter_cli::{
            CliGatewayError, CliProviderKind, CommandArgs, ProcessError, ProcessExit,
            ProcessOutput, ProcessRunner as _, extract_cli_assistant_text,
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(2))]
            #[test]
            fn accounts_for_both_streams(width in 2048usize..8192, count in 4500usize..6000) {
                check_limit(width, count);
            }
            #[test]
            fn preserves_the_gateway_answer(width in 1usize..80, text in "[a-z🦀]{1,32}") {
                check_turn(width, &text);
            }
        }
        proptest! {
            #[test]
            fn preserves_plain_answers_and_the_first_terminal_error(
                width in 1usize..80,
                text in "[a-z🦀]{1,64}",
            ) {
                let answer = format!(r#"{{"type":"agent_message","text":"{text}"}}"#);
                let failure = r#"{"type":"turn.failed"}"#;
                let plain = format!("{text}\n{text}");
                for (log, expected) in [
                    (format!("{answer}\n{failure}\n{answer}"), failure),
                    (format!("{answer}\n{{broken\n{answer}"), "{broken"),
                    (format!("{answer}\n[]\n{answer}"), "{"),
                    (plain.clone(), plain.as_str()),
                    ("\r\n \n".to_owned(), ""),
                ] {
                    let (mut runner, spec) = worker(log.as_bytes(), b"", width);

                    let result = runner.run(&spec);

                    prop_assert_eq!(
                        result,
                        Ok(ProcessOutput::new(ProcessExit::SUCCESS, expected, ""))
                    );
                }
            }

            #[test]
            fn returns_the_decisive_event_for_any_read_width(
                width in 1usize..256,
                text in "[a-zA-Z🦀]{1,60}",
                retry in any::<bool>(),
                complete in any::<bool>(),
                reset in any::<bool>(),
            ) {
                let message = format!(
                    r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{text}"}}}}"#
                );
                let error = r#"{"type":"error","message":"retry"}"#;
                let started = r#"{"type":"turn.started"}"#;
                let mut log =
                    format!("\r\n{{\"type\":\"agent_message\",\"text\":\"old\"}}\n{message}\r\n");
                if retry {
                    log.push_str(error);
                }
                log.push('\n');
                if reset {
                    log.push_str(started);
                }
                if complete {
                    log.push_str("\n{\"type\":\"turn.completed\"}");
                }
                let expected = if retry && !complete {
                    error
                } else if reset {
                    started
                } else {
                    &message
                };
                let (mut runner, spec) = worker(log.as_bytes(), b"noise", width);

                let result = runner.run(&spec);

                prop_assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, expected, "")));
            }
        }
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]
            #[test]
            fn rejects_unbounded_plain_text_and_unrecognizable_large_lines(
                width in 1024usize..8192,
                extra in 1usize..4096,
            ) {
                for (line, error) in invalid_lines(extra) {
                    let (mut runner, spec) = worker(&line, b"", width);

                    let result = runner.run(&spec);

                    prop_assert_eq!(result, Err(ProcessError::IoFailed(error.to_owned())));
                }
            }

            #[test]
            fn preserves_full_capture_limits_for_other_commands(
                width in 1024usize..8192,
                extra in 1usize..4096,
            ) {
                let (mut runner, mut spec) = worker(b"", &vec![b'a'; 4_194_304 + extra], width);
                spec.args = CommandArgs::from_array(["diff".to_owned()]).expect("valid arg");

                let result = runner.run(&spec);

                prop_assert_eq!(
                    result,
                    Err(ProcessError::IoFailed(
                        "process output stream exceeded 4194304 byte limit".to_owned(),
                    ))
                );
            }

            #[test]
            fn rejects_oversized_events_that_could_replace_the_answer(
                width in 1024usize..8192,
                kind in prop::sample::select(vec!["agent_message", "turn.failed", "error", "turn.started"]),
                extra in 1usize..1024,
            ) {
                let old = r#"{"type":"agent_message","text":"old"}"#;
                let tail = format!(r#"","item":{{"type":"command_execution"}},"type":"{kind}"}}"#);
                let prefix = r#"{"text": ""#;
                let padding = "x".repeat(4_194_304 + extra - prefix.len() - tail.len());
                let log = format!("{old}\n{prefix}{padding}{tail}");
                let (mut runner, spec) = worker(log.as_bytes(), b"", width);

                let result = runner.run(&spec);

                prop_assert_eq!(
                    result,
                    Err(ProcessError::IoFailed(
                        "Codex worker stdout line exceeded 4194304 byte limit".to_owned(),
                    ))
                );
            }

            #[test]
            fn skips_an_oversized_command_with_a_long_list(
                width in 1024usize..8192,
                numbers in 45_000usize..60_000,
                extra in 0usize..4096,
            ) {
                let event = r#"{"type":"agent_message","text":"valid"}"#;
                let command = command_with_a_long_list(numbers, 4_194_304 + extra);
                let (mut runner, spec) = worker(format!("{command}\n{event}").as_bytes(), b"", width);

                let result = runner.run(&spec);

                prop_assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, event, "")));
            }

            #[test]
            fn skips_only_oversized_commands_regardless_of_field_order(
                width in 1024usize..8192,
                extra in 1usize..4096,
                answer_first in any::<bool>(),
                tag_first in any::<bool>(),
            ) {
                let event = r#"{"type":"agent_message","text":"valid"}"#;
                let tag = escaped_command_tag();
                let output = format!(r#"{}\"\\end"#, "x".repeat(4_194_304 + extra));
                let command = if tag_first {
                    format!(
                        r#"{{"type":"item.completed","item":{{"type":"{tag}","aggregated_output":"{output}"}}}}"#
                    )
                } else {
                    format!(
                        r#"{{"item":{{"aggregated_output":"{output}","type":"{tag}"}},"type":"item.completed"}}"#
                    )
                };
                let log = if answer_first {
                    format!("{event}\n{command}")
                } else {
                    format!("{command}\n{event}")
                };
                let (mut runner, spec) = worker(log.as_bytes(), b"", width);

                let result = runner.run(&spec);

                prop_assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, event, "")));
            }
        }
        /// Lines of every kind that the gateway tells apart, whole and broken.
        fn any_line() -> impl Strategy<Value = String> {
            prop_oneof![
                4 => "[a-z{ ]{0,6}".prop_map(|text| {
                    serde_json::json!({"type": "agent_message", "text": text}).to_string()
                }),
                4 => ("agent_message|message|command_execution|reasoning", "[a-z{ ]{0,6}").prop_map(
                    |(kind, text)| {
                        let item = serde_json::json!({"type": kind, "text": text});
                        serde_json::json!({"type": "item.completed", "item": item}).to_string()
                    }
                ),
                8 => prop::sample::select(vec![
                    r#"{"type":"turn.started"}"#,
                    r#"{"type":"turn.completed"}"#,
                    r#"{"type":"error","message":"retry"}"#,
                    r#"{"type":"item.started","item":{"type":"agent_message","text":"early"}}"#,
                    r#"{"type":"item.completed","item":{"type":"message","content":[{"type":"output_text","text":"part"}]}}"#,
                    r#"{"type":"item.completed","item":{"type":"agent_message"}}"#,
                    r#"{"type":"agent_message","text":7}"#,
                    r#"{"type":7}"#,
                    "",
                    " \t",
                ]).prop_map(ToOwned::to_owned),
                1 => prop::sample::select(vec![
                    r#"{"type":"turn.failed","error":{"message":"stop"}}"#,
                    r#"{"outcome":1,"context_delta":[]}"#,
                    r#"{"type":"error","type":"agent_message"}"#,
                    "{broken", "{", "}", "[]", "7", "plain words", "\u{feff}{}", "\u{a0}",
                ]).prop_map(ToOwned::to_owned),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(512))]
            /// The gateway must give the same answer for the kept event and for the whole log.
            #[test]
            fn keeps_what_decides_the_answer_of_the_whole_log(
                lines in prop::collection::vec((any_line(), "\n|\r\n|\n\n| \n"), 0..12),
                width in 1usize..64,
            ) {
                let answer = |text: &str| {
                    extract_cli_assistant_text(CliProviderKind::Codex, text).map_err(|err| match err {
                        // The kept line gives a different reason, but it stays malformed.
                        CliGatewayError::MalformedProviderOutput(_) => {
                            CliGatewayError::MalformedProviderOutput(String::new())
                        }
                        other => other,
                    })
                };
                let mut log: String =
                    lines.iter().flat_map(|(line, end)| [line.as_str(), end]).collect();
                if width % 2 == 0 {
                    log.truncate(log.trim_end_matches(['\r', '\n']).len());
                }
                let (mut runner, spec) = worker(log.as_bytes(), b"", width);

                let kept = runner.run(&spec);

                let kept = kept.map(|output| answer(&output.stdout));
                prop_assert_eq!(kept, Ok(answer(&log)), "{:?}", log);
            }
        }
    }

    mod end_of_output {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ProcessError, ProcessExit, ProcessOutput, ProcessRunner as _,
            worker_log::test_support::worker,
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(3))]
            #[test]
            fn checks_the_unterminated_line_at_eof(width in 2048usize..8192) {
                let answer = r#"{"type":"agent_message","text":"last"}"#;
                let log = format!("{{\"type\":\"turn.started\"}}\n{answer}");
                let (mut runner, spec) = worker(log.as_bytes(), b"noise", width);
                assert_eq!(
                    runner.run(&spec),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, ""))
                );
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
    }

    mod len {
        use proptest::prelude::*;
        use symbiote_adapter_cli::worker_log::test_support::progress;

        proptest! {
            #[test]
            fn counts_skipped_commands_and_stderr(n in 1usize..4096) {
                let log = "{\"type\":\"turn.started\"}\n".repeat(n);
                for codex in [true, false] {
                    assert_eq!(progress(log.as_bytes(), b"trace", codex), (log.len() + 5) as u64);
                }
            }
        }
    }

    mod into_bytes {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ProcessExit, ProcessOutput, ProcessRunner as _,
            worker_log::test_support::{full, worker},
        };

        proptest! {
            #[test]
            fn keeps_both_pipes_only_for_full_capture(text in "[a-z🦀]{1,32}") {
                let (mut runner, spec) = worker(text.as_bytes(), b"noise", 1);
                assert_eq!(
                    runner.run(&spec),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, &text, ""))
                );
                assert_eq!(
                    full(text.as_bytes(), b"noise", 1),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, &text, "noise"))
                );
            }
        }
    }
}

mod line {
    mod default {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ProcessExit, ProcessOutput, ProcessRunner as _, worker_log::test_support::worker,
        };

        proptest! {
            #[test]
            fn starts_each_line_with_an_empty_buffer(width in 1usize..64) {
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
}

mod limit_summary {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{ProcessError, worker_log::test_support::failure};

    proptest! {
        #[test]
        fn reports_only_exact_limit_messages(extra in "[a-zA-Z0-9]{1,32}") {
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
}
