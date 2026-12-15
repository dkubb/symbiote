use alloc::borrow::ToOwned;
use alloc::string::{String, ToString};
use core::num::NonZeroU32;
use core::str::FromStr;

use verin::ClosedSet;

use super::{
    CapabilityClass, LlmTransition, MAX_TOKEN_BUDGET, ModelName, NativeOperation, NativeTransition,
    ProviderFamily, StepLabel, TokenBudget, WorkflowAction,
};

mod native_operation {
    use super::*;

    #[test]
    fn enforces_closed_set_wire_values_and_index_round_trips() {
        let expected = [
            (NativeOperation::WorktreeSetup, "worktree_setup"),
            (NativeOperation::FormatCheck, "format_check"),
            (NativeOperation::LintCheck, "lint_check"),
            (NativeOperation::UnitTestGate, "unit_test_gate"),
            (NativeOperation::VerifyGate, "verify_gate"),
            (NativeOperation::VerusGate, "verus_gate"),
            (NativeOperation::RebaseAndIntegrate, "rebase_and_integrate"),
            (NativeOperation::PlanStatusRecord, "plan_status_record"),
        ];
        assert_eq!(NativeOperation::members().len(), expected.len());
        for (idx, (variant, wire)) in expected.into_iter().enumerate() {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(NativeOperation::parse(wire), Ok(variant));
            assert_eq!(NativeOperation::from_str(wire), Ok(variant));
            assert_eq!(variant.index(), idx);
            assert_eq!(*variant.refined_index().as_inner(), idx);
            assert_eq!(NativeOperation::verus_from_index(idx), Some(variant));
            assert_eq!(NativeOperation::verus_parse_bytes(wire.as_bytes()), Some(variant));
            assert_eq!(NativeOperation::members().get(idx).copied(), Some(variant));
        }
        assert_eq!(NativeOperation::verus_from_index(expected.len()), None);
        assert_eq!(NativeOperation::verus_parse_bytes(b"unknown_op"), None);
        assert_eq!(NativeOperation::members().get(expected.len()), None);
        assert!(NativeOperation::parse("unknown_op").is_err());
        assert!(NativeOperation::from_str("unknown_op").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &variant in NativeOperation::members() {
            let encoded = serde_json::to_string(&variant);
            assert_eq!(
                encoded.as_deref().ok(),
                Some(alloc::format!("\"{}\"", variant.as_str())).as_deref()
            );
            assert_eq!(
                encoded.ok().and_then(|raw| serde_json::from_str::<NativeOperation>(&raw).ok()),
                Some(variant)
            );
        }
        assert!(serde_json::from_str::<NativeOperation>("\"shell_exec\"").is_err());
        assert!(serde_json::from_str::<NativeOperation>("123").is_err());
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(NativeOperation);
        assert!(schema.as_object().is_some());
    }
}

mod capability_class {
    use super::*;

    #[test]
    fn enforces_closed_set_wire_values_and_index_round_trips() {
        let expected = [
            (CapabilityClass::Plan, "plan"),
            (CapabilityClass::Implement, "implement"),
            (CapabilityClass::Review, "review"),
            (CapabilityClass::Fixup, "fixup"),
            (CapabilityClass::Summarize, "summarize"),
        ];
        assert_eq!(CapabilityClass::members().len(), expected.len());
        for (idx, (variant, wire)) in expected.into_iter().enumerate() {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(CapabilityClass::parse(wire), Ok(variant));
            assert_eq!(CapabilityClass::from_str(wire), Ok(variant));
            assert_eq!(variant.index(), idx);
            assert_eq!(*variant.refined_index().as_inner(), idx);
            assert_eq!(CapabilityClass::verus_from_index(idx), Some(variant));
            assert_eq!(CapabilityClass::verus_parse_bytes(wire.as_bytes()), Some(variant));
            assert_eq!(CapabilityClass::members().get(idx).copied(), Some(variant));
        }
        assert_eq!(CapabilityClass::verus_from_index(expected.len()), None);
        assert_eq!(CapabilityClass::verus_parse_bytes(b"deploy"), None);
        assert_eq!(CapabilityClass::members().get(expected.len()), None);
        assert!(CapabilityClass::parse("deploy").is_err());
        assert!(CapabilityClass::from_str("deploy").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &variant in CapabilityClass::members() {
            let encoded = serde_json::to_string(&variant);
            assert_eq!(
                encoded.ok().and_then(|raw| serde_json::from_str::<CapabilityClass>(&raw).ok()),
                Some(variant)
            );
        }
        assert!(serde_json::from_str::<CapabilityClass>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<CapabilityClass>("123").is_err());
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(CapabilityClass);
        assert!(schema.as_object().is_some());
    }
}

mod provider_family {
    use super::*;

