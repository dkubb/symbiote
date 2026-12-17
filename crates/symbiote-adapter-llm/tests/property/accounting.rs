use proptest::prelude::*;

use super::{
    MAX_MICROS_PER_MILLION_TOKENS, MAX_TOKEN_COUNT, MicrosPerMillionTokens, TokenCount,
    TokenPricing, TokenUsage,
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
            }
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
                input_rate in 0u64..=MAX_MICROS_PER_MILLION_TOKENS,
                cached_rate in 0u64..=MAX_MICROS_PER_MILLION_TOKENS,
                output_rate in 0u64..=MAX_MICROS_PER_MILLION_TOKENS,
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
