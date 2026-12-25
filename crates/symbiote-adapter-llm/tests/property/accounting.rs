use core::str::FromStr as _;

use proptest::prelude::*;
use serde_json::json;

use super::{
    CostMicros, MAX_COST_MICROS, MAX_TOKEN_COUNT, MAX_TOOL_DEFINITIONS, MicrosPerMillionTokens,
    TokenCount, TokenPricing, TokenUsage, TokenUsageError, ToolCallDto, ToolCallError,
    ToolDefinition, ToolDefinitions, ToolDescription, ToolName, parse_tool_call_dto,
};

mod token_usage {
    use super::*;

    proptest! {
        #[test]
        fn saturating_add_preserves_subset_invariants(
            in1 in 0u64..=MAX_TOKEN_COUNT,
            c1_frac in 0u64..=100,
            out1 in 0u64..=MAX_TOKEN_COUNT,
            r1_frac in 0u64..=100,
            in2 in 0u64..=MAX_TOKEN_COUNT,
            c2_frac in 0u64..=100,
            out2 in 0u64..=MAX_TOKEN_COUNT,
            r2_frac in 0u64..=100,
        ) {
            let c1 = (in1 / 100) * c1_frac;
            let r1 = (out1 / 100) * r1_frac;
            let c2 = (in2 / 100) * c2_frac;
            let r2 = (out2 / 100) * r2_frac;

            let u1 = TokenUsage::try_new(
                TokenCount::saturating_from_u64(in1),
                TokenCount::saturating_from_u64(c1),
                TokenCount::saturating_from_u64(out1),
                TokenCount::saturating_from_u64(r1),
            );
            let u2 = TokenUsage::try_new(
                TokenCount::saturating_from_u64(in2),
                TokenCount::saturating_from_u64(c2),
                TokenCount::saturating_from_u64(out2),
                TokenCount::saturating_from_u64(r2),
            );
            if let (Ok(a), Ok(b)) = (u1, u2) {
                let sum = a.saturating_add(b);
                prop_assert!(sum.cached_input_tokens() <= sum.input_tokens());
                prop_assert!(sum.reasoning_tokens() <= sum.output_tokens());
                prop_assert!(sum.cache_hit_permille() <= 1_000);
                prop_assert_eq!(sum.total_tokens(), sum.input_tokens().saturating_add(sum.output_tokens()));
            }
        }

        #[test]
        fn counts_costs_usage_errors_pricing_serde_and_tool_calls_enforce_contracts(
            raw_tokens in any::<u64>(),
            raw_cost in any::<u64>(),
            base in 0u32..=1_000_000,
            extra in 1u32..=1_000,
            call_id in "[a-zA-Z0-9_-]{1,24}",
            tool_name in "[a-zA-Z0-9_-]{1,24}",
            arg_val in "[a-z0-9]{1,16}",
        ) {
            // TokenCount & CostMicros & MicrosPerMillionTokens defaults and clamping bounds.
            prop_assert_eq!(TokenCount::from_str("42").ok(), TokenCount::try_from_u64(42));
            prop_assert!(TokenCount::from_str("not-a-num").is_err());
            prop_assert_eq!(CostMicros::from_str("42").ok(), CostMicros::try_new(42).ok());
            prop_assert!(CostMicros::from_str("not-a-num").is_err());
            prop_assert_eq!(
                MicrosPerMillionTokens::from_str("42").ok(),
                MicrosPerMillionTokens::try_new(42).ok()
            );
            prop_assert!(MicrosPerMillionTokens::from_str("not-a-num").is_err());
            prop_assert!(serde_json::from_str::<ToolDefinitions>("123").is_err());
            prop_assert_eq!(TokenCount::default(), TokenCount::ZERO);
            prop_assert_eq!(CostMicros::default(), CostMicros::ZERO);
            prop_assert_eq!(MicrosPerMillionTokens::default(), MicrosPerMillionTokens::ZERO);
            prop_assert_eq!(TokenUsage::default(), TokenUsage::zero());
            prop_assert_eq!(TokenUsage::zero().cache_hit_permille(), 0);
            prop_assert_eq!(TokenCount::try_from_u64(raw_tokens).is_some(), raw_tokens <= MAX_TOKEN_COUNT);
            prop_assert_eq!(TokenCount::try_from_u64(u64::from(u32::MAX) + 1), None);
            prop_assert_eq!(
                TokenCount::saturating_from_u64(u64::from(u32::MAX) + 1).as_u64(),
                MAX_TOKEN_COUNT
            );
            prop_assert_eq!(
                TokenCount::saturating_from_u64(MAX_TOKEN_COUNT + 1).as_u64(),
                MAX_TOKEN_COUNT
            );
            prop_assert_eq!(
                CostMicros::saturating_from_u64(raw_cost).as_u64(),
                raw_cost.min(MAX_COST_MICROS)
            );
            prop_assert_eq!(
                CostMicros::saturating_from_u64(MAX_COST_MICROS + 1).as_u64(),
                MAX_COST_MICROS
            );

            // TokenUsage cross-field errors and Display formatting.
            let tc_lo = TokenCount::saturating_from_u64(u64::from(base));
            let tc_hi = TokenCount::saturating_from_u64(u64::from(base) + u64::from(extra));
            let cached_err = TokenUsage::try_new(tc_lo, tc_hi, TokenCount::ZERO, TokenCount::ZERO);
            prop_assert_eq!(
                cached_err,
                Err(TokenUsageError::CachedExceedsInput { cached: tc_hi.as_u64(), input: tc_lo.as_u64() })
            );
            if let Err(err) = cached_err {
                prop_assert!(err.to_string().contains("cached input tokens"));
            }
            let reason_err = TokenUsage::try_new(TokenCount::ZERO, TokenCount::ZERO, tc_lo, tc_hi);
            prop_assert_eq!(
                reason_err,
                Err(TokenUsageError::ReasoningExceedsOutput {
                    reasoning: tc_hi.as_u64(),
                    output: tc_lo.as_u64(),
                })
            );
            if let Err(err) = reason_err {
                prop_assert!(err.to_string().contains("reasoning tokens"));
            }

            // TokenPricing JSON round-trip and deny_unknown_fields.
            let rate = MicrosPerMillionTokens::try_new(base).unwrap_or(MicrosPerMillionTokens::ZERO);
            let pricing = TokenPricing::new(rate, rate, rate);
            if let Ok(encoded) = serde_json::to_string(&pricing) {
                let decoded: Result<TokenPricing, _> = serde_json::from_str(&encoded);
                prop_assert_eq!(decoded.ok(), Some(pricing));
            }
            let extra_pricing: Result<TokenPricing, _> = serde_json::from_str(
                r#"{"input_micros_per_million":0,"cached_input_micros_per_million":0,"output_micros_per_million":0,"extra":1}"#,
            );
            prop_assert!(extra_pricing.is_err(), "unknown field must fail TokenPricing decode");

            // ToolDefinition, ToolDefinitions, and ToolDefinitionsError contracts.
            prop_assert!(ToolDefinitions::default().is_empty());
            if let (Ok(tn), Ok(td)) = (
                ToolName::try_new(tool_name.clone()),
                ToolDescription::try_new(format!("desc {arg_val}")),
            ) {
                let def = ToolDefinition::new(tn, td, json!({"type": "object"}), true);
                let defs = ToolDefinitions::try_new(vec![def.clone()]);
                prop_assert!(defs.is_ok());
                if let Ok(defs) = defs {
                    prop_assert_eq!(defs.len(), 1);
                    prop_assert!(!defs.is_empty());
                    prop_assert_eq!(&defs.clone(), &defs);
                    if let Ok(encoded) = serde_json::to_string(&defs) {
                        let decoded: Result<ToolDefinitions, _> = serde_json::from_str(&encoded);
                        prop_assert_eq!(decoded.ok(), Some(defs));
                    }
                }
                let too_many = vec![def; MAX_TOOL_DEFINITIONS + 1];
                let over_err = ToolDefinitions::try_new(too_many.clone());
                prop_assert!(over_err.is_err());
                if let Err(err) = over_err {
                    prop_assert_eq!(&err.clone(), &err);
                    prop_assert!(err.to_string().contains("exceeds maximum"));
                }
                if let Ok(over_json) = serde_json::to_string(&too_many) {
                    prop_assert!(serde_json::from_str::<ToolDefinitions>(&over_json).is_err());
                }
            }

            // parse_tool_call_dto valid + all 4 fail-closed rejection classes.
            let ok_dto = ToolCallDto {
                call_id: call_id.clone(),
                name: tool_name.clone(),
                arguments: format!(r#"{{"k":"{arg_val}"}}"#),
            };
            let parsed = parse_tool_call_dto(&ok_dto);
            prop_assert!(parsed.is_ok());
            if let Ok(tc) = parsed {
                prop_assert_eq!(tc.call_id.as_str(), call_id.as_str());
                prop_assert_eq!(tc.name.as_str(), tool_name.as_str());
                prop_assert_eq!(tc.arguments, json!({"k": arg_val}));
            }
            let bad_id = parse_tool_call_dto(&ToolCallDto {
                call_id: String::new(),
                name: tool_name.clone(),
                arguments: "{}".to_owned(),
            });
            prop_assert!(matches!(bad_id, Err(ToolCallError::InvalidCallId(_))), "empty call_id");
            let bad_name = parse_tool_call_dto(&ToolCallDto {
                call_id: call_id.clone(),
                name: "bad name!".to_owned(),
                arguments: "{}".to_owned(),
            });
            prop_assert!(matches!(bad_name, Err(ToolCallError::InvalidToolName(_))), "bad tool name");
            let dup_args = parse_tool_call_dto(&ToolCallDto {
                call_id: call_id.clone(),
                name: tool_name.clone(),
                arguments: r#"{"a":1,"a":2}"#.to_owned(),
            });
            prop_assert!(matches!(dup_args, Err(ToolCallError::MalformedArguments(_))), "duplicate JSON key");
            prop_assert_eq!(
                parse_tool_call_dto(&ToolCallDto { call_id, name: tool_name, arguments: "[1,2]".to_owned() }),
                Err(ToolCallError::NonObjectArguments)
            );
        }
    }
}

mod token_pricing {
    use super::*;

