//! Non-FIFO colored `Marking` multiset mapping each `Place` to its unconsumed `Token`s.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;

use crate::id::PlaceId;

/// Current mapping from each `Place` to its canonical ascending multiset of unconsumed `Token`s.
///
/// Empty places are omitted and every occupied place keeps its tokens sorted in
/// ascending [`Ord`] order while preserving duplicates, so two markings with
/// identical token multisets always compare equal regardless of insertion order.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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

impl<T: Clone> Marking<T> {
    /// Return a copy without the `Token`s at `selected`, each named by its `Place` and its
    /// index in this `Marking`.
    ///
    /// All indices refer to `self`, so selection order cannot shift later indices.
    /// A selection naming no `Token` has no effect.
    #[must_use]
    pub fn without(&self, selected: &BTreeSet<(PlaceId, usize)>) -> Self {
        let mut places = BTreeMap::new();
        for (&place, tokens) in &self.places {
            let kept: Vec<T> = tokens
                .iter()
                .enumerate()
                .filter(|&(index, _)| !selected.contains(&(place, index)))
                .map(|(_, token)| token.clone())
                .collect();
            if !kept.is_empty() {
                drop(places.insert(place, kept));
            }
        }
        Self { places }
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
fn deserialize_unique_places<'de, D, T>(
    deserializer: D,
) -> Result<BTreeMap<PlaceId, Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct UniquePlacesVisitor<T>(core::marker::PhantomData<T>);

    impl<'de, T> serde::de::Visitor<'de> for UniquePlacesVisitor<T>
    where
        T: serde::Deserialize<'de>,
    {
        type Value = BTreeMap<PlaceId, Vec<T>>;

        fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            formatter.write_str("a map of unique PlaceId keys to token lists")
        }

        fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let mut places = BTreeMap::new();
            while let Some((place, tokens)) = access.next_entry::<PlaceId, Vec<T>>()? {
                if places.insert(place, tokens).is_some() {
                    return Err(serde::de::Error::custom(alloc::format!(
                        "duplicate place key {place} in marking"
                    )));
                }
            }
            Ok(places)
        }
    }

    deserializer.deserialize_map(UniquePlacesVisitor(core::marker::PhantomData))
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "T: serde::Deserialize<'de>"))]
struct RawMarking<T> {
    #[serde(deserialize_with = "deserialize_unique_places")]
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
#[path = "../tests/unit/marking.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/marking.rs"]
mod proptests;
