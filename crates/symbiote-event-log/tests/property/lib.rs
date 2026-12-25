use proptest::prelude::*;

use super::{LocalSeq, ProducerId};

proptest! {
    #[test]
    fn producer_id_round_trips_nonzero_u16(raw in 1u16..=u16::MAX) {
        prop_assert_eq!(ProducerId::try_from_u16(raw).map(ProducerId::as_u16), Some(raw));
    }

    #[test]
    fn local_seq_round_trips_positive_i64_range(raw in 1u64..=9_223_372_036_854_775_807u64) {
        prop_assert_eq!(LocalSeq::try_from_u64(raw).map(LocalSeq::as_u64), Some(raw));
    }
}
