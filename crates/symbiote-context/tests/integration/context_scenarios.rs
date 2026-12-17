//! Executable integration scenarios bound 1:1 to `spec/features/context.feature`.

#![forbid(unsafe_code)]

use core::hash::{Hash, Hasher};

use symbiote_context::{
    Context, ContextError, ContextId, ContextItemBytes, ContextStore, ContextStoreError,
    EffectiveInput, MAX_CONTEXT_ITEMS, MAX_CONTEXT_STORE_ENTRIES, MAX_CONTEXT_TOTAL_BYTES,
    common_prefix_len,
};

/// Bound to `spec/features/context.feature` (`@CTX-001`).
#[test]
fn ctx_001_context_id_accepts_valid_identifiers() {
    let min = core::num::NonZeroU64::new(1).map(ContextId::try_new);
    assert_eq!(min.and_then(Result::ok).map(ContextId::as_u64), Some(1));

    let max = core::num::NonZeroU64::new(9_223_372_036_854_775_807).map(ContextId::try_new);
    assert_eq!(
        max.and_then(Result::ok).map(|id| id.as_inner().get()),
        Some(9_223_372_036_854_775_807)
    );
}

/// Bound to `spec/features/context.feature` (`@CTX-002`).
#[test]
fn ctx_002_context_id_rejects_out_of_range_identifiers() {
    assert_eq!(ContextId::try_from_u64(0), None);
    assert!(
        core::num::NonZeroU64::new(9_223_372_036_854_775_808)
            .is_some_and(|nz| ContextId::try_new(nz).is_err())
    );
    assert!(core::num::NonZeroU64::new(u64::MAX).is_some_and(|nz| ContextId::try_new(nz).is_err()));
}

/// Bound to `spec/features/context.feature` (`@CTX-003`).
#[test]
fn ctx_003_empty_context_has_zero_items() {
    let ctx: Context<u64> = Context::empty();
    assert_eq!(ctx.len(), 0);
    assert!(ctx.is_empty());
    assert_eq!(ctx.items(), &[] as &[u64]);
    assert_eq!(Context::<u64>::default(), ctx);
}

/// Bound to `spec/features/context.feature` (`@CTX-004`).
#[test]
fn ctx_004_context_accepts_up_to_max_items() {
    let raw: Vec<usize> = (0..MAX_CONTEXT_ITEMS).collect();
    let ctx = Context::try_new(raw.clone());
    assert_eq!(ctx.as_ref().map(Context::len), Ok(MAX_CONTEXT_ITEMS));
    assert_eq!(ctx.as_ref().map(Context::is_empty), Ok(false));
    assert_eq!(ctx.as_ref().map(Context::items), Ok(raw.as_slice()));
}

/// Bound to `spec/features/context.feature` (`@CTX-005`).
#[test]
fn ctx_005_context_rejects_above_max_items() {
    let raw: Vec<usize> = (0..=MAX_CONTEXT_ITEMS).collect();
    assert_eq!(Context::try_new(raw), Err(ContextError::LimitExceeded));
}

/// Bound to `spec/features/context.feature` (`@CTX-006`).
#[test]
fn ctx_006_context_extend_appends_immutably() {
    let base = Context::try_new(vec![1_u64, 2]);
    let expected = Context::try_new(vec![1_u64, 2, 3, 4]);
    assert_eq!(base.as_ref().map(|ctx| ctx.extend(&[3, 4])), Ok(expected));
    assert_eq!(base.as_ref().map(Context::items), Ok(&[1_u64, 2][..]));
}

/// Bound to `spec/features/context.feature` (`@CTX-007`).
#[test]
fn ctx_007_context_extend_rejects_overflow_above_max() {
    let base = Context::try_new(vec![7_u64; MAX_CONTEXT_ITEMS - 1]);
    assert_eq!(base.as_ref().map(|ctx| ctx.extend(&[1, 2])), Ok(Err(ContextError::LimitExceeded)));
    assert_eq!(
        base.as_ref().map(|ctx| ctx.extend(&[1]).map(|c| c.len())),
        Ok(Ok(MAX_CONTEXT_ITEMS))
    );
}

