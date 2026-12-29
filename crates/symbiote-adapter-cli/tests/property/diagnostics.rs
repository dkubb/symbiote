mod diagnostic_from_process_error {
    use proptest::prelude::*;
    use symbiote_adapter_cli::worker_log::test_support::check_diagnostics;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]
        #[test]
        fn distinguishes_limits_from_other_process_failures(detail in "[a-zA-Z0-9]{1,32}") {
            check_diagnostics(detail);
        }
    }
}
