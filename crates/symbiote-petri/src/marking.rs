//! Non-FIFO colored `Marking` multiset mapping each `Place` to its unconsumed `Token`s.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use crate::id::PlaceId;

/// Current mapping from each `Place` to its canonical ascending multiset of unconsumed `Token`s.
///
/// Empty places are omitted and every occupied place keeps its tokens sorted in
/// ascending [`Ord`] order while preserving duplicates, so two markings with
/// identical token multisets always compare equal regardless of insertion order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Marking<T> {
    places: BTreeMap<PlaceId, Vec<T>>,
}

impl<T> Default for Marking<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T> Marking<T> {
    /// Create an empty `Marking` containing zero `Token`s.
    #[must_use]
    pub const fn empty() -> Self {
        Self { places: BTreeMap::new() }
    }

    /// Create a `Marking` containing one `Token` at `place`.
    #[must_use]
    pub fn with_token(place: PlaceId, token: T) -> Self {
        let mut places = BTreeMap::new();
        drop(places.insert(place, vec![token]));
        Self { places }
    }

    /// Remove and return the `Token` at `index` inside `place`, preserving canonical order of remaining items.
    ///
    /// Returns `None` when `place` has fewer than `index + 1` tokens.
    pub fn remove_at(&mut self, place: PlaceId, index: usize) -> Option<T> {
        let tokens = self.places.get_mut(&place)?;
        if index >= tokens.len() {
            return None;
        }
        let removed = tokens.remove(index);
        if tokens.is_empty() {
            drop(self.places.remove(&place));
        }
        Some(removed)
    }

    /// Return the slice of unconsumed `Token`s currently stored at `place` in canonical ascending order.
    #[must_use]
    pub fn tokens_at(&self, place: PlaceId) -> &[T] {
        self.places.get(&place).map_or(&[], Vec::as_slice)
    }

    /// Return the number of unconsumed `Token`s stored at `place`.
    #[must_use]
    pub fn count_at(&self, place: PlaceId) -> usize {
        self.tokens_at(place).len()
    }

    /// Return the total number of unconsumed `Token`s across all places.
    #[must_use]
    pub fn total_tokens(&self) -> usize {
        self.places.values().map(Vec::len).sum()
    }

    /// Return `true` when zero `Token`s remain in this `Marking`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.places.is_empty()
    }

    /// Iterate over every occupied `PlaceId` and its non-empty `Token` slice in ascending ID order.
    pub fn places(&self) -> impl Iterator<Item = (PlaceId, &[T])> {
        self.places.iter().map(|(&place, tokens)| (place, tokens.as_slice()))
    }
}

impl<T: Ord> Marking<T> {
    /// Insert one `Token` into `place` in canonical ascending order, preserving duplicates.
    pub fn push(&mut self, place: PlaceId, token: T) {
        let tokens = self.places.entry(place).or_default();
        let idx = tokens.partition_point(|existing| existing <= &token);
        tokens.insert(idx, token);
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMarking<T> {
    places: BTreeMap<PlaceId, Vec<T>>,
}

#[cfg(feature = "serde")]
impl<'de, T> serde::Deserialize<'de> for Marking<T>
where
    T: serde::Deserialize<'de> + Ord,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawMarking::<T>::deserialize(deserializer)?;
        let mut marking = Self::empty();
        for (place, tokens) in raw.places {
            for token in tokens {
                marking.push(place, token);
            }
        }
        Ok(marking)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use super::Marking;
    use crate::id::PlaceId;

    #[test]
    fn marking_supports_non_fifo_removal_and_canonical_equality() {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();

        let mut marking: Marking<u32> = Marking::default();
        assert!(marking.is_empty());
        assert_eq!(marking.total_tokens(), 0);
        assert_eq!(marking.count_at(p1), 0);
        let empty_slice: &[u32] = &[];
        assert_eq!(marking.tokens_at(p1), empty_slice);
        assert_eq!(marking.remove_at(p1, 0), None);

        marking.push(p1, 10);
        marking.push(p1, 20);
        marking.push(p1, 30);
        marking.push(p2, 99);

        assert!(!marking.is_empty());
        assert_eq!(marking.count_at(p1), 3);
        assert_eq!(marking.total_tokens(), 4);
        assert_eq!(marking.remove_at(p1, 3), None);
        assert_eq!(marking.remove_at(p1, 1), Some(20));
        assert_eq!(marking.tokens_at(p1), &[10, 30]);

        let occupied: Vec<(PlaceId, &[u32])> = marking.places().collect();
        assert_eq!(occupied, vec![(p1, &[10, 30][..]), (p2, &[99][..])]);

        assert_eq!(marking.remove_at(p1, 1), Some(30));
        assert_eq!(marking.remove_at(p1, 0), Some(10));
        assert_eq!(marking.remove_at(p2, 0), Some(99));
        assert_eq!(marking, Marking::empty());

        let single = Marking::with_token(p3, 7);
        assert_eq!(single.tokens_at(p3), &[7]);
    }

    #[test]
    fn marking_maintains_canonical_sorted_multiset_order_regardless_of_push_order() {
        let p1 = PlaceId::const_new::<1>();

        let mut lhs: Marking<u32> = Marking::empty();
        lhs.push(p1, 20);
        lhs.push(p1, 10);
        lhs.push(p1, 20);

        let mut rhs: Marking<u32> = Marking::empty();
        rhs.push(p1, 10);
        rhs.push(p1, 20);
        rhs.push(p1, 20);

        assert_eq!(lhs.tokens_at(p1), &[10, 20, 20]);
        assert_eq!(rhs.tokens_at(p1), &[10, 20, 20]);
        assert_eq!(lhs, rhs);

        assert_eq!(lhs.remove_at(p1, 1), Some(20));
        assert_eq!(lhs.tokens_at(p1), &[10, 20]);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn marking_deserialize_normalizes_order_and_drops_empty_places() {
        use serde::Deserialize;
        use serde::de::value::{Error as ValueError, MapDeserializer, SeqDeserializer};

        let p1 = PlaceId::const_new::<1>();
        let entries = vec![
            (1u16, SeqDeserializer::new(vec![30u32, 10, 20, 10].into_iter())),
            (2u16, SeqDeserializer::new(Vec::<u32>::new().into_iter())),
        ];
        let inner = MapDeserializer::<_, ValueError>::new(entries.into_iter());
        let outer = MapDeserializer::<_, ValueError>::new(core::iter::once(("places", inner)));

        let decoded = Marking::<u32>::deserialize(outer);
        let mut expected = Marking::empty();
        expected.push(p1, 10);
        expected.push(p1, 10);
        expected.push(p1, 20);
        expected.push(p1, 30);

        assert_eq!(decoded, Ok(expected));
        assert_eq!(
            decoded.as_ref().map(|marking| (marking.tokens_at(p1), marking.places().count())),
            Ok((&[10, 10, 20, 30][..], 1))
        );

        let bad_outer =
            MapDeserializer::<_, ValueError>::new(core::iter::once(("unknown_field", 1u32)));
        assert!(Marking::<u32>::deserialize(bad_outer).is_err());
    }
}

#[cfg(test)]
mod proptests {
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
}
