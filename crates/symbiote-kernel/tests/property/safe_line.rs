use proptest::prelude::*;
use symbiote_kernel::{is_safe_unicode_line, is_safe_unicode_line_bytes};

mod test_support {
    pub(super) fn oracle_is_safe_unicode_scalar(ch: char) -> bool {
        !ch.is_control()
            && !matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    }

    pub(super) fn oracle_is_safe_unicode_line_bytes(bytes: &[u8]) -> bool {
        core::str::from_utf8(bytes).is_ok_and(|s| s.chars().all(oracle_is_safe_unicode_scalar))
    }
}

use test_support::{oracle_is_safe_unicode_line_bytes, oracle_is_safe_unicode_scalar};

mod is_safe_unicode_line_bytes {
    use super::*;

    proptest! {
        #[test]
        fn matches_utf8_and_scalar_oracle_on_arbitrary_bytes_and_boundaries(
            raw in prop::collection::vec(any::<u8>(), 0..=16),
            unicode in any::<String>(),
            boundary_idx in 0usize..64,
        ) {
            prop_assert_eq!(
                is_safe_unicode_line_bytes(&raw),
                oracle_is_safe_unicode_line_bytes(&raw)
            );
            prop_assert_eq!(
                is_safe_unicode_line_bytes(unicode.as_bytes()),
                oracle_is_safe_unicode_line_bytes(unicode.as_bytes())
            );
            let boundaries: &[&[u8]] = &[
                b"",
                b" ",
                b"~",
                &[0x00],
                &[0x1F],
                &[0x7F],
                &[0x0A, 0x80],
                &[0x7F, 0x80],
                &[0x80],
                &[0xC0, 0xAF],
                &[0xC1, 0xBF],
                &[0xC2],
                &[b'a', 0xC3],
                &[0xC3, 0x7F],
                &[0xC3, 0xC0],
                &[0xC2, 0x80],
                &[0xC2, 0x85],
                &[0xC2, 0x9F],
                &[0xC2, 0xA0],
                &[0xC3, 0x80],
                &[0xC3, 0x9C],
                &[0xC3, 0xBF],
                &[0xD8, 0x9B],
                &[0xD8, 0x9C],
                &[0xD8, 0x9D],
                &[0xDF, 0xBF],
                &[0xE0],
                &[0xE0, 0xA0],
                &[b'a', 0xE2, 0x80],
                &[0xE1, 0x7F, 0x80],
                &[0xE1, 0xC0, 0x80],
                &[0xE1, 0x80, 0x7F],
                &[0xE1, 0x80, 0xC0],
                &[0xE0, 0x9F, 0xBF],
                &[0xE0, 0xA0, 0x80],
                &[0xE1, 0x80, 0x80],
                &[0xE2, 0x80, 0x8D],
                &[0xE2, 0x80, 0x8E],
                &[0xE2, 0x80, 0x8F],
                &[0xE2, 0x80, 0x90],
                &[0xE2, 0x80, 0xA7],
                &[0xE2, 0x80, 0xA8],
                &[0xE2, 0x80, 0xAE],
                &[0xE2, 0x80, 0xAF],
                &[0xE2, 0x81, 0xA5],
                &[0xE2, 0x81, 0xA6],
                &[0xE2, 0x81, 0xA9],
                &[0xE2, 0x81, 0xAA],
                &[0xE2, 0x82, 0x8E],
                &[0xE2, 0x82, 0xA6],
                &[0xE3, 0x80, 0x8E],
                &[0xE3, 0x81, 0xA6],
                &[0xEC, 0xA0, 0x80],
                &[0xED, 0x9F, 0xBF],
                &[0xED, 0xA0, 0x80],
                &[0xED, 0xBF, 0xBF],
                &[0xEE, 0x80, 0x80],
                &[0xEF, 0xBF, 0xBF],
                &[0xF0],
                &[0xF0, 0x90],
                &[0xF0, 0x90, 0x80],
                &[b'a', 0xF0, 0x90, 0x80],
                &[0xF0, 0x7F, 0x80, 0x80],
                &[0xF0, 0x90, 0x7F, 0x80],
                &[0xF0, 0x90, 0x80, 0x7F],
                &[0xF0, 0x90, 0x80, 0xC0],
                &[0xF0, 0x8F, 0xBF, 0xBF],
                &[0xF0, 0x90, 0x80, 0x80],
                &[0xF1, 0x80, 0x80, 0x80],
                &[0xF3, 0x90, 0x80, 0x80],
                &[0xF4, 0x8F, 0xBF, 0xBF],
                &[0xF4, 0x90, 0x80, 0x80],
                &[0xF5, 0x80, 0x80, 0x80],
                &[0xF8],
            ];
            for sample in boundaries {
                prop_assert_eq!(
                    is_safe_unicode_line_bytes(sample),
                    oracle_is_safe_unicode_line_bytes(sample)
                );
            }
            let pick = boundaries[boundary_idx % boundaries.len()];
            prop_assert_eq!(
                is_safe_unicode_line_bytes(pick),
                oracle_is_safe_unicode_line_bytes(pick)
            );
        }
    }
}

mod is_safe_unicode_line {
    use super::*;

    proptest! {
        #[test]
        fn matches_char_oracle_on_arbitrary_strings_and_all_unsafe_classes(
            s in any::<String>(),
            ch in any::<char>(),
        ) {
            prop_assert_eq!(is_safe_unicode_line(&s), s.chars().all(oracle_is_safe_unicode_scalar));
            let single = format!("{ch}");
            prop_assert_eq!(is_safe_unicode_line(&single), oracle_is_safe_unicode_scalar(ch));
            for forbidden in [
                '\0', '\t', '\n', '\r', '\x1f', '\x7f', '\u{0080}', '\u{0085}', '\u{009f}',
                '\u{061c}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}', '\u{202a}', '\u{202e}',
                '\u{2066}', '\u{2069}',
            ] {
                let bad = format!("a{forbidden}b");
                prop_assert!(!is_safe_unicode_line(&bad));
            }
            prop_assert!(is_safe_unicode_line("Größe prüfen — 日本語 😀"));
        }
    }
}
