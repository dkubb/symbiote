mod read_watched_stream_chunks {
    use proptest::prelude::*;
    use symbiote_adapter_cli::worker_log::test_support::Pipes;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]
        #[test]
        fn drains_the_full_queue_before_marking_the_leaders_last_read(
            bytes in prop::collection::vec(any::<u8>(), 1..=8_192),
        ) {
            Pipes::check_full_queue(&bytes);
        }
    }

    proptest! {
        #[test]
        fn marks_only_output_read_after_the_leader_exits(text in "[a-z🦀]{1,120}") {
            Pipes::check_reader(text.as_bytes());
        }
    }
}

mod read_bounded_stream_chunks {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        ProcessExit, ProcessOutput, ProcessRunner as _, worker_log::test_support::full_queue,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]
        #[test]
        fn drains_the_queue_through_eof(text in "[a-z]{1,128}") {
            let answer = format!(r#"{{"type":"agent_message","text":"{text}"}}"#);
            let (mut runner, spec, _) = full_queue(&answer);

            prop_assert_eq!(
                runner.run(&spec),
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, ""))
            );
        }
    }
}
