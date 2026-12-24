use core::str::FromStr;

use serde_json::json;

use super::{
    CostMicros, MAX_COST_MICROS, MAX_MICROS_PER_MILLION_TOKENS, MAX_TOKEN_COUNT,
    MAX_TOOL_DEFINITIONS, MicrosPerMillionTokens, TokenCount, TokenPricing, TokenUsage,
    TokenUsageError, ToolCallDto, ToolCallError, ToolCallId, ToolDefinition, ToolDefinitions,
    ToolDescription, ToolName, parse_tool_call_dto,
};

mod token_count {
    use super::*;

    #[test]
    fn enforces_bounds_default_and_saturating_addition() {
        assert_eq!(TokenCount::default(), TokenCount::ZERO);
        assert_eq!(TokenCount::ZERO.as_u64(), 0);
        assert_eq!(TokenCount::saturating_from_u64(42).as_u64(), 42);
        assert_eq!(TokenCount::saturating_from_u64(MAX_TOKEN_COUNT + 5).as_u64(), MAX_TOKEN_COUNT);
        assert_eq!(TokenCount::saturating_from_u64(u64::MAX).as_u64(), MAX_TOKEN_COUNT);
        assert_eq!(TokenCount::try_from_u64(42).map(TokenCount::as_u32), Some(42));
        assert_eq!(TokenCount::try_from_u64(MAX_TOKEN_COUNT + 1), None);
        assert_eq!(TokenCount::try_from_u64(u64::from(u32::MAX) + 1), None);

        let a = TokenCount::const_new::<100>();
        let b = TokenCount::const_new::<250>();
        assert_eq!(a.saturating_add(b).as_u64(), 350);

        let high = TokenCount::const_new::<1_000_000_000>();
        assert_eq!(high.saturating_add(b).as_u64(), MAX_TOKEN_COUNT);
        assert!(TokenCount::try_new(1_000_000_001).is_err());
        assert_eq!(TokenCount::ZERO.to_string(), "0");
        assert_eq!(TokenCount::from_str("42").map(TokenCount::into_inner), Ok(42));
        assert!(TokenCount::from_str("not-a-num").is_err());
        assert_eq!(TokenCount::try_from(7u32).map(TokenCount::as_u64), Ok(7));
        assert!(serde_json::to_string(&TokenCount::ZERO).is_ok());
        assert!(serde_json::from_str::<TokenCount>("42").is_ok());
        assert!(serde_json::from_str::<TokenCount>("\"bad\"").is_err());
        assert!(serde_json::from_str::<TokenCount>("999999999999").is_err());
        assert!(schemars::schema_for!(TokenCount).as_object().is_some());
    }
}

