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

    let non_map_places = MapDeserializer::<_, ValueError>::new(core::iter::once(("places", 1u32)));
    assert!(Marking::<u32>::deserialize(non_map_places).is_err());
}

#[cfg(feature = "serde")]
#[test]
fn marking_deserialize_rejects_duplicate_place_keys_and_preserves_multiplicity() {
    use alloc::string::ToString;

    use serde::Deserialize;
    use serde::de::value::{Error as ValueError, MapDeserializer, SeqDeserializer};

    let p1 = PlaceId::const_new::<1>();

    let dup_erase = vec![
        (1u16, SeqDeserializer::new(vec![7u8].into_iter())),
        (1u16, SeqDeserializer::new(Vec::<u8>::new().into_iter())),
    ];
    let outer_erase = MapDeserializer::<_, ValueError>::new(core::iter::once((
        "places",
        MapDeserializer::<_, ValueError>::new(dup_erase.into_iter()),
    )));
    let err_erase = Marking::<u8>::deserialize(outer_erase);
    assert!(err_erase.is_err());
    assert!(err_erase.err().is_some_and(|e| e.to_string().contains("duplicate place key")));

    let dup_override = vec![
        (1u16, SeqDeserializer::new(Vec::<u8>::new().into_iter())),
        (1u16, SeqDeserializer::new(vec![7u8].into_iter())),
    ];
    let outer_override = MapDeserializer::<_, ValueError>::new(core::iter::once((
        "places",
        MapDeserializer::<_, ValueError>::new(dup_override.into_iter()),
    )));
    assert!(Marking::<u8>::deserialize(outer_override).is_err());

    let distinct = vec![
        (1u16, SeqDeserializer::new(vec![7u8].into_iter())),
        (2u16, SeqDeserializer::new(Vec::<u8>::new().into_iter())),
    ];
    let outer_distinct = MapDeserializer::<_, ValueError>::new(core::iter::once((
        "places",
        MapDeserializer::<_, ValueError>::new(distinct.into_iter()),
    )));
    let decoded_distinct = Marking::<u8>::deserialize(outer_distinct);
    assert_eq!(decoded_distinct, Ok(Marking::with_token(p1, 7u8)));

    let multiplicity = vec![(1u16, SeqDeserializer::new(vec![7u8, 7u8].into_iter()))];
    let outer_mult = MapDeserializer::<_, ValueError>::new(core::iter::once((
        "places",
        MapDeserializer::<_, ValueError>::new(multiplicity.into_iter()),
    )));
    let mut expected_mult = Marking::empty();
    expected_mult.push(p1, 7u8);
    expected_mult.push(p1, 7u8);
    assert_eq!(Marking::<u8>::deserialize(outer_mult), Ok(expected_mult));

    let bad_entry = vec![(0u16, SeqDeserializer::new(Vec::<u8>::new().into_iter()))];
    let outer_bad_entry = MapDeserializer::<_, ValueError>::new(core::iter::once((
        "places",
        MapDeserializer::<_, ValueError>::new(bad_entry.into_iter()),
    )));
    assert!(Marking::<u8>::deserialize(outer_bad_entry).is_err());
}

#[test]
fn without_takes_every_index_from_the_original_marking() {
    let (p1, p2) = (PlaceId::const_new::<1>(), PlaceId::const_new::<2>());
    let mut marking: Marking<u32> = Marking::empty();
    for token in [10, 20, 30] {
        marking.push(p1, token);
    }
    marking.push(p2, 98);
    marking.push(p2, 99);

    let rest = marking.without(&[(p1, 0), (p1, 1), (p2, 1), (p2, 2)].into());

    assert_eq!(rest.places().collect::<Vec<_>>(), [(p1, &[30][..]), (p2, &[98][..])]);
}
