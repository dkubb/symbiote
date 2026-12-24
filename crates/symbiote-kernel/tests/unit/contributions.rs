use symbiote_context::{Context, ContextError, ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_event_log::EventId;

use super::VerifiedContributions;

#[test]
fn cached_contributions_open_only_for_the_same_or_an_extended_store() {
    let checked = (|| -> Option<()> {
        let mut store = ContextStore::<u8>::new();
        let context_id = store.intern(Context::try_new(vec![1, 2, 3]).ok()?).ok()?;
        let event_id = EventId::try_new(1, 1).ok()?;
        let cached = VerifiedContributions::empty(&store).with(event_id, context_id, 1).cache();
        assert_eq!(cached.for_store(&store)?.slices(), [&[2, 3]]);

        // Another store with the same id, but with other items.
        let mut other = ContextStore::<u8>::new();
        assert_eq!(other.intern(Context::try_new(vec![7, 8, 9]).ok()?).ok()?, context_id);
        assert!(cached.for_store(&other).is_none());
        let foreign = VerifiedContributions::empty(&other).with(event_id, context_id, 1).cache();
        for parts in [[&cached, &foreign], [&foreign, &cached]] {
            assert!(matches!(VerifiedContributions::try_join(&store, &parts), Ok(None)));
        }

        let mut extended = store.clone();
        for longer in [&mut store, &mut extended] {
            let _ = longer.intern(Context::try_singleton(4).ok()?).ok()?;
            assert_eq!(cached.for_store(longer)?.slices(), [&[2, 3]]);
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn an_event_without_new_items_adds_no_contribution() {
    let checked = (|| -> Option<()> {
        let mut store = ContextStore::<u8>::new();
        let context_id = store.intern(Context::try_new(vec![1, 2]).ok()?).ok()?;
        let event_id = EventId::try_new(1, 1).ok()?;
        for start in [2, 3] {
            let before = VerifiedContributions::empty(&store).with(event_id, context_id, 1);
            let entries = before.entries.clone();
            let same = before.with(EventId::try_new(1, 2).ok()?, context_id, start);
            assert_eq!(same.entries, entries);
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn joined_contributions_keep_port_order_and_take_each_event_once() {
    let checked = (|| -> Option<()> {
        let mut store = ContextStore::<u8>::new();
        let one = store.intern(Context::try_new(vec![1]).ok()?).ok()?;
        let two = store.intern(Context::try_new(vec![1, 2]).ok()?).ok()?;
        let three = store.intern(Context::try_new(vec![1, 3]).ok()?).ok()?;
        let event = |producer, seq| EventId::try_new(producer, seq).ok();
        let root = || Some(VerifiedContributions::empty(&store).with(event(1, 1)?, one, 0));

        // Events (1, 2) and (2, 2) share a number, and (2, 2) and (2, 3) add the same items.
        let left = root()?.with(event(2, 2)?, three, 1).cache();
        let right = root()?.with(event(1, 2)?, two, 1).with(event(2, 3)?, three, 1).cache();
        let joined = VerifiedContributions::try_join(&store, &[&left, &right]).ok()??;
        assert_eq!(joined.slices(), [&[1], &[3], &[2], &[3]]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn try_join_rejects_contributions_exceeding_max_context_items() {
    let checked = (|| -> Option<()> {
        let mut store = ContextStore::<u8>::new();
        let full = store.intern(Context::try_new(vec![1; MAX_CONTEXT_ITEMS]).ok()?).ok()?;
        let one = store.intern(Context::try_singleton(2).ok()?).ok()?;
        let e1 = EventId::try_new(1, 1).ok()?;
        let e2 = EventId::try_new(1, 2).ok()?;
        let left = VerifiedContributions::empty(&store).with(e1, full, 0).cache();
        let right = VerifiedContributions::empty(&store).with(e2, one, 0).cache();
        let err = VerifiedContributions::try_join(&store, &[&left, &right]).err()?;
        assert_eq!(err, ContextError::LimitExceeded);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
