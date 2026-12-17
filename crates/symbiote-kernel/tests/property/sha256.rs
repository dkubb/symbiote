use core::fmt::Write as _;

use proptest::prelude::*;

use super::{constant_time_eq_bytes, sha256, sha256_hex};

mod sha256 {
    use super::*;

    proptest! {
        #[test]
        fn formats_as_exact_64_byte_big_endian_hex_and_avalanche_separates_single_bit_flips(
            bytes in prop::collection::vec(any::<u8>(), 0..=256),
            bit_idx in 0usize..=7,
        ) {
            let raw = sha256(&bytes);
            let mut formatted = String::with_capacity(64);
            for byte in raw {
                let _ = write!(formatted, "{byte:02x}");
            }
            prop_assert_eq!(formatted, sha256_hex(&bytes));

            let mut mutated = bytes;
            if let Some(first) = mutated.first_mut() {
                *first ^= 1u8 << bit_idx;
            } else {
                mutated.push(1u8 << bit_idx);
            }
            prop_assert_ne!(raw, sha256(&mutated));
        }
    }
}

mod sha256_hex {
    use super::*;

    proptest! {
        #[test]
        fn always_produces_64_lowercase_hex_bytes_deterministically(
            bytes in prop::collection::vec(any::<u8>(), 0..=256)
        ) {
            let hex = sha256_hex(&bytes);
            prop_assert_eq!(hex.len(), 64);
            prop_assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            prop_assert_eq!(hex, sha256_hex(&bytes));
        }
    }
}

proptest! {
    #[test]
    fn constant_time_eq_matches_slice_equality(
        lhs in prop::collection::vec(any::<u8>(), 0..=64),
        rhs in prop::collection::vec(any::<u8>(), 0..=64),
    ) {
        prop_assert_eq!(constant_time_eq_bytes(&lhs, &rhs), lhs == rhs);
        prop_assert!(constant_time_eq_bytes(&lhs, &lhs));
    }
}