    #[test]
    fn enforces_closed_set_wire_values_and_index_round_trips() {
        let expected = [
            (ProviderFamily::OpenAi, "openai"),
            (ProviderFamily::Gemini, "gemini"),
            (ProviderFamily::Anthropic, "anthropic"),
            (ProviderFamily::CodexCli, "codex_cli"),
            (ProviderFamily::AntigravityCli, "antigravity_cli"),
        ];
        assert_eq!(ProviderFamily::members().len(), expected.len());
        for (idx, (variant, wire)) in expected.into_iter().enumerate() {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(ProviderFamily::parse(wire), Ok(variant));
            assert_eq!(ProviderFamily::from_str(wire), Ok(variant));
            assert_eq!(variant.index(), idx);
            assert_eq!(*variant.refined_index().as_inner(), idx);
            assert_eq!(ProviderFamily::verus_from_index(idx), Some(variant));
            assert_eq!(ProviderFamily::verus_parse_bytes(wire.as_bytes()), Some(variant));
            assert_eq!(ProviderFamily::members().get(idx).copied(), Some(variant));
        }
        assert_eq!(ProviderFamily::verus_from_index(expected.len()), None);
        assert_eq!(ProviderFamily::verus_parse_bytes(b"local_raw"), None);
        assert_eq!(ProviderFamily::members().get(expected.len()), None);
        assert!(ProviderFamily::parse("local_raw").is_err());
        assert!(ProviderFamily::from_str("local_raw").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &variant in ProviderFamily::members() {
            let encoded = serde_json::to_string(&variant);
            assert_eq!(
                encoded.ok().and_then(|raw| serde_json::from_str::<ProviderFamily>(&raw).ok()),
                Some(variant)
            );
        }
        assert!(serde_json::from_str::<ProviderFamily>("\"other\"").is_err());
        assert!(serde_json::from_str::<ProviderFamily>("123").is_err());
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(ProviderFamily);
        assert!(schema.as_object().is_some());
    }
}

mod model_name {
    use super::*;