/// Bound to `spec/features/context.feature` (`@CTX-008`).
#[test]
fn ctx_008_common_prefix_len_finds_maximal_shared_prefix() {
    let empty: &[&[u64]] = &[];
    assert_eq!(common_prefix_len(empty), 0);
    assert_eq!(common_prefix_len(&[&[1_u64, 2, 3][..]]), 3);
    assert_eq!(common_prefix_len(&[&[1_u64, 2, 3][..], &[1, 2, 4][..], &[1, 2, 5, 6][..]]), 2);
    assert_eq!(common_prefix_len(&[&[1_u64, 2, 3][..], &[1, 2][..]]), 2);
    assert_eq!(common_prefix_len(&[&[1_u64, 2][..], &[3, 4][..]]), 0);
}

/// Bound to `spec/features/context.feature` (`@CTX-009`).
#[test]
fn ctx_009_join_rejects_empty_input_slice() {
    let empty: &[&Context<u64>] = &[];
    assert_eq!(Context::join(empty), Err(ContextError::EmptyJoin));
}

/// Bound to `spec/features/context.feature` (`@CTX-010`).
#[test]
fn ctx_010_join_singleton_is_identity() {
    let single = Context::try_new(vec![1_u64, 2, 3]);
    assert_eq!(single.as_ref().map(|ctx| Context::join(&[ctx])), Ok(single.clone()));
}

/// Bound to `spec/features/context.feature` (`@CTX-011`).
#[test]
fn ctx_011_join_deduplicates_longest_common_prefix() {
    let left = Context::try_new(vec![1_u64, 2, 3]);
    let right = Context::try_new(vec![1_u64, 2, 4]);
    let expected = Context::try_new(vec![1_u64, 2, 3, 4]);
    assert_eq!(
        left.as_ref().ok().zip(right.as_ref().ok()).map(|(l, r)| Context::join(&[l, r])),
        Some(expected)
    );
}

/// Bound to `spec/features/context.feature` (`@CTX-012`).
#[test]
fn ctx_012_join_preserves_declared_port_order() {
    let a = Context::try_new(vec![1_u64, 2]);
    let b = Context::try_new(vec![1_u64, 3]);
    let ab = Context::try_new(vec![1_u64, 2, 3]);
    let ba = Context::try_new(vec![1_u64, 3, 2]);
    assert_eq!(
        a.as_ref().ok().zip(b.as_ref().ok()).map(|(lhs, rhs)| Context::join(&[lhs, rhs])),
        Some(ab)
    );
    assert_eq!(
        b.as_ref().ok().zip(a.as_ref().ok()).map(|(lhs, rhs)| Context::join(&[lhs, rhs])),
        Some(ba)
    );
}

/// Bound to `spec/features/context.feature` (`@CTX-013`).
#[test]
fn ctx_013_join_rejects_combined_length_above_max() {
    let a = Context::try_new(vec![1_u64; 200]);
    let b = Context::try_new(vec![2_u64; 100]);
    assert_eq!(
        a.as_ref().ok().zip(b.as_ref().ok()).map(|(lhs, rhs)| Context::join(&[lhs, rhs])),
        Some(Err(ContextError::LimitExceeded))
    );
}

/// Bound to `spec/features/context.feature` (`@CTX-014`).
#[test]
fn ctx_014_effective_input_equal_when_capability_and_context_match() {
    #[derive(Default)]
    struct SumHasher(u64);
    impl Hasher for SumHasher {
        fn finish(&self) -> u64 {
            self.0
        }
        fn write(&mut self, bytes: &[u8]) {
            for &b in bytes {
                self.0 = self.0.wrapping_mul(31).wrapping_add(u64::from(b));
            }
        }
    }

    let ctx_a = Context::try_new(vec![1_u64, 2]);
    let ctx_b = Context::try_new(vec![1_u64, 2]);
    let pair = ctx_a.ok().zip(ctx_b.ok()).map(|(a, b)| {
        let key_a = EffectiveInput::new("summarize", a);
        let key_b = EffectiveInput::new("summarize", b);
        assert_eq!(key_a, key_b);
        assert_eq!(key_a.capability(), &"summarize");
        assert_eq!(key_a.context().items(), &[1, 2]);

        let mut h_a = SumHasher::default();
        key_a.hash(&mut h_a);
        let mut h_b = SumHasher::default();
        key_b.hash(&mut h_b);
        assert_eq!(h_a.finish(), h_b.finish());

        let (cap, ctx) = key_a.into_parts();
        assert_eq!(cap, "summarize");
        assert_eq!(ctx.items(), &[1, 2]);
    });
    assert_eq!(pair, Some(()));
}

