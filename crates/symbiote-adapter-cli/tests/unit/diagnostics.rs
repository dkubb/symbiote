mod diagnostic_from_process_error {
    use symbiote_adapter_cli::worker_log::test_support::check_diagnostics;

    #[test]
    fn distinguishes_limits_from_other_process_failures() {
        let detail = "private".to_owned();
        check_diagnostics(detail);
    }
}

mod cli_failure_diagnostic {
    mod from_prompt_error {
        use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, PromptTextError};
        use symbiote_kernel::FailureKind;

        #[test]
        fn maps_empty_too_large_and_embedded_nul_to_distinct_failure_classes() {
            let empty = CliFailureDiagnostic::from_prompt_error(PromptTextError::Empty);
            assert_eq!(empty.class(), CliFailureClass::ValidationRejected);
            assert_eq!(empty.reason(), FailureKind::ValidationRejected);
            assert_eq!(
                empty.detail().map(symbiote_adapter_cli::CliFailureSummary::as_str),
                Some("rendered instruction payload was empty")
            );

            let too_large = CliFailureDiagnostic::from_prompt_error(PromptTextError::TooLarge {
                actual: 200_000,
                max: 131_072,
            });
            assert_eq!(too_large.class(), CliFailureClass::PromptTooLarge);
            assert_eq!(too_large.reason(), FailureKind::ValidationRejected);
            assert!(too_large.detail().is_none());

            let embedded_nul =
                CliFailureDiagnostic::from_prompt_error(PromptTextError::EmbeddedNul {
                    byte_offset: 42,
                });
            assert_eq!(embedded_nul.class(), CliFailureClass::ValidationRejected);
            assert_eq!(embedded_nul.reason(), FailureKind::ValidationRejected);
            assert_eq!(
                embedded_nul.detail().map(symbiote_adapter_cli::CliFailureSummary::as_str),
                Some("rendered instruction payload contained a NUL byte at byte offset 42")
            );
        }
    }

    mod from_command_spec_error {
        use symbiote_adapter_cli::{
            CliCommandSpecError, CliFailureClass, CliFailureDiagnostic, CliProviderKind,
        };
        use symbiote_kernel::FailureKind;

        #[test]
        fn maps_argv_prompt_and_schema_bounds_to_accurate_diagnostics() {
            let prompt_err = CliCommandSpecError::ArgvPromptTooLarge {
                provider: CliProviderKind::Agy,
                actual: 131_064,
                max: 131_063,
            };
            let prompt_diag = CliFailureDiagnostic::from_command_spec_error(prompt_err);
            assert_eq!(prompt_diag.class(), CliFailureClass::PromptTooLarge);
            assert_eq!(prompt_diag.reason(), FailureKind::ValidationRejected);
            assert!(prompt_diag.summary().contains("131064"));
            assert!(prompt_diag.summary().contains("131063"));

            let schema_err = CliCommandSpecError::JsonSchemaArgTooLarge {
                provider: CliProviderKind::Agy,
                actual: 140_000,
            };
            let schema_diag = CliFailureDiagnostic::from_command_spec_error(schema_err);
            assert_eq!(schema_diag.class(), CliFailureClass::ValidationRejected);
            assert_eq!(schema_diag.reason(), FailureKind::ValidationRejected);
            assert!(schema_diag.summary().contains("140000"));
        }
    }
}
