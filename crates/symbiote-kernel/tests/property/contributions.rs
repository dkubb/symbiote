use proptest::prelude::*;
use symbiote_context::{Context, ContextError, ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_event_log::EventId;

use super::VerifiedContributions;

proptest! {
    #[test]
    fn try_join_enforces_store_witness_dedup_and_item_limit(
        a_len in 1usize..=8,
        b_len in 1usize..=8,
    ) {
        let mut store = ContextStore::<u8>::new();
        let mut other_store = ContextStore::<u8>::new();
        let ctx_a = Context::try_new(vec![1u8; a_len]).ok();
        let ctx_b = Context::try_new(vec![2u8; b_len]).ok();
        let ctx_full = Context::try_new(vec![3u8; MAX_CONTEXT_ITEMS]).ok();
        let ev1 = EventId::try_new(1, 1).ok();
        let ev2 = EventId::try_new(1, 2).ok();
        let ev3 = EventId::try_new(1, 3).ok();
        if let (Some(ctx_a), Some(ctx_b), Some(ctx_full), Some(ev1), Some(ev2), Some(ev3)) =
            (ctx_a, ctx_b, ctx_full, ev1, ev2, ev3)
            && let (Ok(id_a), Ok(id_b), Ok(id_full), Ok(other_id)) = (
                store.intern(ctx_a.clone()),
                store.intern(ctx_b),
                store.intern(ctx_full),
                other_store.intern(ctx_a),
            )
        {
            let part_a = VerifiedContributions::empty(&store).with(ev1, id_a, 0).cache();
            let part_b = VerifiedContributions::empty(&store).with(ev2, id_b, 0).cache();
            let part_full = VerifiedContributions::empty(&store).with(ev3, id_full, 0).cache();
            let foreign = VerifiedContributions::empty(&other_store).with(ev1, other_id, 0).cache();

            // Valid join deduplicates repeated event and preserves item count.
            let joined = VerifiedContributions::try_join(&store, &[&part_a, &part_b, &part_a]);
            prop_assert!(matches!(joined, Ok(Some(_))));
            if let Ok(Some(verified)) = joined {
                let total: usize = verified.slices().iter().map(|s| s.len()).sum();
                prop_assert_eq!(total, a_len + b_len);
            }

            // Foreign store witness returns Ok(None).
            let mismatched = VerifiedContributions::try_join(&store, &[&part_a, &foreign]);
            prop_assert!(matches!(mismatched, Ok(None)));

            // Combined length exceeding MAX_CONTEXT_ITEMS returns Err(ContextError::LimitExceeded).
            let overflow = VerifiedContributions::try_join(&store, &[&part_full, &part_a]);
            prop_assert!(matches!(overflow, Err(ContextError::LimitExceeded)));
        }
    }
}
