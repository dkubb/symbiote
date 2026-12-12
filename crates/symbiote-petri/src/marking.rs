//! Non-FIFO colored `Marking` multiset mapping each `Place` to its unconsumed `Token`s.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::id::PlaceId;

/// Current mapping from each `Place` to its ordered list of unconsumed `Token`s.
///
/// Empty places are omitted so two markings with identical token lists always
/// compare equal.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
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
        let mut marking = Self::empty();
        marking.push(place, token);
        marking
    }

    /// Append one `Token` to `place`.
    pub fn push(&mut self, place: PlaceId, token: T) {
        self.places.entry(place).or_default().push(token);
    }

    /// Remove and return the `Token` at `index` inside `place`, preserving order of remaining items.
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

    /// Return the slice of unconsumed `Token`s currently stored at `place`.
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
}
