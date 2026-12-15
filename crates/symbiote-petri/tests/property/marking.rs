use alloc::vec::Vec;

use proptest::prelude::*;

use super::Marking;
use crate::id::PlaceId;

proptest! {
    #[test]
    fn push_is_order_independent_and_preserves_multiset(
        tokens in prop::collection::vec(0u16..=32, 0..=24),
    ) {
        let p1 = PlaceId::const_new::<1>();

        let mut forward = Marking::empty();
        for &tok in &tokens {
            forward.push(p1, tok);
        }

        let mut reversed = Marking::empty();
        for &tok in tokens.iter().rev() {
            reversed.push(p1, tok);
        }

        let mut expected: Vec<u16> = tokens;
        expected.sort_unstable();

        prop_assert_eq!(&forward, &reversed);
        prop_assert_eq!(forward.tokens_at(p1), expected.as_slice());

        if !expected.is_empty() {
            let mid = expected.len() / 2;
            let removed = forward.remove_at(p1, mid);
            let expected_removed = expected.remove(mid);
            prop_assert_eq!(removed, Some(expected_removed));
            prop_assert_eq!(forward.tokens_at(p1), expected.as_slice());
        }
    }
}
