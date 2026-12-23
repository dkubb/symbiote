use symbiote_event_log::{EventCapacity, EventId};

use super::{NoFreshPlace, RejectedReasons};

/// Why [`add`] stored nothing.
#[derive(Debug, PartialEq, Eq)]
enum NotAdded {
    NoPlace(NoFreshPlace),
    TooLong(usize),
}

fn add(list: &mut RejectedReasons, id: EventId, reason: &str) -> Result<(), NotAdded> {
    let place = list.fresh(id).map_err(NotAdded::NoPlace)?;
    place.reserve(reason.to_owned()).map_err(NotAdded::TooLong)?.commit();
    Ok(())
}

fn ids() -> Option<[EventId; 4]> {
    let id = |producer, seq| EventId::try_new(producer, seq).ok();
    Some([id(9, 2)?, id(9, 1)?, id(1, 9)?, id(2, 2)?])
}

#[test]
fn total_counts_utf8_bytes_and_the_cap_is_inclusive() {
    let checked = ids().map(|[a, b, c, d]| {
        let mut list = RejectedReasons::with_limits(EventCapacity::MAX, 6);
        assert_eq!(add(&mut list, a, "é€"), Ok(()));
        assert_eq!(list.total_bytes, 5);
        assert_eq!(add(&mut list, b, "ab"), Err(NotAdded::TooLong(6)));
        assert_eq!(list.total_bytes, 5);
        assert_eq!(add(&mut list, b, "a"), Ok(()));
        assert_eq!(add(&mut list, c, ""), Ok(()));
        assert_eq!(add(&mut list, d, "b"), Err(NotAdded::TooLong(6)));
        assert_eq!(list.total_bytes, 6);
        assert_eq!(
            list.entries().as_slice(),
            &[(a, "é€".to_owned()), (b, "a".to_owned()), (c, String::new())]
        );
        assert_eq!(list.clone(), list);
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn an_identifier_gets_one_place_and_the_count_cap_is_inclusive() {
    let checked = ids().map(|[a, b, c, d]| {
        let mut list = RejectedReasons::with_limits(EventCapacity::const_new::<3>(), 6);
        for id in [a, b, c] {
            assert!(!list.contains(id));
            assert_eq!(add(&mut list, id, ""), Ok(()));
            assert!(list.contains(id));
        }
        // A listed identifier is reported as listed even when the list is full.
        assert_eq!(add(&mut list, b, ""), Err(NotAdded::NoPlace(NoFreshPlace::Listed)));
        assert_eq!(add(&mut list, d, ""), Err(NotAdded::NoPlace(NoFreshPlace::Full)));
        assert!(!list.contains(d));
        assert_eq!((list.entries().len(), list.index.len()), (3, 3));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn dropping_a_place_or_a_slot_changes_nothing() {
    let checked = ids().map(|[a, ..]| {
        let mut list = RejectedReasons::with_limits(EventCapacity::MAX, 6);
        let untouched = list.clone();
        assert!(list.fresh(a).is_ok());
        assert_eq!(list, untouched);
        assert!(list.fresh(a).is_ok_and(|place| place.reserve("abc".to_owned()).is_ok()));
        assert_eq!(list, untouched);
    });
    assert_eq!(checked, Some(()));
}
