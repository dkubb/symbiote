use symbiote::TaskTimeout;

mod from_str {
    use super::TaskTimeout;

    #[test]
    fn normalizes_whole_units_and_preserves_exact_halves() {
        for (input, seconds, hard, soft) in [
            ("PT1S", 1, "PT1S", "PT0.5S"),
            ("PT0H01M01S", 61, "PT1M1S", "PT30.5S"),
            ("PT120S", 120, "PT2M", "PT1M"),
            ("PT20M30S", 1_230, "PT20M30S", "PT10M15S"),
            ("PT59M59S", 3_599, "PT59M59S", "PT29M59.5S"),
            ("PT60M", 3_600, "PT1H", "PT30M"),
            ("PT3600S", 3_600, "PT1H", "PT30M"),
            ("PT1H0M0S", 3_600, "PT1H", "PT30M"),
        ] {
            let timeout = input.parse::<TaskTimeout>().expect("valid task limit");
            assert_eq!(timeout.seconds().as_u16(), seconds);
            assert_eq!(timeout.soft_limit_ms(), u64::from(seconds) * 500);
            assert_eq!(timeout.to_string(), hard);
            assert_eq!(timeout.soft_limit().to_string(), soft);
            assert_eq!(hard.parse(), Ok(timeout));
        }
    }

    #[test]
    fn rejects_invalid_units_order_signs_and_totals_with_a_valid_example() {
        for input in [
            "",
            "PT",
            "P1H",
            "pt1h",
            "P1Y",
            "P1M",
            "P1W",
            "P1DT1S",
            "1H",
            "T1M",
            "PT0S",
            "PT0H0M0S",
            "PT0.5S",
            "PT1,5M",
            "-PT1M",
            "PT-1S",
            "PT+1S",
            "PT1M1H",
            "PT1M1M",
            "PT1S2M",
            "PT1",
            "PTH",
            "PT1S ",
            "pt1s",
            "PT1H1S",
            "PT3601S",
            "PT90M",
            "PT1H30M",
            "PT65536S",
            "PT65535H",
            "PT1H65535S",
            "PT1234567890123456789012345678901234567890S",
        ] {
            let error = input.parse::<TaskTimeout>().expect_err(input);
            assert!(error.contains("PT20M30S"), "{input}: {error}");
        }
    }
}

#[test]
fn propagates_write_errors_for_each_unit_and_half_seconds() {
    use std::io::Write as _;

    for raw in ["PT1H", "PT1M", "PT1S"] {
        let timeout = raw.parse::<TaskTimeout>().expect("valid limit");
        for size in 0..=2 {
            let mut buf = [0; 2];
            assert!(write!(&mut buf[..size], "{timeout}").is_err());
            assert!(write!(&mut buf[..size], "{}", timeout.soft_limit()).is_err());
        }
    }
}

mod persistence {
    use super::TaskTimeout;

    #[test]
    fn defaults_to_one_hour_and_stores_only_bounded_whole_seconds() {
        assert_eq!(TaskTimeout::default().to_string(), "PT1H");
        for seconds in [1, 3_600] {
            let raw = seconds.to_string();
            let timeout = serde_json::from_str::<TaskTimeout>(&raw).expect("whole seconds");
            assert_eq!(timeout.seconds().as_u16(), seconds);
            assert_eq!(TaskTimeout::from(timeout.seconds()), timeout);
            assert_eq!(serde_json::to_string(&timeout).expect("serialize"), raw);
        }
        for invalid in ["0", "-1", "3601", "1.5", "null", r#""PT1H""#] {
            assert!(serde_json::from_str::<TaskTimeout>(invalid).is_err());
        }
    }
}