    mod estimate_cost {
        use super::*;

        proptest! {
            #[test]
            fn higher_cache_hit_with_discounted_rate_never_increases_cost(
                input in 0u64..=10_000_000,
                cached_low in 0u64..=10_000_000,
                cached_high in 0u64..=10_000_000,
                output in 0u64..=10_000_000,
                input_rate in 0u32..=1_000_000_000,
                cached_rate in 0u32..=1_000_000_000,
                output_rate in 0u32..=1_000_000_000,
            ) {
                let lo = cached_low.min(cached_high).min(input);
                let hi = cached_low.max(cached_high).min(input);
                let eff_cached_rate = cached_rate.min(input_rate);

                let pricing = TokenPricing::new(
                    MicrosPerMillionTokens::try_new(input_rate).unwrap_or(MicrosPerMillionTokens::ZERO),
                    MicrosPerMillionTokens::try_new(eff_cached_rate).unwrap_or(MicrosPerMillionTokens::ZERO),
                    MicrosPerMillionTokens::try_new(output_rate).unwrap_or(MicrosPerMillionTokens::ZERO),
                );
                let low_usage = TokenUsage::try_new(
                    TokenCount::saturating_from_u64(input),
                    TokenCount::saturating_from_u64(lo),
                    TokenCount::saturating_from_u64(output),
                    TokenCount::ZERO,
                );
                let high_usage = TokenUsage::try_new(
                    TokenCount::saturating_from_u64(input),
                    TokenCount::saturating_from_u64(hi),
                    TokenCount::saturating_from_u64(output),
                    TokenCount::ZERO,
                );
                if let (Ok(u_lo), Ok(u_hi)) = (low_usage, high_usage) {
                    // Ceiling rounding on two separate components can add at most 1 micro-USD
                    // compared to a single component when uncached and cached are both non-zero.
                    prop_assert!(pricing.estimate_cost(u_hi).as_u64() <= pricing.estimate_cost(u_lo).as_u64().saturating_add(1));
                }
            }
        }
    }
}
