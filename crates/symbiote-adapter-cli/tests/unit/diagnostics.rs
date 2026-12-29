mod diagnostic_from_process_error {
    use symbiote_adapter_cli::worker_log::test_support::check_diagnostics;

    #[test]
    fn distinguishes_limits_from_other_process_failures() {
        let detail = "private".to_owned();
        check_diagnostics(detail);
    }
}
