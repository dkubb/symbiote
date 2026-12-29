use proptest::prelude::*;
use symbiote::TaskTimeout;

mod from_str {
    use core::fmt::Write as _;

    use super::*;

    proptest! {
        #[test]
        fn round_trips_whole_seconds_and_displays_exact_halves(
            seconds in prop_oneof![Just(1u16), Just(60), Just(3_600), 1u16..=3_600],
        ) {
            let timeout = format!("PT{seconds}S").parse::<TaskTimeout>().expect("valid timeout");
            let minutes = seconds / 60;
            let remainder = seconds % 60;
            let mixed = format!("PT0H{minutes}M{remainder}S");
            prop_assert_eq!(mixed.parse(), Ok(timeout));
            prop_assert_eq!(timeout.seconds().as_u16(), seconds);
            prop_assert_eq!(timeout.soft_limit_ms(), u64::from(seconds) * 500);
            let canonical = timeout.to_string();
            prop_assert_eq!(canonical.parse(), Ok(timeout));
            let expected = match (minutes, remainder) {
                (60, _) => "PT1H".to_owned(),
                (0, s) => format!("PT{s}S"),
                (m, 0) => format!("PT{m}M"),
                (m, s) => format!("PT{m}M{s}S"),
            };
            prop_assert_eq!(canonical, expected);
            let half = timeout.soft_limit().to_string();
            let whole = seconds / 2;
            let mut expected_half = String::from("PT");
            if whole >= 60 {
                write!(expected_half, "{}M", whole / 60).expect("minutes");
            }
            if seconds % 120 != 0 {
                write!(expected_half, "{}S", f64::from(seconds % 120) / 2.0).expect("seconds");
            }
            prop_assert_eq!(half, expected_half);
            prop_assert_eq!(TaskTimeout::from(timeout.seconds()), timeout);
            let wire = serde_json::to_string(&timeout).expect("serialize");
            prop_assert_eq!(&wire, &seconds.to_string());
            prop_assert_eq!(serde_json::from_str::<TaskTimeout>(&wire).ok(), Some(timeout));
            prop_assert_eq!(TaskTimeout::default().seconds().as_u16(), 3_600);
        }

        #[test]
        fn rejects_short_writes_of_either_limit(seconds in 1u16..=3600) {
            use std::io::Write as _;

            for seconds in [seconds, 1, 60, 3600] {
                let limit = format!("PT{seconds}S").parse::<TaskTimeout>().expect("valid limit");
                for size in 0..limit.to_string().len() {
                    let mut buf = vec![0; size];
                    prop_assert!(write!(buf.as_mut_slice(), "{limit}").is_err(), "short hard limit write");
                }
                for size in 0..limit.soft_limit().to_string().len() {
                    let mut buf = vec![0; size];
                    prop_assert!(write!(buf.as_mut_slice(), "{}", limit.soft_limit()).is_err(), "short soft limit write");
                }
            }
        }

        #[test]
        fn rejects_malformed_or_out_of_range_limits(
            seconds in 3_601u64..=u64::MAX,
            unit in "[YWD]",
            part in 1u16..=3_600,
        ) {
            for invalid in [
                format!("PT{seconds}S"), format!("PT{part}{unit}"), format!("P{part}M"),
                format!("PT{part}.5S"), format!("PT{part}M1H"), format!("PT-{part}S"),
                "PT0S".to_owned(), "PTH".to_owned(), "PT3601S".to_owned(),
                "PT65535H".to_owned(), "PT1H65535S".to_owned(),
            ] {
                let error = invalid.parse::<TaskTimeout>().expect_err("invalid timeout");
                prop_assert!(error.contains("PT20M30S"));
            }
            prop_assert!(serde_json::from_str::<TaskTimeout>(&seconds.to_string()).is_err());
        }
    }
}
