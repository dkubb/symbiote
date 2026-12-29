mod accepts_chunk {
    use proptest::prelude::*;
    use symbiote_adapter_cli::worker_log::accepts_chunk;

    proptest! {
        #[test]
        fn warns_only_when_the_chunk_crosses_the_threshold(
            distance in 1usize..8192,
            extra in 0usize..8192,
        ) {
            let before = 20_971_520 - distance;
            for offset in [0, extra] {
                let mut warnings = Vec::new();
                prop_assert!(accepts_chunk(0, 8192, &mut warnings));
                prop_assert!(accepts_chunk(8192, before - 8192, &mut warnings));
                prop_assert!(warnings.is_empty());
                prop_assert!(accepts_chunk(before, distance + offset, &mut warnings));
                prop_assert!(accepts_chunk(20_971_520 + offset, 1, &mut warnings));
                prop_assert!(!accepts_chunk(41_943_040, distance, &mut warnings));
                prop_assert_eq!(
                    warnings.as_slice(),
                    b"warning: Codex worker log reached 20971520 bytes (limit 41943040 bytes)\n"
                );
            }
        }

        #[test]
        fn accepts_exactly_the_remaining_budget(
            remaining in 1usize..=8192,
            excess in 1usize..=8192,
        ) {
            let mut warnings = Vec::new();
            let before = 41_943_040 - remaining;
            prop_assert!(accepts_chunk(before, remaining, &mut warnings));
            prop_assert!(!accepts_chunk(before, remaining + excess, &mut warnings));
            prop_assert!(warnings.is_empty());
        }
    }
}
