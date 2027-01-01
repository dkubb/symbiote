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

mod cli_failure_diagnostic {
    mod from_prompt_error {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, PromptTextError};
        use symbiote_kernel::FailureKind;

        proptest! {
            #[test]
            fn maps_every_prompt_text_error_variant_distinctly_without_echoing_payload(
                actual in 131_073usize..=200_000,
                byte_offset in 0usize..=131_071,
            ) {
                let empty_diag = CliFailureDiagnostic::from_prompt_error(PromptTextError::Empty);
                prop_assert_eq!(empty_diag.class(), CliFailureClass::ValidationRejected);
                prop_assert_eq!(empty_diag.reason(), FailureKind::ValidationRejected);
                prop_assert_eq!(
                    empty_diag.detail().map(symbiote_adapter_cli::CliFailureSummary::as_str),
                    Some("rendered instruction payload was empty")
                );

                let len_diag = CliFailureDiagnostic::from_prompt_error(PromptTextError::TooLarge {
                    actual,
                    max: 131_072,
                });
                prop_assert_eq!(len_diag.class(), CliFailureClass::PromptTooLarge);
                prop_assert_eq!(len_diag.reason(), FailureKind::ValidationRejected);
                prop_assert!(len_diag.detail().is_none());

                let nul_diag =
                    CliFailureDiagnostic::from_prompt_error(PromptTextError::EmbeddedNul {
                        byte_offset,
                    });
                prop_assert_eq!(nul_diag.class(), CliFailureClass::ValidationRejected);
                prop_assert_eq!(nul_diag.reason(), FailureKind::ValidationRejected);
                let expected = format!(
                    "rendered instruction payload contained a NUL byte at byte offset {byte_offset}"
                );
                prop_assert_eq!(
                    nul_diag.detail().map(symbiote_adapter_cli::CliFailureSummary::as_str),
                    Some(expected.as_str())
                );
            }
        }
    }
}
