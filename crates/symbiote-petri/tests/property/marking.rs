use alloc::collections::BTreeSet;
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

        let mut forward = Marking::default();
        prop_assert_eq!(&forward, &Marking::<u16>::empty());
        prop_assert!(forward.is_empty());
        prop_assert_eq!(forward.remove_at(p1, 0), None);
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
        prop_assert_eq!(forward.count_at(p1), expected.len());
        prop_assert_eq!(forward.total_tokens(), expected.len());
        prop_assert_eq!(forward.is_empty(), expected.is_empty());
        prop_assert_eq!(forward.remove_at(p1, expected.len()), None);

        if let Some(&first) = expected.first() {
            let single = Marking::with_token(p1, first);
            prop_assert_eq!(single.total_tokens(), 1);
            prop_assert!(!single.is_empty());
            let mut draining = single;
            prop_assert_eq!(draining.remove_at(p1, 0), Some(first));
            prop_assert!(draining.is_empty());
        }

        if !expected.is_empty() {
            let mid = expected.len() / 2;
            let removed = forward.remove_at(p1, mid);
            let expected_removed = expected.remove(mid);
            prop_assert_eq!(removed, Some(expected_removed));
            prop_assert_eq!(forward.tokens_at(p1), expected.as_slice());
        }

        #[cfg(feature = "serde")]
        {
            let wire = serde_json::to_string(&forward);
            prop_assert!(wire.is_ok());
            if let Ok(wire) = wire {
                prop_assert_eq!(serde_json::from_str::<Marking<u16>>(&wire).ok(), Some(forward));
            }
            let non_map = r#"{"places": []}"#;
            prop_assert!(serde_json::from_str::<Marking<u16>>(non_map).is_err());
            let dup_place = r#"{"places": {"1": [1], "1": [2]}}"#;
            prop_assert!(serde_json::from_str::<Marking<u16>>(dup_place).is_err());
            let bad_entry = r#"{"places": {"1": "not-a-vec"}}"#;
            prop_assert!(serde_json::from_str::<Marking<u16>>(bad_entry).is_err());
            let unknown_field = r#"{"places": {}, "extra": 1}"#;
            prop_assert!(serde_json::from_str::<Marking<u16>>(unknown_field).is_err());
        }
    }

    #[test]
    fn without_removes_exactly_the_selected_tokens(
        tokens in prop::collection::vec((1u16..=3, 0u16..=8), 0..=24),
        picks in prop::collection::btree_set((1u16..=3, 0usize..24), 0..=12),
    ) {
        let mut marking = Marking::empty();
        for &(raw, token) in &tokens {
            let Some(place) = PlaceId::try_from_u16(raw) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid place id"));
            };
            marking.push(place, token);
        }
        let mut selected = BTreeSet::new();
        for &(raw, index) in &picks {
            let Some(place) = PlaceId::try_from_u16(raw) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid place id"));
            };
            let _ = selected.insert((place, index));
        }

        let rest = marking.without(&selected);

        let mut expected = Marking::empty();
        for (at, kept) in marking.places() {
            for (index, &token) in kept.iter().enumerate() {
                if !selected.contains(&(at, index)) {
                    expected.push(at, token);
                }
            }
        }
        prop_assert_eq!(rest, expected);
    }
}
