mod accepts_chunk {
    use symbiote_adapter_cli::worker_log::accepts_chunk;

    #[test]
    fn warns_once_at_the_first_byte_that_reaches_twenty_mib() {
        let mut warnings = Vec::new();
        assert!(accepts_chunk(0, 20_971_519, &mut warnings));
        assert_eq!(warnings, b"");
        assert!(accepts_chunk(20_971_519, 1, &mut warnings));
        assert_eq!(
            warnings,
            b"warning: Codex worker log reached 20971520 bytes (limit 41943040 bytes)\n"
        );
        let first = warnings.clone();
        assert!(accepts_chunk(20_971_520, 20_971_520, &mut warnings));
        assert!(!accepts_chunk(41_943_040, 1, &mut warnings));
        assert_eq!(warnings, first);
    }

    #[test]
    fn accepts_the_last_byte_and_rejects_a_chunk_one_byte_too_long() {
        let mut warnings = Vec::new();
        assert!(accepts_chunk(41_943_039, 1, &mut warnings));
        assert!(!accepts_chunk(41_943_039, 2, &mut warnings));
        assert_eq!(warnings, b"");
    }
}
