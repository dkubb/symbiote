mod bounded_output {
    mod with_chunk {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ProcessError, ProcessExit, ProcessOutput, worker_log::test_support::full,
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(3))]
            #[test]
            fn preserves_every_byte_through_the_limit(width in 2048usize..8192) {
                let text = "a".repeat(4_194_304);
                assert_eq!(
                    full(text.as_bytes(), b"", width),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, &text, ""))
                );
                assert_eq!(
                    full(format!("{text}b").as_bytes(), b"", width),
                    Err(ProcessError::IoFailed(
                        "process output stream exceeded 4194304 byte limit".to_owned()
                    ))
                );
            }
        }
    }

    mod as_slice {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            ProcessExit, ProcessOutput, ProcessRunner as _, worker_log::test_support::worker,
        };

        proptest! {
            #[test]
            fn preserves_a_split_multibyte_answer(count in 1usize..64) {
                let text = "🦀".repeat(count);
                let (mut runner, spec) = worker(text.as_bytes(), b"", 1);
                assert_eq!(
                    runner.run(&spec),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, text, ""))
                );
            }
        }
    }
}