mod token_usage_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let variants = [
            TokenUsageError::CachedExceedsInput { cached: 20, input: 10 },
            TokenUsageError::ReasoningExceedsOutput { reasoning: 50, output: 10 },
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod token_usage {
    use super::*;

    #[test]
    fn enforces_invariants_cache_ratio_and_saturating_accumulation() {
        let zero = TokenUsage::default();
        assert_eq!(zero, TokenUsage::zero());
        assert_eq!(zero.input_tokens().as_u64(), 0);
        assert_eq!(zero.cached_input_tokens().as_u64(), 0);
        assert_eq!(zero.uncached_input_tokens().as_u64(), 0);
        assert_eq!(zero.output_tokens().as_u64(), 0);
        assert_eq!(zero.reasoning_tokens().as_u64(), 0);
        assert_eq!(zero.total_tokens().as_u64(), 0);
        assert_eq!(zero.cache_hit_permille(), 0);

        let valid = TokenUsage::try_new(
            TokenCount::const_new::<1_000>(),
            TokenCount::const_new::<750>(),
            TokenCount::const_new::<400>(),
            TokenCount::const_new::<120>(),
        );
        assert!(valid.is_ok());
        if let Ok(usage) = valid {
            assert_eq!(usage.input_tokens().as_u64(), 1_000);
            assert_eq!(usage.cached_input_tokens().as_u64(), 750);
            assert_eq!(usage.uncached_input_tokens().as_u64(), 250);
            assert_eq!(usage.output_tokens().as_u64(), 400);
            assert_eq!(usage.reasoning_tokens().as_u64(), 120);
            assert_eq!(usage.total_tokens().as_u64(), 1_400);
            assert_eq!(usage.cache_hit_permille(), 750);

            let doubled = usage.saturating_add(usage);
            assert_eq!(doubled.input_tokens().as_u64(), 2_000);
            assert_eq!(doubled.cached_input_tokens().as_u64(), 1_500);
            assert_eq!(doubled.output_tokens().as_u64(), 800);
            assert_eq!(doubled.reasoning_tokens().as_u64(), 240);
        }

        let max = TokenCount::const_new::<1_000_000_000>();
        let full = TokenUsage::try_new(max, TokenCount::ZERO, TokenCount::ZERO, TokenCount::ZERO);
        let more = TokenUsage::try_new(
            TokenCount::const_new::<9>(),
            TokenCount::const_new::<4>(),
            TokenCount::const_new::<3>(),
            TokenCount::const_new::<2>(),
        );
        let total = full.and_then(|sum| more.map(|usage| sum.saturating_add(usage)));
        assert_eq!(
            total.map(|usage| [
                usage.input_tokens().as_u64(),
                usage.cached_input_tokens().as_u64(),
                usage.output_tokens().as_u64(),
                usage.reasoning_tokens().as_u64(),
            ]),
            Ok([1_000_000_000, 4, 3, 2])
        );

        assert_eq!(
            TokenUsage::try_new(
                TokenCount::const_new::<10>(),
                TokenCount::const_new::<11>(),
                TokenCount::ZERO,
                TokenCount::ZERO,
            ),
            Err(TokenUsageError::CachedExceedsInput { cached: 11, input: 10 })
        );
        assert_eq!(
            TokenUsage::try_new(
                TokenCount::const_new::<10>(),
                TokenCount::const_new::<5>(),
                TokenCount::const_new::<20>(),
                TokenCount::const_new::<21>(),
            ),
            Err(TokenUsageError::ReasoningExceedsOutput { reasoning: 21, output: 20 })
        );
    }
}

mod cost_micros {
    use super::*;

    #[test]
    fn enforces_bounds_default_and_saturating_addition() {
        assert_eq!(CostMicros::default(), CostMicros::ZERO);
        assert_eq!(CostMicros::ZERO.as_u64(), 0);
        assert_eq!(CostMicros::saturating_from_u64(500).as_u64(), 500);
        assert_eq!(CostMicros::saturating_from_u64(MAX_COST_MICROS + 1).as_u64(), MAX_COST_MICROS);

        let a = CostMicros::const_new::<1_250>();
        let b = CostMicros::const_new::<750>();
        assert_eq!(a.saturating_add(b).as_u64(), 2_000);

        let max = CostMicros::const_new::<MAX_COST_MICROS>();
        assert_eq!(max.saturating_add(a).as_u64(), MAX_COST_MICROS);
        assert!(CostMicros::try_new(MAX_COST_MICROS + 1).is_err());
        assert_eq!(CostMicros::ZERO.to_string(), "0");
        assert_eq!(CostMicros::from_str("500").map(CostMicros::into_inner), Ok(500));
        assert!(CostMicros::from_str("not-a-num").is_err());
        assert_eq!(CostMicros::try_from(9u64).map(CostMicros::as_u64), Ok(9));
        assert!(serde_json::to_string(&CostMicros::ZERO).is_ok());
        assert!(serde_json::from_str::<CostMicros>("500").is_ok());
        assert!(serde_json::from_str::<CostMicros>("\"bad\"").is_err());
        assert!(serde_json::from_str::<CostMicros>("999999999999999").is_err());
        assert!(schemars::schema_for!(CostMicros).as_object().is_some());
    }
}

mod micros_per_million_tokens {
    use super::*;

    #[test]
    fn enforces_bounds_and_default() {
        assert_eq!(MicrosPerMillionTokens::default(), MicrosPerMillionTokens::ZERO);
        assert_eq!(MicrosPerMillionTokens::ZERO.as_u64(), 0);
        assert_eq!(
            MicrosPerMillionTokens::const_new::<1_000_000_000>().as_u64(),
            MAX_MICROS_PER_MILLION_TOKENS
        );
        assert_eq!(MicrosPerMillionTokens::const_new::<1_000_000_000>().as_u32(), 1_000_000_000);
        assert!(MicrosPerMillionTokens::try_new(1_000_000_001).is_err());
        assert_eq!(MicrosPerMillionTokens::ZERO.to_string(), "0");
        assert_eq!(
            MicrosPerMillionTokens::from_str("100").map(MicrosPerMillionTokens::into_inner),
            Ok(100)
        );
        assert!(MicrosPerMillionTokens::from_str("not-a-num").is_err());
        assert_eq!(
            MicrosPerMillionTokens::try_from(11u32).map(MicrosPerMillionTokens::as_u64),
            Ok(11)
        );
        assert!(serde_json::to_string(&MicrosPerMillionTokens::ZERO).is_ok());
        assert!(serde_json::from_str::<MicrosPerMillionTokens>("100").is_ok());
        assert!(serde_json::from_str::<MicrosPerMillionTokens>("\"bad\"").is_err());
        assert!(serde_json::from_str::<MicrosPerMillionTokens>("999999999999").is_err());
        assert!(schemars::schema_for!(MicrosPerMillionTokens).as_object().is_some());
    }
}

mod token_pricing {
    use super::*;

    mod estimate_cost {
        use super::*;

        #[test]
        fn computes_ceiling_micro_usd_and_reflects_cache_discount() {
            // $2.50 / 1M uncached input, $0.25 / 1M cached input, $10.00 / 1M output.
            let pricing = TokenPricing::new(
                MicrosPerMillionTokens::const_new::<2_500_000>(),
                MicrosPerMillionTokens::const_new::<250_000>(),
                MicrosPerMillionTokens::const_new::<10_000_000>(),
            );

            let serialized = serde_json::to_string(&pricing).ok();
            let round_tripped =
                serialized.as_deref().and_then(|s| serde_json::from_str::<TokenPricing>(s).ok());
            assert_eq!(round_tripped, Some(pricing));

            assert_eq!(pricing.estimate_cost(TokenUsage::zero()), CostMicros::ZERO);

            let uncached = TokenUsage::try_new(
                TokenCount::const_new::<1_000_000>(),
                TokenCount::ZERO,
                TokenCount::const_new::<500_000>(),
                TokenCount::ZERO,
            );
            let cached = TokenUsage::try_new(
                TokenCount::const_new::<1_000_000>(),
                TokenCount::const_new::<800_000>(),
                TokenCount::const_new::<500_000>(),
                TokenCount::ZERO,
            );
            if let (Ok(u), Ok(c)) = (uncached, cached) {
                // Uncached: $2.50 + $5.00 = $7.50 = 7_500_000 micros.
                assert_eq!(pricing.estimate_cost(u).as_u64(), 7_500_000);
                // Cached: 200k * $2.50/M ($0.50) + 800k * $0.25/M ($0.20) + 500k * $10/M ($5.00) = 5_700_000 micros.
                assert_eq!(pricing.estimate_cost(c).as_u64(), 5_700_000);
                assert!(pricing.estimate_cost(c) < pricing.estimate_cost(u));
            }
        }

        #[test]
        fn rounds_each_component_up_and_stops_at_the_maximum() {
            let one = MicrosPerMillionTokens::const_new::<1>();
            let top = MicrosPerMillionTokens::const_new::<1_000_000_000>();
            let small = TokenUsage::try_new(
                TokenCount::const_new::<2>(),
                TokenCount::const_new::<1>(),
                TokenCount::const_new::<1>(),
                TokenCount::ZERO,
            );
            assert_eq!(
                small.map(|usage| TokenPricing::new(one, one, one).estimate_cost(usage).as_u64()),
                Ok(3)
            );
            let large = TokenUsage::try_new(
                TokenCount::const_new::<600_000_000>(),
                TokenCount::ZERO,
                TokenCount::const_new::<600_000_000>(),
                TokenCount::ZERO,
            );
            assert_eq!(
                large.map(|usage| TokenPricing::new(top, top, top).estimate_cost(usage).as_u64()),
                Ok(MAX_COST_MICROS)
            );
        }
    }
}

mod tool_definitions {
    use super::*;

    fn sample_tool(name: &str) -> Option<ToolDefinition> {
        ToolName::try_new(name.to_owned())
            .ok()
            .zip(ToolDescription::try_new("Run structured check.".to_owned()).ok())
            .map(|(tool_name, desc)| {
                ToolDefinition::new(tool_name, desc, json!({"type": "object"}), true)
            })
    }

    #[test]
    fn enforces_max_bound_serde_and_deref() {
        let empty = ToolDefinitions::default();
        assert_eq!(empty, ToolDefinitions::empty());
        assert!(empty.is_empty());

        if let Some(tool) = sample_tool("run_check") {
            let valid = ToolDefinitions::try_new(vec![tool.clone()]);
            assert!(valid.is_ok());
            if let Ok(defs) = valid {
                assert_eq!(defs.len(), 1);
                assert_eq!(defs.as_slice().len(), 1);
                assert_eq!(defs.clone(), defs);
                let encoded = serde_json::to_string(&defs).ok();
                let decoded = encoded
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<ToolDefinitions>(s).ok());
                assert_eq!(decoded, Some(defs));
            }

            let oversized = vec![tool; MAX_TOOL_DEFINITIONS + 1];
            let err = ToolDefinitions::try_new(oversized.clone());
            assert!(err.is_err());
            if let Err(e) = err {
                assert_eq!(e.clone(), e);
                assert!(e.to_string().contains("exceeds maximum"));
                let dyn_err: &dyn core::error::Error = &e;
                assert_eq!(dyn_err.to_string(), e.to_string());
            }

            let oversized_json = serde_json::to_string(&oversized).ok();
            assert!(
                oversized_json
                    .as_deref()
                    .is_some_and(|s| serde_json::from_str::<ToolDefinitions>(s).is_err())
            );
            assert!(serde_json::from_str::<ToolDefinitions>("123").is_err());
        } else {
            assert!(sample_tool("run_check").is_some());
        }
    }
}