/// Bound to `spec/features/context.feature` (`@CTX-015`).
#[test]
fn ctx_015_effective_input_differs_when_capability_or_context_differs() {
    let ctx_a = Context::try_new(vec![1_u64, 2]);
    let ctx_b = Context::try_new(vec![1_u64, 3]);
    let checked = ctx_a.ok().zip(ctx_b.ok()).map(|(a, b)| {
        let base = EffectiveInput::new("summarize", a.clone());
        let other_cap = EffectiveInput::new("translate", a);
        let other_ctx = EffectiveInput::new("summarize", b);
        assert_ne!(base, other_cap);
        assert_ne!(base, other_ctx);
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/context.feature` (`@CTX-016`).
#[test]
fn ctx_016_context_store_allocates_and_deduplicates_deterministically() {
    let mut store: ContextStore<u64> = ContextStore::default();
    assert!(store.is_empty());
    assert_eq!(store.len(), 0);
    assert_eq!(store.get(ContextId::const_new::<1>()), None);

    let a = Context::try_new(vec![1_u64, 2]);
    let b = Context::try_new(vec![1_u64, 3]);
    let checked = a.ok().zip(b.ok()).map(|(ctx_a, ctx_b)| {
        assert_eq!(store.find_id(&ctx_a), None);
        let id1 = store.intern(ctx_a.clone());
        let id2 = store.intern(ctx_b.clone());
        let id1_again = store.intern(ctx_a.clone());

        assert_eq!(id1, Ok(ContextId::const_new::<1>()));
        assert_eq!(id2, Ok(ContextId::const_new::<2>()));
        assert_eq!(id1_again, id1);
        assert_eq!(store.len(), 2);
        assert!(!store.is_empty());
        assert_eq!(store.get(ContextId::const_new::<1>()), Some(&ctx_a));
        assert_eq!(store.get(ContextId::const_new::<2>()), Some(&ctx_b));
        assert_eq!(store.find_id(&ctx_b), Some(ContextId::const_new::<2>()));
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/context.feature` (`@CTX-017`).
#[test]
fn ctx_017_context_store_rejects_new_entries_when_id_range_exhausted() {
    let max_id = ContextId::const_new::<9_223_372_036_854_775_807>();
    let mut store: ContextStore<u64> = ContextStore::with_start_id(max_id);
    let a = Context::try_new(vec![1_u64]);
    let b = Context::try_new(vec![2_u64]);
    let checked = a.ok().zip(b.ok()).map(|(ctx_a, ctx_b)| {
        assert_eq!(store.intern(ctx_a.clone()), Ok(max_id));
        assert_eq!(store.intern(ctx_a), Ok(max_id));
        assert_eq!(store.intern(ctx_b), Err(ContextError::LimitExceeded));
        assert_eq!(store.len(), 1);
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/context.feature` (`@CTX-018`).
#[test]
fn ctx_018_context_store_enforces_entry_cap_and_resolves_hash_collisions() {
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CollidingItem(u64);

    impl Hash for CollidingItem {
        fn hash<H: Hasher>(&self, state: &mut H) {
            state.write_u8(0);
        }
    }

    impl ContextItemBytes for CollidingItem {
        fn context_item_bytes(&self) -> usize {
            core::mem::size_of::<u64>()
        }

        fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
            sink(&self.0.to_le_bytes());
        }
    }

    // 1. Hash collisions in one bucket disambiguate cleanly by exact Eq.
    let collision_checked = (|| -> Option<()> {
        let mut col_store: ContextStore<CollidingItem> = ContextStore::new();
        let a = Context::try_new(vec![CollidingItem(1)]).ok()?;
        let b = Context::try_new(vec![CollidingItem(2)]).ok()?;
        let id_a = col_store.intern(a.clone()).ok()?;
        let id_b = col_store.intern(b.clone()).ok()?;
        assert_ne!(id_a, id_b);
        assert_eq!(col_store.find_id(&a), Some(id_a));
        assert_eq!(col_store.find_id(&b), Some(id_b));
        assert_eq!(col_store.intern(b.clone()), Ok(id_b));

        let restored = ContextStore::from_entries([(id_b, b), (id_a, a)]).ok()?;
        assert_eq!(restored, col_store);
        Some(())
    })();
    assert_eq!(collision_checked, Some(()));

    // 2. Real MAX_CONTEXT_STORE_ENTRIES (65_537) cap interns fast via hash index,
    // still deduplicates existing entries at cap, and rejects the 65_538th distinct entry.
    let cap_checked = (|| -> Option<()> {
        let mut store: ContextStore<usize> = ContextStore::new();
        for i in 0..MAX_CONTEXT_STORE_ENTRIES {
            let ctx = Context::try_new(vec![i]).ok()?;
            let expected_id = ContextId::try_from_u64((i + 1) as u64)?;
            assert_eq!(store.intern(ctx), Ok(expected_id));
        }
        assert_eq!(store.len(), MAX_CONTEXT_STORE_ENTRIES);
        // Existing entry deduplicates even at full store capacity.
        assert_eq!(store.intern(Context::try_new(vec![0]).ok()?), Ok(ContextId::const_new::<1>()));
        // New entry past capacity fails closed with StoreCapacityExceeded.
        assert_eq!(
            store.intern(Context::try_new(vec![MAX_CONTEXT_STORE_ENTRIES]).ok()?),
            Err(ContextError::StoreCapacityExceeded)
        );
        // Restoring MAX_CONTEXT_STORE_ENTRIES + 1 entries fails closed with CapacityExceeded.
        let mut oversized = store.entries();
        let extra_id = ContextId::try_from_u64((MAX_CONTEXT_STORE_ENTRIES + 1) as u64)?;
        oversized.push((extra_id, Context::try_new(vec![MAX_CONTEXT_STORE_ENTRIES]).ok()?));
        let err = ContextStore::from_entries(oversized);
        assert_eq!(
            err,
            Err(ContextStoreError::CapacityExceeded {
                count: MAX_CONTEXT_STORE_ENTRIES + 1,
                max: MAX_CONTEXT_STORE_ENTRIES,
            })
        );
        if let Err(display_err) = err {
            assert!(display_err.to_string().contains("exceeds maximum"));
        }
        Some(())
    })();
    assert_eq!(cap_checked, Some(()));
}

/// Bound to `spec/features/context.feature` (`@CTX-019`).
#[test]
fn ctx_019_context_store_enforces_max_context_total_bytes() {
    let checked = (|| -> Option<()> {
        let mut store: ContextStore<String> = ContextStore::new();
        let exact = Context::try_new(vec!["a".repeat(MAX_CONTEXT_TOTAL_BYTES)]).ok()?;
        let id = store.intern(exact.clone()).ok()?;
        assert_eq!(id, ContextId::const_new::<1>());
        assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));

        let oversized =
            Context::try_new(vec!["a".repeat(MAX_CONTEXT_TOTAL_BYTES), "b".into()]).ok()?;
        let mut persist_called = false;
        let interned = store.intern_with_persist(oversized.clone(), |_, _| {
            persist_called = true;
            Ok::<(), ()>(())
        });
        assert_eq!(interned, Ok(Err(ContextError::ByteLimitExceeded)));
        assert!(!persist_called);
        assert_eq!(store.len(), 1);
        assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));

        let restore_err = ContextStore::from_entries([(ContextId::const_new::<1>(), oversized)]);
        assert_eq!(
            restore_err,
            Err(ContextStoreError::ByteLimitExceeded {
                id: ContextId::const_new::<1>(),
                actual: MAX_CONTEXT_TOTAL_BYTES + 1,
                max: MAX_CONTEXT_TOTAL_BYTES,
            })
        );
        if let Err(display_err) = restore_err {
            assert!(display_err.to_string().contains("payload size"));
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