    #[test]
    fn trims_and_enforces_ascii_charset_and_length() {
        let trimmed = ModelName::try_new("  openai/gpt-5.4:latest_1  ".to_owned());
        assert_eq!(trimmed.as_ref().map(ModelName::as_str), Ok("openai/gpt-5.4:latest_1"));
        assert_eq!(
            trimmed.as_ref().map(ToString::to_string).as_deref(),
            Ok("openai/gpt-5.4:latest_1")
        );
        assert_eq!(
            ModelName::from_str("gemini-2.5-pro").as_ref().map(ModelName::as_str),
            Ok("gemini-2.5-pro")
        );
        assert_eq!(
            ModelName::try_from("claude-sonnet-4-6").as_ref().map(ModelName::as_str),
            Ok("claude-sonnet-4-6")
        );
        let max_raw = "m".repeat(128);
        assert_eq!(
            ModelName::try_new(max_raw.clone()).as_ref().map(ModelName::as_str),
            Ok(max_raw.as_str())
        );

        assert!(ModelName::try_new(String::new()).is_err());
        assert!(ModelName::try_new("   \t\n ".to_owned()).is_err());
        assert!(ModelName::try_new("m".repeat(129)).is_err());
        assert!(ModelName::try_new("has space".to_owned()).is_err());
        assert!(ModelName::try_new("bad\nline".to_owned()).is_err());
        assert!(ModelName::try_new("bad\u{0000}nul".to_owned()).is_err());
        assert!(ModelName::try_new("caf\u{00e9}".to_owned()).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_values() {
        let name = ModelName::try_new("  gpt-5.4  ".to_owned());
        assert_eq!(
            name.as_ref().ok().and_then(|v| serde_json::to_string(v).ok()).as_deref(),
            Some("\"gpt-5.4\"")
        );
        assert_eq!(serde_json::from_str::<ModelName>("\"  gpt-5.4  \"").ok(), name.ok());
        assert!(serde_json::from_str::<ModelName>("\"\"").is_err());
        assert!(serde_json::from_str::<ModelName>("\"has space\"").is_err());
        assert!(serde_json::from_str::<ModelName>("42").is_err());
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(ModelName);
        assert!(schema.as_object().is_some());
    }
}

mod token_budget {
    use super::*;

    #[test]
    fn enforces_positive_nonzero_bounds_up_to_two_million() {
        let min = TokenBudget::const_new::<1>();
        let max = TokenBudget::const_new::<2_000_000>();
        assert_eq!(min.as_u32(), 1);
        assert_eq!(max.as_u32(), MAX_TOKEN_BUDGET);
        assert_eq!(min.into_inner().get(), 1);
        assert_eq!(max.as_inner().get(), MAX_TOKEN_BUDGET);
        assert!(min < max);

        let parsed_min = NonZeroU32::new(1).and_then(|nz| TokenBudget::try_new(nz).ok());
        assert_eq!(parsed_min, Some(min));
        let parsed_max =
            NonZeroU32::new(MAX_TOKEN_BUDGET).and_then(|nz| TokenBudget::try_new(nz).ok());
        assert_eq!(parsed_max, Some(max));
        let over_max = NonZeroU32::new(MAX_TOKEN_BUDGET + 1).map(TokenBudget::try_new);
        assert!(matches!(over_max, Some(Err(_))));

        assert_eq!(TokenBudget::from_str("64000").map(TokenBudget::as_u32), Ok(64_000));
        assert!(TokenBudget::from_str("0").is_err());
        assert!(TokenBudget::from_str("2000001").is_err());
        assert!(TokenBudget::from_str("bad").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_zero_or_oversized() {
        let budget = TokenBudget::const_new::<32_768>();
        assert_eq!(serde_json::to_string(&budget).ok().as_deref(), Some("32768"));
        assert_eq!(serde_json::from_str::<TokenBudget>("32768").ok(), Some(budget));
        assert!(serde_json::from_str::<TokenBudget>("0").is_err());
        assert!(serde_json::from_str::<TokenBudget>("2000001").is_err());
        assert!(serde_json::from_str::<TokenBudget>("\"32768\"").is_err());
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(TokenBudget);
        assert!(schema.as_object().is_some());
    }

    mod as_u32 {
        use super::*;

        #[test]
        fn returns_exact_raw_budget_value() {
            assert_eq!(TokenBudget::const_new::<1>().as_u32(), 1);
            assert_eq!(TokenBudget::const_new::<64_000>().as_u32(), 64_000);
            assert_eq!(TokenBudget::const_new::<2_000_000>().as_u32(), MAX_TOKEN_BUDGET);
        }
    }
}

mod step_label {
    use super::*;

    #[test]
    fn trims_and_enforces_ascii_bounds() {
        let label = StepLabel::try_new("  verify-gate_1:v1  ".to_owned());
        assert_eq!(label.as_ref().map(StepLabel::as_str), Ok("verify-gate_1:v1"));
        assert_eq!(label.as_ref().map(|v| v.as_inner().as_str()), Ok("verify-gate_1:v1"));
        assert_eq!(label.as_ref().map(ToString::to_string).as_deref(), Ok("verify-gate_1:v1"));
        assert_eq!(label.clone().map(StepLabel::into_inner).as_deref(), Ok("verify-gate_1:v1"));
        assert_eq!(
            StepLabel::from_str("lint/check").as_ref().map(StepLabel::as_str),
            Ok("lint/check")
        );
        assert_eq!(StepLabel::try_from("build.1").as_ref().map(StepLabel::as_str), Ok("build.1"));

        let max_raw = "s".repeat(64);
        assert_eq!(
            StepLabel::try_new(max_raw.clone()).as_ref().map(StepLabel::as_str),
            Ok(max_raw.as_str())
        );

        assert!(StepLabel::try_new(String::new()).is_err());
        assert!(StepLabel::try_new("   \r\n ".to_owned()).is_err());
        assert!(StepLabel::try_new("s".repeat(65)).is_err());
        assert!(StepLabel::try_new("bad space".to_owned()).is_err());
        assert!(StepLabel::try_new("bad\tchar".to_owned()).is_err());
        assert!(StepLabel::try_new("caf\u{00e9}".to_owned()).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_values() {
        let label = StepLabel::try_new("format-check".to_owned());
        assert_eq!(
            label.as_ref().ok().and_then(|v| serde_json::to_string(v).ok()).as_deref(),
            Some("\"format-check\"")
        );
        assert_eq!(serde_json::from_str::<StepLabel>("\"  format-check \"").ok(), label.ok());
        assert!(serde_json::from_str::<StepLabel>("\"\"").is_err());
        assert!(serde_json::from_str::<StepLabel>("\"bad label\"").is_err());
        assert!(serde_json::from_str::<StepLabel>("123").is_err());
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(StepLabel);
        assert!(schema.as_object().is_some());
    }
}

mod native_transition {
    use super::*;

    #[test]
    fn exposes_label_operation_and_zero_token_cost_bound() {
        let checked = StepLabel::try_new("format-check".to_owned()).map(|label| {
            let tr = NativeTransition::new(label.clone(), NativeOperation::FormatCheck);
            assert_eq!(tr.label(), &label);
            assert_eq!(*tr.operation(), NativeOperation::FormatCheck);
            assert_eq!(tr.token_cost_bound(), 0);
            assert_eq!(tr.into_parts(), (label, NativeOperation::FormatCheck));
        });
        assert_eq!(checked, Ok(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_fields() {
        let checked = StepLabel::try_new("lint-check".to_owned()).map(|label| {
            let tr = NativeTransition::new(label, NativeOperation::LintCheck);
            let encoded = serde_json::to_string(&tr);
            assert_eq!(
                encoded.ok().and_then(|raw| serde_json::from_str::<NativeTransition>(&raw).ok()),
                Some(tr.clone())
            );
            assert!(
                serde_json::from_str::<NativeTransition>(
                    r#"{"label":"lint-check","operation":"lint_check","model":"gpt-5"}"#
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<NativeTransition>(r#"["lint-check","lint_check"]"#).is_err()
            );
            assert!(serde_json::from_str::<NativeTransition>("123").is_err());
        });
        assert_eq!(checked, Ok(()));
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(NativeTransition);
        assert!(schema.as_object().is_some());
    }

    mod token_cost_bound {
        use super::*;

        #[test]
        fn always_returns_zero_for_native_transitions() {
            let checked = StepLabel::try_new("format-check".to_owned()).map(|label| {
                for &op in NativeOperation::members() {
                    let tr = NativeTransition::new(label.clone(), op);
                    assert_eq!(tr.token_cost_bound(), 0);
                }
            });
            assert_eq!(checked, Ok(()));
        }
    }
}

mod llm_transition {
    use super::*;

    #[test]
    fn exposes_label_and_capability() {
        let checked = StepLabel::try_new("code-review".to_owned()).map(|label| {
            let tr = LlmTransition::new(label.clone(), CapabilityClass::Review);
            assert_eq!(tr.label(), &label);
            assert_eq!(*tr.capability(), CapabilityClass::Review);
            assert_eq!(tr.into_parts(), (label, CapabilityClass::Review));
        });
        assert_eq!(checked, Ok(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_fields() {
        let checked = StepLabel::try_new("implement".to_owned()).map(|label| {
            let tr = LlmTransition::new(label, CapabilityClass::Implement);
            let encoded = serde_json::to_string(&tr);
            assert_eq!(
                encoded.ok().and_then(|raw| serde_json::from_str::<LlmTransition>(&raw).ok()),
                Some(tr.clone())
            );
            assert!(
                serde_json::from_str::<LlmTransition>(
                    r#"{"label":"implement","capability":"implement","model":"gpt-5"}"#
                )
                .is_err()
            );
            assert!(serde_json::from_str::<LlmTransition>(r#"["implement","implement"]"#).is_err());
            assert!(serde_json::from_str::<LlmTransition>("123").is_err());
        });
        assert_eq!(checked, Ok(()));
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(LlmTransition);
        assert!(schema.as_object().is_some());
    }
}

mod workflow_action {
    use super::*;

    #[test]
    fn constructs_and_inspects_native_and_llm_variants() {
        let pair = StepLabel::try_new("verify-gate".to_owned())
            .ok()
            .zip(StepLabel::try_new("implement".to_owned()).ok());
        let checked = pair.map(|(native_label, llm_label)| {
            let native = WorkflowAction::native(native_label.clone(), NativeOperation::VerifyGate);
            assert!(native.is_native());
            assert!(!native.is_llm());
            assert_eq!(native.label(), &native_label);
            assert_eq!(
                native.as_native(),
                Some(&NativeTransition::new(native_label, NativeOperation::VerifyGate))
            );
            assert_eq!(native.as_llm(), None);

            let llm = WorkflowAction::llm(llm_label.clone(), CapabilityClass::Implement);
            assert!(!llm.is_native());
            assert!(llm.is_llm());
            assert_eq!(llm.label(), &llm_label);
            assert_eq!(llm.as_native(), None);
            assert_eq!(
                llm.as_llm(),
                Some(&LlmTransition::new(llm_label, CapabilityClass::Implement))
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_malformed_duplicate_and_unknown_fields() {
        let pair = StepLabel::try_new("verus-gate".to_owned())
            .ok()
            .zip(StepLabel::try_new("fixup".to_owned()).ok());
        let checked = pair.map(|(native_label, llm_label)| {
                let native = WorkflowAction::native(native_label, NativeOperation::VerusGate);
                let native_json = serde_json::to_string(&native);
                assert_eq!(
                    native_json.as_deref().ok(),
                    Some(r#"{"kind":"native","label":"verus-gate","operation":"verus_gate"}"#)
                );
                assert_eq!(
                    native_json
                        .ok()
                        .and_then(|raw| serde_json::from_str::<WorkflowAction>(&raw).ok()),
                    Some(native)
                );

                let llm = WorkflowAction::llm(llm_label, CapabilityClass::Fixup);
                let llm_json = serde_json::to_string(&llm);
                assert_eq!(
                    llm_json.as_deref().ok(),
                    Some(r#"{"kind":"llm","label":"fixup","capability":"fixup"}"#)
                );
                assert_eq!(
                    llm_json
                        .ok()
                        .and_then(|raw| serde_json::from_str::<WorkflowAction>(&raw).ok()),
                    Some(llm)
                );

                let invalid_payloads = [
                    "123",
                    r#"["native","a","format_check"]"#,
                    r#"{"label":"a","operation":"format_check"}"#,
                    r#"{"kind":"native","kind":"native","label":"a","operation":"format_check"}"#,
                    r#"{"kind":123,"label":"a","operation":"format_check"}"#,
                    r#"{"kind":"unknown","label":"a","operation":"format_check"}"#,
                    r#"{"kind":"native","operation":"format_check"}"#,
                    r#"{"kind":"native","label":"a","label":"b","operation":"format_check"}"#,
                    r#"{"kind":"native","label":"bad label","operation":"format_check"}"#,
                    r#"{"kind":"native","label":"a"}"#,
                    r#"{"kind":"native","label":"a","operation":"format_check","operation":"lint_check"}"#,
                    r#"{"kind":"native","label":"a","operation":"bogus"}"#,
                    r#"{"kind":"native","label":"a","operation":"format_check","capability":"plan"}"#,
                    r#"{"kind":"native","label":"a","operation":"format_check","model":"gpt-5"}"#,
                    r#"{"kind":"llm","label":"a"}"#,
                    r#"{"kind":"llm","label":"a","capability":"plan","capability":"review"}"#,
                    r#"{"kind":"llm","label":"a","capability":"bogus"}"#,
                    r#"{"kind":"llm","label":"a","capability":"plan","operation":"format_check"}"#,
                    r#"{"kind":"llm","label":"a","capability":"plan","token_budget":1000}"#,
                    r"{1:2}",
                ];
                for payload in invalid_payloads {
                    assert!(
                        serde_json::from_str::<WorkflowAction>(payload).is_err(),
                        "expected invalid WorkflowAction JSON to be rejected: {payload}"
                    );
                }

                let oversized_key = "k".repeat(256);
                let oversized_key_json = alloc::format!(
                    r#"{{"kind":"native","label":"a","operation":"format_check","{oversized_key}":1}}"#
                );
                let key_err = serde_json::from_str::<WorkflowAction>(&oversized_key_json)
                    .err()
                    .map(|err| err.to_string());
                assert!(key_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
                assert!(key_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_key)));

                let oversized_kind = "x".repeat(256);
                let oversized_kind_json = alloc::format!(
                    r#"{{"kind":"{oversized_kind}","label":"a","operation":"format_check"}}"#
                );
                let kind_err = serde_json::from_str::<WorkflowAction>(&oversized_kind_json)
                    .err()
                    .map(|err| err.to_string());
                assert!(kind_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
                assert!(kind_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_kind)));

                let non_string_key =
                    ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                        core::iter::once((1u32, 2u32)),
                    );
                let non_str_err =
                    <WorkflowAction as ::serde::Deserialize>::deserialize(non_string_key)
                        .err()
                        .map(|err| err.to_string());
                assert!(non_str_err.as_deref().is_some_and(|msg| msg.contains("WorkflowAction field")));
            });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_closed_json_schema() {
        let schema = schemars::schema_for!(WorkflowAction);
        assert!(schema.as_object().is_some());
    }

    mod native {
        use super::*;

        #[test]
        fn constructs_native_variant_with_label_and_operation() {
            let checked = StepLabel::try_new("verify-gate".to_owned()).map(|label| {
                let action = WorkflowAction::native(label.clone(), NativeOperation::VerifyGate);
                assert_eq!(
                    action,
                    WorkflowAction::Native(NativeTransition::new(
                        label,
                        NativeOperation::VerifyGate
                    ))
                );
            });
            assert_eq!(checked, Ok(()));
        }
    }

    mod llm {
        use super::*;

        #[test]
        fn constructs_llm_variant_with_label_and_capability() {
            let checked = StepLabel::try_new("implement".to_owned()).map(|label| {
                let action = WorkflowAction::llm(label.clone(), CapabilityClass::Implement);
                assert_eq!(
                    action,
                    WorkflowAction::Llm(LlmTransition::new(label, CapabilityClass::Implement))
                );
            });
            assert_eq!(checked, Ok(()));
        }
    }

    mod label {
        use super::*;

        #[test]
        fn returns_inner_step_label_for_both_variants() {
            let checked = StepLabel::try_new("fmt".to_owned())
                .ok()
                .zip(StepLabel::try_new("review".to_owned()).ok())
                .map(|(n_lbl, l_lbl)| {
                    let native =
                        WorkflowAction::native(n_lbl.clone(), NativeOperation::FormatCheck);
                    let llm = WorkflowAction::llm(l_lbl.clone(), CapabilityClass::Review);
                    assert_eq!(native.label(), &n_lbl);
                    assert_eq!(llm.label(), &l_lbl);
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod is_native {
        use super::*;

        #[test]
        fn returns_true_only_for_native_variant() {
            let checked = StepLabel::try_new("step".to_owned()).map(|label| {
                let native = WorkflowAction::native(label.clone(), NativeOperation::LintCheck);
                let llm = WorkflowAction::llm(label, CapabilityClass::Plan);
                assert!(native.is_native());
                assert!(!llm.is_native());
            });
            assert_eq!(checked, Ok(()));
        }
    }

    mod is_llm {
        use super::*;

        #[test]
        fn returns_true_only_for_llm_variant() {
            let checked = StepLabel::try_new("step".to_owned()).map(|label| {
                let native = WorkflowAction::native(label.clone(), NativeOperation::LintCheck);
                let llm = WorkflowAction::llm(label, CapabilityClass::Plan);
                assert!(!native.is_llm());
                assert!(llm.is_llm());
            });
            assert_eq!(checked, Ok(()));
        }
    }

    mod as_native {
        use super::*;

        #[test]
        fn borrows_native_transition_or_returns_none_for_llm() {
            let checked = StepLabel::try_new("step".to_owned()).map(|label| {
                let tr = NativeTransition::new(label.clone(), NativeOperation::VerusGate);
                let native = WorkflowAction::Native(tr.clone());
                let llm = WorkflowAction::llm(label, CapabilityClass::Fixup);
                assert_eq!(native.as_native(), Some(&tr));
                assert_eq!(llm.as_native(), None);
            });
            assert_eq!(checked, Ok(()));
        }
    }

    mod as_llm {
        use super::*;

        #[test]
        fn borrows_llm_transition_or_returns_none_for_native() {
            let checked = StepLabel::try_new("step".to_owned()).map(|label| {
                let tr = LlmTransition::new(label.clone(), CapabilityClass::Summarize);
                let llm = WorkflowAction::Llm(tr.clone());
                let native = WorkflowAction::native(label, NativeOperation::PlanStatusRecord);
                assert_eq!(llm.as_llm(), Some(&tr));
                assert_eq!(native.as_llm(), None);
            });
            assert_eq!(checked, Ok(()));
        }
    }

    #[cfg(feature = "serde")]
    mod serde {
        use super::*;

        mod serialize {
            use super::*;
            use crate::compact_codec::{BinToken, encode_tokens};

            #[test]
            fn serializes_human_readable_json_and_compact_enum_variants() {
                let pair = StepLabel::try_new("verus-gate".to_owned())
                    .ok()
                    .zip(StepLabel::try_new("fixup".to_owned()).ok());
                let checked = pair.map(|(native_label, llm_label)| {
                    let native = WorkflowAction::native(native_label, NativeOperation::VerusGate);
                    assert_eq!(
                        serde_json::to_string(&native).ok().as_deref(),
                        Some(r#"{"kind":"native","label":"verus-gate","operation":"verus_gate"}"#)
                    );
                    assert!(encode_tokens(&native, true, None).is_ok());
                    assert_eq!(
                        encode_tokens(&native, false, None),
                        Ok(alloc::vec![
                            BinToken::U32(0),
                            BinToken::Str("verus-gate".to_owned()),
                            BinToken::Str("verus_gate".to_owned()),
                        ])
                    );
                    for fail_step in 0..=6 {
                        assert!(encode_tokens(&native, true, Some(fail_step)).is_err());
                    }
                    for fail_step in 0..=3 {
                        assert!(encode_tokens(&native, false, Some(fail_step)).is_err());
                    }

                    let llm = WorkflowAction::llm(llm_label, CapabilityClass::Fixup);
                    assert_eq!(
                        serde_json::to_string(&llm).ok().as_deref(),
                        Some(r#"{"kind":"llm","label":"fixup","capability":"fixup"}"#)
                    );
                    assert_eq!(
                        encode_tokens(&llm, false, None),
                        Ok(alloc::vec![
                            BinToken::U32(1),
                            BinToken::Str("fixup".to_owned()),
                            BinToken::Str("fixup".to_owned()),
                        ])
                    );
                    for fail_step in 0..=6 {
                        assert!(encode_tokens(&llm, true, Some(fail_step)).is_err());
                    }
                    for fail_step in 0..=3 {
                        assert!(encode_tokens(&llm, false, Some(fail_step)).is_err());
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }
        mod deserialize {
            use super::*;
            use crate::compact_codec::{
                BinToken, decode_tokens, decode_tokens_with_mode, encode_tokens,
            };

            #[test]
            fn deserializes_compact_enum_variants_and_rejects_invalid_discriminators() {
                let pair = StepLabel::try_new("verus-gate".to_owned())
                    .ok()
                    .zip(StepLabel::try_new("fixup".to_owned()).ok());
                let checked = pair.map(|(native_label, llm_label)| {
                    let native = WorkflowAction::native(native_label, NativeOperation::VerusGate);
                    let llm = WorkflowAction::llm(llm_label, CapabilityClass::Fixup);

                    for action in [&native, &llm] {
                        let tokens = encode_tokens(action, false, None).ok();
                        assert_eq!(
                            tokens.and_then(|t| decode_tokens::<WorkflowAction>(t).ok()),
                            Some(action.clone())
                        );
                    }

                    assert_eq!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::Str("native".to_owned()),
                            BinToken::Str("verus-gate".to_owned()),
                            BinToken::Str("verus_gate".to_owned()),
                        ]),
                        Ok(native)
                    );
                    assert_eq!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::Str("llm".to_owned()),
                            BinToken::Str("fixup".to_owned()),
                            BinToken::Str("fixup".to_owned()),
                        ]),
                        Ok(llm)
                    );

                    assert!(
                        decode_tokens::<WorkflowAction>(alloc::vec![BinToken::NotEnum]).is_err()
                    );
                    assert!(
                        decode_tokens_with_mode::<WorkflowAction>(
                            alloc::vec![BinToken::U32(0)],
                            true,
                        )
                        .is_err()
                    );
                    assert!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::U32(2),
                            BinToken::Str("verus-gate".to_owned()),
                            BinToken::Str("verus_gate".to_owned()),
                        ])
                        .is_err()
                    );
                    assert!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::U16(0),
                            BinToken::Str("verus-gate".to_owned()),
                            BinToken::Str("verus_gate".to_owned()),
                        ])
                        .is_err()
                    );
                    assert!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::Str("bogus".to_owned()),
                            BinToken::Str("verus-gate".to_owned()),
                            BinToken::Str("verus_gate".to_owned()),
                        ])
                        .is_err()
                    );
                    let oversized = "x".repeat(256);
                    let oversized_compact = decode_tokens::<WorkflowAction>(alloc::vec![
                        BinToken::Str(oversized),
                        BinToken::Str("verus-gate".to_owned()),
                        BinToken::Str("verus_gate".to_owned()),
                    ])
                    .err()
                    .map(|err| err.to_string());
                    assert!(
                        oversized_compact.as_deref().is_some_and(|m| m.contains("<oversized>"))
                    );
                    assert!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::U32(0),
                            BinToken::Str("verus-gate".to_owned()),
                            BinToken::Str("bogus".to_owned()),
                        ])
                        .is_err()
                    );
                    assert!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::U32(1),
                            BinToken::Str("fixup".to_owned()),
                            BinToken::Str("bogus".to_owned()),
                        ])
                        .is_err()
                    );
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn deserializes_strict_json_and_rejects_malformed_and_numeric_discriminators() {
                let pair = StepLabel::try_new("verus-gate".to_owned())
                    .ok()
                    .zip(StepLabel::try_new("fixup".to_owned()).ok());
                let checked = pair.map(|(native_label, llm_label)| {
                        let native =
                            WorkflowAction::native(native_label, NativeOperation::VerusGate);
                        let llm = WorkflowAction::llm(llm_label, CapabilityClass::Fixup);

                        for action in [&native, &llm] {
                            let json = serde_json::to_string(action).ok();
                            assert_eq!(
                                json.and_then(|raw| {
                                    serde_json::from_str::<WorkflowAction>(&raw).ok()
                                }),
                                Some(action.clone())
                            );
                        }

                        let invalid_json = [
                            "123",
                            r#"["native","a","format_check"]"#,
                            r#"{"label":"a","operation":"format_check"}"#,
                            r#"{"kind":0,"label":"a","operation":"format_check"}"#,
                            r#"{"kind":1,"label":"a","capability":"fixup"}"#,
                            r#"{"kind":"native","kind":"native","label":"a","operation":"format_check"}"#,
                            r#"{"kind":"unknown","label":"a","operation":"format_check"}"#,
                            r#"{"kind":"native","operation":"format_check"}"#,
                            r#"{"kind":"native","label":"a","label":"b","operation":"format_check"}"#,
                            r#"{"kind":"native","label":"bad label","operation":"format_check"}"#,
                            r#"{"kind":"native","label":"a"}"#,
                            r#"{"kind":"native","label":"a","operation":"format_check","operation":"lint_check"}"#,
                            r#"{"kind":"native","label":"a","operation":"bogus"}"#,
                            r#"{"kind":"native","label":"a","operation":"format_check","capability":"plan"}"#,
                            r#"{"kind":"native","label":"a","operation":"format_check","model":"gpt-5"}"#,
                            r#"{"kind":"llm","label":"a"}"#,
                            r#"{"kind":"llm","label":"a","capability":"plan","capability":"review"}"#,
                            r#"{"kind":"llm","label":"a","capability":"bogus"}"#,
                            r#"{"kind":"llm","label":"a","capability":"plan","operation":"format_check"}"#,
                            r#"{"kind":"llm","label":"a","capability":"plan","token_budget":1000}"#,
                        ];
                        for payload in invalid_json {
                            assert!(serde_json::from_str::<WorkflowAction>(payload).is_err());
                        }
                        let oversized = "x".repeat(256);
                        let oversized_key_json = alloc::format!(
                            r#"{{"kind":"native","label":"a","operation":"format_check","{oversized}":1}}"#
                        );
                        assert!(
                            serde_json::from_str::<WorkflowAction>(&oversized_key_json)
                                .err()
                                .map(|e| e.to_string())
                                .as_deref()
                                .is_some_and(|m| m.contains("<oversized>"))
                        );
                        let oversized_kind_json = alloc::format!(
                            r#"{{"kind":"{oversized}","label":"a","operation":"format_check"}}"#
                        );
                        assert!(
                            serde_json::from_str::<WorkflowAction>(&oversized_kind_json)
                                .err()
                                .map(|e| e.to_string())
                                .as_deref()
                                .is_some_and(|m| m.contains("<oversized>"))
                        );
                        let non_string_key =
                            ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                                core::iter::once((1u32, 2u32)),
                            );
                        assert!(
                            <WorkflowAction as ::serde::Deserialize>::deserialize(non_string_key)
                                .is_err()
                        );
                    });
                assert_eq!(checked, Some(()));
            }
        }
    }

    #[cfg(feature = "proptest")]
    mod proptest {
        use super::*;

        mod arbitrary {
            use super::*;

            #[expect(
                clippy::module_inception,
                reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
            )]
            mod arbitrary {
                use super::*;

                mod arbitrary_with {
                    use ::proptest::prelude::Arbitrary;
                    use ::proptest::strategy::{Strategy, ValueTree};
                    use ::proptest::test_runner::TestRunner;

                    use super::*;

                    #[test]
                    fn generates_both_native_and_llm_actions_deterministically() {
                        let strategy = <WorkflowAction as Arbitrary>::arbitrary_with(());
                        let mut runner = TestRunner::deterministic();
                        let mut saw_native = false;
                        let mut saw_llm = false;
                        for _ in 0..32 {
                            let generated = strategy.new_tree(&mut runner).map(|tree| {
                                let action = tree.current();
                                assert_ne!(action.as_native().is_some(), action.as_llm().is_some());
                                saw_native |= action.is_native();
                                saw_llm |= action.is_llm();
                            });
                            assert_eq!(generated, Ok(()));
                        }
                        assert!(saw_native);
                        assert!(saw_llm);
                    }
                }
            }
        }
    }
}