mod tool_call_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let variants = [
            ToolCallError::InvalidCallId("empty".to_owned()),
            ToolCallError::InvalidToolName("bad".to_owned()),
            ToolCallError::MalformedArguments("eof".to_owned()),
            ToolCallError::NonObjectArguments,
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod parse_tool_call_dto {
    use super::*;

    #[test]
    fn validates_identifiers_and_rejects_malformed_duplicate_or_non_object_arguments() {
        let valid_dto = ToolCallDto {
            call_id: "  call_abc123  ".to_owned(),
            name: "  run_check-1  ".to_owned(),
            arguments: r#"{"path":"src/lib.rs","strict":true}"#.to_owned(),
        };
        let parsed = parse_tool_call_dto(&valid_dto);
        assert!(parsed.is_ok());
        if let Ok(call) = parsed {
            assert_eq!(call.call_id.as_str(), "call_abc123");
            assert_eq!(call.name.as_str(), "run_check-1");
            assert_eq!(call.arguments, json!({"path": "src/lib.rs", "strict": true}));
            assert_eq!(ToolCallId::try_new("call_abc123".to_owned()).ok(), Some(call.call_id));
        }

        let bad_id = ToolCallDto {
            call_id: "bad\nid".to_owned(),
            name: "run_check".to_owned(),
            arguments: "{}".to_owned(),
        };
        assert!(matches!(parse_tool_call_dto(&bad_id), Err(ToolCallError::InvalidCallId(_))));

        let bad_name = ToolCallDto {
            call_id: "call_1".to_owned(),
            name: "bad tool!".to_owned(),
            arguments: "{}".to_owned(),
        };
        assert!(matches!(parse_tool_call_dto(&bad_name), Err(ToolCallError::InvalidToolName(_))));

        let malformed = ToolCallDto {
            call_id: "call_1".to_owned(),
            name: "run_check".to_owned(),
            arguments: "{not json".to_owned(),
        };
        assert!(matches!(
            parse_tool_call_dto(&malformed),
            Err(ToolCallError::MalformedArguments(_))
        ));

        let duplicate_keys = ToolCallDto {
            call_id: "call_1".to_owned(),
            name: "run_check".to_owned(),
            arguments: r#"{"k":1,"k":2}"#.to_owned(),
        };
        assert!(matches!(
            parse_tool_call_dto(&duplicate_keys),
            Err(ToolCallError::MalformedArguments(_))
        ));

        let non_object = ToolCallDto {
            call_id: "call_1".to_owned(),
            name: "run_check".to_owned(),
            arguments: "[1, 2, 3]".to_owned(),
        };
        assert_eq!(parse_tool_call_dto(&non_object), Err(ToolCallError::NonObjectArguments));
        assert!(schemars::schema_for!(ToolName).as_object().is_some());
        assert!(schemars::schema_for!(ToolDescription).as_object().is_some());
        assert!(schemars::schema_for!(ToolCallId).as_object().is_some());
        assert!(serde_json::from_str::<ToolName>("\"bad name!\"").is_err());
        assert!(serde_json::from_str::<ToolName>("123").is_err());
        assert!(serde_json::from_str::<ToolDescription>("\"\"").is_err());
        assert!(serde_json::from_str::<ToolDescription>("123").is_err());
        assert!(serde_json::from_str::<ToolCallId>("\"call_1\"").is_ok());
        assert!(serde_json::from_str::<ToolCallId>("\"\"").is_err());
        assert!(serde_json::from_str::<ToolCallId>("123").is_err());
        assert!(serde_json::from_str::<TokenPricing>("{}").is_err());
    }
}
