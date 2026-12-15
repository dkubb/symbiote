use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

#[cfg(feature = "proptest")]
use proptest::prelude::*;

use super::{
    Context, ContextError, ContextId, ContextItemBytes, ContextStore, ContextStoreError,
    EffectiveInput, MAX_CONTEXT_ITEMS, MAX_CONTEXT_STORE_ENTRIES, MAX_CONTEXT_TOTAL_BYTES,
    check_slices_byte_limit, common_prefix_len,
};

/// Bound to `spec/features/context.feature` (`@CTX-001`).
#[test]
fn ctx_001_context_id_accepts_valid_identifiers() {
    let min = ContextId::try_new(1);
    assert!(min.is_ok());
    assert_eq!(min.map(ContextId::into_inner), Ok(1));

    let max = ContextId::try_new(9_223_372_036_854_775_807);
    assert!(max.is_ok());
    assert_eq!(max.map(|id| *id.as_inner()), Ok(9_223_372_036_854_775_807));
}

/// Bound to `spec/features/context.feature` (`@CTX-002`).
#[test]
fn ctx_002_context_id_rejects_out_of_range_identifiers() {
    assert!(ContextId::try_new(0).is_err());
    assert!(ContextId::try_new(9_223_372_036_854_775_808).is_err());
    assert!(ContextId::try_new(u64::MAX).is_err());
}

#[test]
fn context_id_const_new_ordering_and_parsing() {
    let first = ContextId::const_new::<1>();
    let second = ContextId::const_new::<2>();
    assert!(first < second);
    assert_eq!(first.to_string(), "1");
    assert_eq!(second.to_string(), "2");
    assert_eq!("42".parse::<ContextId>().ok(), ContextId::try_new(42).ok());
    assert!("0".parse::<ContextId>().is_err());
    assert!("not-a-number".parse::<ContextId>().is_err());
}

#[test]
fn context_error_closed_set_round_trip_and_display() {
    assert_eq!(
        ContextError::members(),
        &[
            ContextError::EmptyJoin,
            ContextError::LimitExceeded,
            ContextError::StoreCapacityExceeded,
            ContextError::ByteLimitExceeded,
        ]
    );
    for &err in ContextError::members() {
        assert_eq!(ContextError::parse(err.as_str()), Ok(err));
        assert_eq!(err.to_string(), err.as_str());
    }
    assert!(ContextError::parse("unknown").is_err());
}

#[test]
fn context_item_bytes_and_check_byte_limit_enforce_bound() {
    struct SyntheticBytes(usize);

    impl ContextItemBytes for SyntheticBytes {
        fn context_item_bytes(&self) -> usize {
            self.0
        }
    }

    let checked = (|| -> Option<()> {
        assert_eq!("abc".context_item_bytes(), 3);
        assert_eq!(alloc::string::String::from("hello").context_item_bytes(), 5);
        assert_eq!(vec![1u8, 2, 3, 4].context_item_bytes(), 4);
        assert_eq!(alloc::boxed::Box::<str>::from("xy").context_item_bytes(), 2);
        assert_eq!(alloc::borrow::Cow::Borrowed("abcd").context_item_bytes(), 4);
        assert_eq!(Some("z").context_item_bytes(), 1);
        assert_eq!(None::<&str>.context_item_bytes(), 0);
        assert_eq!(42u64.context_item_bytes(), 8);
        assert_eq!(().context_item_bytes(), 0);

        let exact = Context::try_new(vec![
            SyntheticBytes(MAX_CONTEXT_TOTAL_BYTES - 10),
            SyntheticBytes(10),
        ])
        .ok()?;
        assert_eq!(exact.total_payload_bytes(), MAX_CONTEXT_TOTAL_BYTES);
        assert_eq!(exact.check_byte_limit(), Ok(MAX_CONTEXT_TOTAL_BYTES));

        let over_by_one =
            Context::try_new(vec![SyntheticBytes(MAX_CONTEXT_TOTAL_BYTES), SyntheticBytes(1)])
                .ok()?;
        assert_eq!(over_by_one.total_payload_bytes(), MAX_CONTEXT_TOTAL_BYTES + 1);
        assert_eq!(over_by_one.check_byte_limit(), Err(ContextError::ByteLimitExceeded));

        let saturating =
            Context::try_new(vec![SyntheticBytes(usize::MAX), SyntheticBytes(usize::MAX)]).ok()?;
        assert_eq!(saturating.total_payload_bytes(), usize::MAX);
        assert_eq!(saturating.check_byte_limit(), Err(ContextError::ByteLimitExceeded));
        Some(())
    })();
    assert_eq!(checked, Some(()));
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
    use core::hash::{Hash, Hasher};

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

    impl core::hash::Hash for CollidingItem {
        fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
            state.write_u8(0);
        }
    }

    impl ContextItemBytes for CollidingItem {
        fn context_item_bytes(&self) -> usize {
            core::mem::size_of::<u64>()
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
            let expected_id = ContextId::try_new((i + 1) as u64).ok()?;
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
        let extra_id = ContextId::try_new((MAX_CONTEXT_STORE_ENTRIES + 1) as u64).ok()?;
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

#[test]
fn context_store_hash_buckets_rehash_and_compare_by_value() {
    let checked = (|| -> Option<()> {
        let mut a: ContextStore<usize> = ContextStore::new();
        let c0 = Context::try_new(vec![0]).ok()?;
        assert_eq!(a.find_id(&c0), None);
        for i in 0..40 {
            let ctx = Context::try_new(vec![i]).ok()?;
            let id = a.intern(ctx.clone()).ok()?;
            assert_eq!(a.find_id(&ctx), Some(id));
        }
        // Equal after rebuilding from reversed entry order (different insertion order, same bijection).
        let mut rev_entries = a.entries();
        rev_entries.reverse();
        let b = ContextStore::from_entries(rev_entries).ok()?;
        assert_eq!(a, b);

        // Different next_id, length, key set, or value makes stores unequal.
        let c_diff_next = ContextStore::with_start_id(ContextId::const_new::<2>());
        assert_ne!(ContextStore::<usize>::new(), c_diff_next);
        let mut shorter = ContextStore::<usize>::new();
        let _ = shorter.intern(c0.clone()).ok()?;
        assert_ne!(a, shorter);
        let mut diff_val = ContextStore::<usize>::new();
        let _ = diff_val.intern(Context::try_new(vec![999]).ok()?).ok()?;
        assert_ne!(shorter, diff_val);
        let diff_key = ContextStore::from_entries_with_next_id(
            [(ContextId::const_new::<2>(), c0)],
            Some(ContextId::const_new::<3>()),
        )
        .ok()?;
        let same_next = ContextStore::from_entries_with_next_id(
            [(ContextId::const_new::<1>(), Context::try_new(vec![0]).ok()?)],
            Some(ContextId::const_new::<3>()),
        )
        .ok()?;
        assert_ne!(diff_key, same_next);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn context_store_hash_mixing_spreads_uniform_byte_family_without_spurious_eq() {
    use core::hash::{Hash, Hasher};
    use core::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct EqCountedByte {
        byte: u8,
        eq_calls: alloc::sync::Arc<AtomicUsize>,
    }

    impl Clone for EqCountedByte {
        fn clone(&self) -> Self {
            Self { byte: self.byte, eq_calls: alloc::sync::Arc::clone(&self.eq_calls) }
        }
    }

    impl PartialEq for EqCountedByte {
        fn eq(&self, other: &Self) -> bool {
            let _ = self.eq_calls.fetch_add(1, Ordering::Relaxed);
            self.byte == other.byte
        }
    }

    impl Eq for EqCountedByte {}

    impl Hash for EqCountedByte {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.byte.hash(state);
        }
    }

    impl ContextItemBytes for EqCountedByte {
        fn context_item_bytes(&self) -> usize {
            1
        }
    }

    let checked = (|| -> Option<()> {
        let eq_calls = alloc::sync::Arc::new(AtomicUsize::new(0));
        let make_ctx = |byte: u8| {
            let items: Vec<EqCountedByte> = (0..256)
                .map(|_| EqCountedByte { byte, eq_calls: alloc::sync::Arc::clone(&eq_calls) })
                .collect();
            Context::try_new(items).ok()
        };

        let mut store: ContextStore<EqCountedByte> = ContextStore::new();
        let mut entries = Vec::with_capacity(192);
        for i in 0u8..192 {
            let ctx = make_ctx(i)?;
            let id = store.intern(ctx.clone()).ok()?;
            entries.push((id, ctx));
        }

        // 192 distinct repeated-byte contexts must spread across many buckets and
        // require zero full-context equality comparisons during insertion.
        assert_eq!(store.by_hash.buckets.len(), 256);
        let non_empty_buckets =
            store.by_hash.buckets.iter().filter(|bucket| !bucket.is_empty()).count();
        let max_bucket_len = store.by_hash.buckets.iter().map(Vec::len).max().unwrap_or(0);
        assert!(
            non_empty_buckets >= 100,
            "expected well-spread buckets, got only {non_empty_buckets} non-empty"
        );
        assert!(max_bucket_len <= 8, "expected small max bucket depth, got {max_bucket_len}");
        assert_eq!(eq_calls.load(Ordering::Relaxed), 0);

        // Absent 193rd repeated-byte context compares hashes only (0 eq calls).
        let absent = make_ctx(192)?;
        assert_eq!(store.find_id(&absent), None);
        assert_eq!(eq_calls.load(Ordering::Relaxed), 0);

        // Reconstructing via from_entries also avoids spurious equality comparisons.
        let rebuilt = ContextStore::from_entries(entries).ok()?;
        assert_eq!(eq_calls.load(Ordering::Relaxed), 0);
        assert_eq!(rebuilt.len(), 192);
        assert_eq!(rebuilt.find_id(&absent), None);
        assert_eq!(eq_calls.load(Ordering::Relaxed), 0);

        // Looking up one present entry checks equality only against its own matching slot.
        let present = make_ctx(7)?;
        assert_eq!(store.find_id(&present), Some(ContextId::const_new::<8>()));
        assert_eq!(eq_calls.load(Ordering::Relaxed), 256);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/context.feature` (`@CTX-019`).
#[test]
fn ctx_019_context_store_enforces_max_context_total_bytes() {
    let checked = (|| -> Option<()> {
        let mut store: ContextStore<alloc::string::String> = ContextStore::new();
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

#[test]
fn context_store_intern_with_persist_commits_only_after_callback_succeeds() {
    let checked = (|| -> Option<()> {
        let mut store: ContextStore<u64> = ContextStore::new();
        let c1 = Context::try_new(vec![1_u64]).ok()?;
        let c2 = Context::try_new(vec![2_u64]).ok()?;

        // Failing persist leaves store and next_id completely unchanged.
        let failed = store.intern_with_persist(c1.clone(), |id, ctx| {
            assert_eq!(id, ContextId::const_new::<1>());
            assert_eq!(ctx, &c1);
            Err("disk full")
        });
        assert_eq!(failed, Err("disk full"));
        assert!(store.is_empty());
        assert_eq!(store.next_id(), Some(ContextId::const_new::<1>()));

        // Succeeding persist commits entry and advances next_id.
        let mut persisted = Vec::new();
        let ok = store.intern_with_persist(c1.clone(), |id, ctx| -> Result<(), &'static str> {
            persisted.push((id, ctx.clone()));
            Ok(())
        });
        assert_eq!(ok, Ok(Ok(ContextId::const_new::<1>())));
        assert_eq!(persisted, vec![(ContextId::const_new::<1>(), c1.clone())]);

        // Interning an already-present Context skips persist callback.
        let mut called = false;
        let reused = store.intern_with_persist(c1, |_, _| -> Result<(), &'static str> {
            called = true;
            Ok(())
        });
        assert_eq!(reused, Ok(Ok(ContextId::const_new::<1>())));
        assert!(!called);

        // Exhausted ContextId range returns Ok(Err(LimitExceeded)) without invoking persist.
        let mut exhausted: ContextStore<u64> =
            ContextStore::from_entries_with_next_id(Vec::new(), None).ok()?;
        let mut called_exhausted = false;
        let over = exhausted.intern_with_persist(c2, |_, _| -> Result<(), &'static str> {
            called_exhausted = true;
            Ok(())
        });
        assert_eq!(over, Ok(Err(ContextError::LimitExceeded)));
        assert!(!called_exhausted);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn context_store_entries_and_from_entries_preserve_ids_and_reject_duplicates() {
    let checked = (|| -> Option<()> {
        let empty: ContextStore<u64> = ContextStore::from_entries(Vec::new()).ok()?;
        assert!(empty.is_empty());
        assert_eq!(empty.entries(), Vec::new());

        let c1 = Context::try_new(vec![1_u64]).ok()?;
        let c2 = Context::try_new(vec![2_u64]).ok()?;
        let c3 = Context::try_new(vec![3_u64]).ok()?;

        // Out-of-order input with gaps restores sorted entries and advances next_id past max.
        let id2 = ContextId::const_new::<2>();
        let id7 = ContextId::const_new::<7>();
        let mut restored =
            ContextStore::from_entries(vec![(id7, c2.clone()), (id2, c1.clone())]).ok()?;
        assert_eq!(restored.entries(), vec![(id2, c1.clone()), (id7, c2.clone())]);
        assert_eq!(restored.intern(c1.clone()), Ok(id2));
        assert_eq!(restored.intern(c3), Ok(ContextId::const_new::<8>()));

        // Exhausted max ContextId restores with next_id = None.
        let max_id = ContextId::const_new::<9_223_372_036_854_775_807>();
        let mut at_max = ContextStore::from_entries(vec![(max_id, c1.clone())]).ok()?;
        assert_eq!(at_max.intern(c1.clone()), Ok(max_id));
        assert_eq!(at_max.intern(c2.clone()), Err(ContextError::LimitExceeded));

        // Duplicate ContextId fails closed with ContextStoreError::DuplicateId.
        let dup = ContextStore::from_entries(vec![(id2, c1.clone()), (id2, c2.clone())]);
        assert_eq!(dup, Err(ContextStoreError::DuplicateId(id2)));
        if let Err(err) = dup {
            assert_eq!(err.to_string(), "duplicate context id 2");
        }

        // Explicit watermark preserves empty custom start_id and rejects watermarks <= max_id.
        let mut empty_custom: ContextStore<u64> =
            ContextStore::from_entries_with_next_id(Vec::new(), Some(id7)).ok()?;
        assert_eq!(empty_custom.next_id(), Some(id7));
        assert_eq!(empty_custom.intern(c1.clone()), Ok(id7));
        assert_eq!(empty_custom.next_id(), Some(ContextId::const_new::<8>()));

        let mut exhausted_empty: ContextStore<u64> =
            ContextStore::from_entries_with_next_id(Vec::new(), None).ok()?;
        assert_eq!(exhausted_empty.next_id(), None);
        assert_eq!(exhausted_empty.intern(c1.clone()), Err(ContextError::LimitExceeded));

        let valid_gap = ContextStore::from_entries_with_next_id(
            vec![(id2, c1.clone())],
            Some(ContextId::const_new::<10>()),
        )
        .ok()?;
        assert_eq!(valid_gap.next_id(), Some(ContextId::const_new::<10>()));

        let non_empty_exhausted =
            ContextStore::from_entries_with_next_id(vec![(id2, c1.clone())], None).ok()?;
        assert_eq!(non_empty_exhausted.next_id(), None);

        let bad_watermark =
            ContextStore::from_entries_with_next_id(vec![(id7, c2.clone())], Some(id7));
        assert_eq!(
            bad_watermark,
            Err(ContextStoreError::NextIdNotPastMax { max_id: id7, next_id: id7 })
        );
        if let Err(err) = bad_watermark {
            assert!(err.to_string().contains("must exceed maximum stored id 7"));
        }
        assert_eq!(
            ContextStore::from_entries_with_next_id(vec![(id7, c2)], Some(id2)),
            Err(ContextStoreError::NextIdNotPastMax { max_id: id7, next_id: id2 })
        );
        assert_eq!(
            ContextStore::from_entries_with_next_id(
                vec![(id2, c1.clone()), (id2, c1.clone())],
                Some(id7)
            ),
            Err(ContextStoreError::DuplicateId(id2))
        );

        // Duplicate Context value under distinct ContextIds fails closed with DuplicateContext.
        let dup_ctx = ContextStore::from_entries(vec![(id2, c1.clone()), (id7, c1)]);
        assert_eq!(
            dup_ctx,
            Err(ContextStoreError::DuplicateContext { existing: id2, duplicate: id7 })
        );
        if let Err(err) = dup_ctx {
            assert_eq!(err.to_string(), "duplicate context value across ids 2 and 7");
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "serde")]
#[test]
fn context_and_id_serde_round_trip_and_dos_cap() {
    let id = ContextId::const_new::<7>();
    assert_eq!(serde_json::to_string(&id).as_deref().ok(), Some("7"));
    assert_eq!(serde_json::from_str::<ContextId>("7").ok(), Some(id));
    assert!(serde_json::from_str::<ContextId>("0").is_err());

    let ctx = Context::try_new(vec![1_u64, 2, 3]);
    assert_eq!(
        ctx.as_ref().ok().and_then(|c| serde_json::to_string(c).ok()).as_deref(),
        Some("[1,2,3]")
    );
    assert_eq!(serde_json::from_str::<Context<u64>>("[1,2,3]").ok(), ctx.ok());

    let oversized = vec![1_u64; MAX_CONTEXT_ITEMS + 1];
    let oversized_res = serde_json::to_string(&oversized)
        .ok()
        .map(|json| serde_json::from_str::<Context<u64>>(&json).is_err());
    assert_eq!(oversized_res, Some(true));

    let key_json = Context::try_new(vec![10_u64, 20])
        .ok()
        .map(|ctx| EffectiveInput::new(7_u32, ctx))
        .and_then(|key| {
            serde_json::to_string(&key).ok().map(|json| {
                let exact = json == r#"{"capability":7,"context":[10,20]}"#;
                let decoded = serde_json::from_str::<EffectiveInput<u32, u64>>(&json).ok();
                exact && decoded == Some(key)
            })
        });
    assert_eq!(key_json, Some(true));
    assert!(
        serde_json::from_str::<EffectiveInput<u32, u64>>(
            r#"{"capability":7,"context":[1],"extra":true}"#
        )
        .is_err()
    );
}

#[cfg(feature = "proptest")]
#[test]
fn context_id_and_context_proptest_strategies() {
    verin::testing::assert_boundaries::<ContextId>();
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    assert!(any::<ContextError>().new_tree(&mut runner).is_ok());
    let sampled_len = any::<Context<u8>>()
        .new_tree(&mut runner)
        .map(|tree| tree.current().len() <= MAX_CONTEXT_ITEMS);
    assert_eq!(sampled_len, Ok(true));
    let sampled_key = any::<EffectiveInput<u16, u8>>()
        .new_tree(&mut runner)
        .map(|tree| tree.current().context().len() <= MAX_CONTEXT_ITEMS);
    assert_eq!(sampled_key, Ok(true));
}

mod check_slices_byte_limit {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Debug)]
    struct CountedBytes {
        bytes: usize,
        clones: alloc::sync::Arc<AtomicUsize>,
    }

    impl PartialEq for CountedBytes {
        fn eq(&self, other: &Self) -> bool {
            self.bytes == other.bytes
        }
    }

    impl Eq for CountedBytes {}

    impl Clone for CountedBytes {
        fn clone(&self) -> Self {
            let _ = self.clones.fetch_add(1, Ordering::Relaxed);
            Self { bytes: self.bytes, clones: alloc::sync::Arc::clone(&self.clones) }
        }
    }

    impl ContextItemBytes for CountedBytes {
        fn context_item_bytes(&self) -> usize {
            self.bytes
        }
    }

    #[test]
    fn enforces_exact_boundary_without_cloning_items() {
        let clones = alloc::sync::Arc::new(AtomicUsize::new(0));
        let half_a = [CountedBytes {
            bytes: MAX_CONTEXT_TOTAL_BYTES / 2,
            clones: alloc::sync::Arc::clone(&clones),
        }];
        let half_b = [CountedBytes {
            bytes: MAX_CONTEXT_TOTAL_BYTES / 2,
            clones: alloc::sync::Arc::clone(&clones),
        }];
        let one = [CountedBytes { bytes: 1, clones: alloc::sync::Arc::clone(&clones) }];

        assert_eq!(check_slices_byte_limit::<CountedBytes>(&[]), Ok(0));
        assert_eq!(
            check_slices_byte_limit(&[&half_a[..], &half_b[..]]),
            Ok(MAX_CONTEXT_TOTAL_BYTES)
        );
        assert_eq!(
            check_slices_byte_limit(&[&half_a[..], &half_b[..], &one[..]]),
            Err(ContextError::ByteLimitExceeded)
        );
        assert_eq!(clones.load(Ordering::Relaxed), 0);
    }
}

mod context {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Debug)]
    struct CountedItem {
        tag: u8,
        bytes: usize,
        clones: alloc::sync::Arc<AtomicUsize>,
    }

    impl PartialEq for CountedItem {
        fn eq(&self, other: &Self) -> bool {
            self.tag == other.tag && self.bytes == other.bytes
        }
    }

    impl Eq for CountedItem {}

    impl Clone for CountedItem {
        fn clone(&self) -> Self {
            let _ = self.clones.fetch_add(1, Ordering::Relaxed);
            Self { tag: self.tag, bytes: self.bytes, clones: alloc::sync::Arc::clone(&self.clones) }
        }
    }

    impl ContextItemBytes for CountedItem {
        fn context_item_bytes(&self) -> usize {
            self.bytes
        }
    }

    mod extend_checked_bytes {
        use super::*;

        #[test]
        fn rejects_item_and_byte_overflows_with_zero_clones() {
            let checked = (|| -> Option<()> {
                let clones = alloc::sync::Arc::new(AtomicUsize::new(0));
                let make = |tag, bytes| CountedItem {
                    tag,
                    bytes,
                    clones: alloc::sync::Arc::clone(&clones),
                };
                let base = Context::try_new(vec![make(1, MAX_CONTEXT_TOTAL_BYTES / 2 + 1)]).ok()?;
                let over = [make(2, MAX_CONTEXT_TOTAL_BYTES / 2 + 1)];
                assert_eq!(base.extend_checked_bytes(&over), Err(ContextError::ByteLimitExceeded));
                assert_eq!(clones.load(Ordering::Relaxed), 0);

                let full = Context::try_new(vec![0u8; MAX_CONTEXT_ITEMS]).ok()?;
                assert_eq!(full.extend_checked_bytes(&[1u8]), Err(ContextError::LimitExceeded));

                // Exact MAX_CONTEXT_ITEMS boundary (255 + 1 = 256 succeeds; 255 + 2 fails).
                let almost_full = Context::try_new(vec![0u8; MAX_CONTEXT_ITEMS - 1]).ok()?;
                let exact_full = almost_full.extend_checked_bytes(&[1u8]).ok()?;
                assert_eq!(exact_full.len(), MAX_CONTEXT_ITEMS);
                assert_eq!(
                    almost_full.extend_checked_bytes(&[1u8, 2u8]),
                    Err(ContextError::LimitExceeded)
                );

                let fits = [make(3, MAX_CONTEXT_TOTAL_BYTES / 2 - 1)];
                let extended = base.extend_checked_bytes(&fits).ok()?;
                assert_eq!(extended.len(), 2);
                assert_eq!(clones.load(Ordering::Relaxed), 2);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod join_checked_bytes {
        use super::*;

        #[test]
        fn rejects_empty_item_and_byte_overflows_with_zero_clones() {
            let checked = (|| -> Option<()> {
                assert_eq!(Context::<u8>::join_checked_bytes(&[]), Err(ContextError::EmptyJoin));

                let clones = alloc::sync::Arc::new(AtomicUsize::new(0));
                let make = |tag, bytes| CountedItem {
                    tag,
                    bytes,
                    clones: alloc::sync::Arc::clone(&clones),
                };
                let left =
                    Context::try_new(vec![make(0, 16), make(1, MAX_CONTEXT_TOTAL_BYTES / 2)])
                        .ok()?;
                let right =
                    Context::try_new(vec![make(0, 16), make(2, MAX_CONTEXT_TOTAL_BYTES / 2)])
                        .ok()?;
                assert_eq!(
                    Context::join_checked_bytes(&[&left, &right]),
                    Err(ContextError::ByteLimitExceeded)
                );
                assert_eq!(clones.load(Ordering::Relaxed), 0);

                let big_a = Context::try_new((0..200u16).collect()).ok()?;
                let big_b = Context::try_new((1000..1200u16).collect()).ok()?;
                assert_eq!(
                    Context::join_checked_bytes(&[&big_a, &big_b]),
                    Err(ContextError::LimitExceeded)
                );

                // Exact MAX_CONTEXT_ITEMS disjoint join boundary (128 + 128 = 256; 128 + 129 fails).
                let half = MAX_CONTEXT_ITEMS / 2;
                let half_a = Context::try_new((0..u16::try_from(half).ok()?).collect()).ok()?;
                let half_b =
                    Context::try_new((1000..1000 + u16::try_from(half).ok()?).collect()).ok()?;
                let exact_join = Context::join_checked_bytes(&[&half_a, &half_b]).ok()?;
                assert_eq!(exact_join.len(), MAX_CONTEXT_ITEMS);
                let over_b =
                    Context::try_new((1000..1000 + u16::try_from(half + 1).ok()?).collect())
                        .ok()?;
                assert_eq!(
                    Context::join_checked_bytes(&[&half_a, &over_b]),
                    Err(ContextError::LimitExceeded)
                );

                let small_l = Context::try_new(vec![make(0, 10), make(1, 20)]).ok()?;
                let small_r = Context::try_new(vec![make(0, 10), make(2, 30)]).ok()?;
                let joined = Context::join_checked_bytes(&[&small_l, &small_r]).ok()?;
                assert_eq!(joined.len(), 3);
                assert_eq!(clones.load(Ordering::Relaxed), 3);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod context_store {
    use super::*;

    mod find_id {
        use super::*;

        #[test]
        fn locates_interned_contexts_handles_collisions_and_returns_none_when_absent() {
            #[derive(Debug, Clone, PartialEq, Eq)]
            struct FixedHash(u8);

            impl core::hash::Hash for FixedHash {
                fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                    state.write_u8(7);
                }
            }

            impl ContextItemBytes for FixedHash {
                fn context_item_bytes(&self) -> usize {
                    1
                }
            }

            let checked = (|| -> Option<()> {
                let mut store = ContextStore::<usize>::new();
                let empty = Context::empty();
                assert_eq!(store.find_id(&empty), None);
                for i in 0..40 {
                    let ctx = Context::try_new(vec![i]).ok()?;
                    let id = store.intern(ctx.clone()).ok()?;
                    assert_eq!(store.find_id(&ctx), Some(id));
                }
                assert_eq!(store.find_id(&Context::try_new(vec![999]).ok()?), None);

                let mut col = ContextStore::<FixedHash>::new();
                let a = Context::try_new(vec![FixedHash(1)]).ok()?;
                let b = Context::try_new(vec![FixedHash(2)]).ok()?;
                let c = Context::try_new(vec![FixedHash(3)]).ok()?;
                let id_a = col.intern(a.clone()).ok()?;
                let id_b = col.intern(b.clone()).ok()?;
                assert_eq!(col.find_id(&a), Some(id_a));
                assert_eq!(col.find_id(&b), Some(id_b));
                assert_eq!(col.find_id(&c), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod intern {
        use super::*;

        #[test]
        fn allocates_deduplicates_and_rejects_byte_and_id_overflows() {
            let checked = (|| -> Option<()> {
                let mut store = ContextStore::<alloc::string::String>::new();
                let c1 = Context::try_new(vec!["alpha".into()]).ok()?;
                let id1 = store.intern(c1.clone()).ok()?;
                assert_eq!(id1, ContextId::const_new::<1>());
                assert_eq!(store.intern(c1), Ok(id1));

                let oversized =
                    Context::try_new(vec!["x".repeat(MAX_CONTEXT_TOTAL_BYTES), "!".into()]).ok()?;
                assert_eq!(store.intern(oversized), Err(ContextError::ByteLimitExceeded));

                let max_id = ContextId::const_new::<9_223_372_036_854_775_807>();
                let mut at_max = ContextStore::<u8>::with_start_id(max_id);
                assert_eq!(at_max.intern(Context::try_new(vec![1]).ok()?), Ok(max_id));
                assert_eq!(
                    at_max.intern(Context::try_new(vec![2]).ok()?),
                    Err(ContextError::LimitExceeded)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod intern_with_persist {
        use super::*;

        #[test]
        fn persists_fresh_valid_entries_and_rolls_back_on_error_or_rejection() {
            let checked = (|| -> Option<()> {
                let mut store = ContextStore::<alloc::string::String>::new();
                let ok_ctx = Context::try_new(vec!["hello".into()]).ok()?;
                let over =
                    Context::try_new(vec!["a".repeat(MAX_CONTEXT_TOTAL_BYTES), "b".into()]).ok()?;

                let mut calls = 0usize;
                assert_eq!(
                    store.intern_with_persist(over, |_, _| -> Result<(), &'static str> {
                        calls += 1;
                        Ok(())
                    }),
                    Ok(Err(ContextError::ByteLimitExceeded))
                );
                assert_eq!(calls, 0);

                assert_eq!(
                    store.intern_with_persist(ok_ctx.clone(), |id, ctx| {
                        calls += 1;
                        assert_eq!(id, ContextId::const_new::<1>());
                        assert_eq!(ctx, &ok_ctx);
                        Err("io")
                    }),
                    Err("io")
                );
                assert_eq!(calls, 1);
                assert!(store.is_empty());

                assert_eq!(
                    store.intern_with_persist(ok_ctx.clone(), |_, _| -> Result<(), &'static str> {
                        calls += 1;
                        Ok(())
                    }),
                    Ok(Ok(ContextId::const_new::<1>()))
                );
                assert_eq!(calls, 2);

                assert_eq!(
                    store.intern_with_persist(ok_ctx, |_, _| -> Result<(), &'static str> {
                        calls += 1;
                        Ok(())
                    }),
                    Ok(Ok(ContextId::const_new::<1>()))
                );
                assert_eq!(calls, 2);

                let mut exhausted =
                    ContextStore::<u8>::from_entries_with_next_id(Vec::new(), None).ok()?;
                assert_eq!(
                    exhausted.intern_with_persist(
                        Context::try_new(vec![1]).ok()?,
                        |_, _| -> Result<(), &'static str> {
                            calls += 1;
                            Ok(())
                        }
                    ),
                    Ok(Err(ContextError::LimitExceeded))
                );
                assert_eq!(calls, 2);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod from_entries {
        use super::*;

        #[test]
        fn restores_bijection_and_rejects_duplicate_id_context_and_oversized_payload() {
            let checked = (|| -> Option<()> {
                let id2 = ContextId::const_new::<2>();
                let id5 = ContextId::const_new::<5>();
                let a = Context::try_new(vec!["a".into()]).ok()?;
                let b = Context::try_new(vec!["b".into()]).ok()?;
                let restored = ContextStore::<alloc::string::String>::from_entries([
                    (id5, b.clone()),
                    (id2, a.clone()),
                ])
                .ok()?;
                assert_eq!(restored.entries(), vec![(id2, a.clone()), (id5, b)]);
                assert_eq!(restored.next_id(), Some(ContextId::const_new::<6>()));

                assert_eq!(
                    ContextStore::from_entries([(id2, a.clone()), (id2, a.clone())]),
                    Err(ContextStoreError::DuplicateId(id2))
                );
                assert_eq!(
                    ContextStore::from_entries([(id2, a.clone()), (id5, a)]),
                    Err(ContextStoreError::DuplicateContext { existing: id2, duplicate: id5 })
                );
                let over =
                    Context::try_new(vec!["z".repeat(MAX_CONTEXT_TOTAL_BYTES), "!".into()]).ok()?;
                assert_eq!(
                    ContextStore::from_entries([(id2, over)]),
                    Err(ContextStoreError::ByteLimitExceeded {
                        id: id2,
                        actual: MAX_CONTEXT_TOTAL_BYTES + 1,
                        max: MAX_CONTEXT_TOTAL_BYTES,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod from_entries_with_next_id {
        use super::*;

        #[test]
        fn preserves_valid_watermarks_and_rejects_watermark_at_or_below_max() {
            let checked = (|| -> Option<()> {
                let id3 = ContextId::const_new::<3>();
                let id8 = ContextId::const_new::<8>();
                let c = Context::try_new(vec![42u8]).ok()?;

                let empty_custom =
                    ContextStore::<u8>::from_entries_with_next_id(Vec::new(), Some(id8)).ok()?;
                assert_eq!(empty_custom.next_id(), Some(id8));

                let valid =
                    ContextStore::from_entries_with_next_id([(id3, c.clone())], Some(id8)).ok()?;
                assert_eq!(valid.next_id(), Some(id8));

                let exhausted =
                    ContextStore::from_entries_with_next_id([(id3, c.clone())], None).ok()?;
                assert_eq!(exhausted.next_id(), None);

                assert_eq!(
                    ContextStore::from_entries_with_next_id([(id3, c.clone())], Some(id3)),
                    Err(ContextStoreError::NextIdNotPastMax { max_id: id3, next_id: id3 })
                );
                assert_eq!(
                    ContextStore::from_entries_with_next_id([(id8, c)], Some(id3),),
                    Err(ContextStoreError::NextIdNotPastMax { max_id: id8, next_id: id3 })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod provenance_witness {
        use super::*;

        #[test]
        fn tracks_append_only_growth_and_forked_clones_precisely() {
            let checked = (|| -> Option<()> {
                let mut s0: ContextStore<u32> = ContextStore::new();
                let w0_empty = s0.provenance_witness();
                assert!(s0.is_monotonic_extension_of(&w0_empty));

                let _ = s0.intern(Context::try_new(vec![1]).ok()?).ok()?;
                let w0_one = s0.provenance_witness();
                assert!(s0.is_monotonic_extension_of(&w0_empty));
                assert!(s0.is_monotonic_extension_of(&w0_one));

                let mut s1 = s0.clone();
                assert!(s1.is_monotonic_extension_of(&w0_one));

                // Diverging intern on s0 invalidates w0_two for s1, and w1_two for s0.
                let _ = s0.intern(Context::try_new(vec![2]).ok()?).ok()?;
                let w0_two = s0.provenance_witness();
                let _ = s1.intern(Context::try_new(vec![3]).ok()?).ok()?;
                let w1_two = s1.provenance_witness();

                assert!(s0.is_monotonic_extension_of(&w0_two));
                assert!(!s1.is_monotonic_extension_of(&w0_two));
                assert!(s1.is_monotonic_extension_of(&w0_one));
                assert!(s1.is_monotonic_extension_of(&w1_two));
                assert!(!s0.is_monotonic_extension_of(&w1_two));

                // Independent store built from_entries never matches another store's witness.
                let independent = ContextStore::from_entries(s0.entries()).ok()?;
                assert!(!independent.is_monotonic_extension_of(&w0_one));
                assert!(!independent.is_monotonic_extension_of(&w0_two));

                // Deep clone chain past MAX_STORE_LINEAGE_DEPTH resets cleanly and fails closed.
                let mut deep = s0.clone();
                for _ in 0..=crate::MAX_STORE_LINEAGE_DEPTH {
                    deep = deep.clone();
                }
                assert!(!deep.is_monotonic_extension_of(&w0_one));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod is_monotonic_extension_of {
        use super::*;

        #[test]
        fn handles_two_hop_clones_and_rejects_unrelated_or_pre_growth_witnesses() {
            let checked = (|| -> Option<()> {
                let mut base: ContextStore<u32> = ContextStore::new();
                let _ = base.intern(Context::try_new(vec![10]).ok()?).ok()?;
                let w_base_1 = base.provenance_witness();

                let mut mid = base.clone();
                let _ = mid.intern(Context::try_new(vec![20]).ok()?).ok()?;
                let w_mid_2 = mid.provenance_witness();

                let mut leaf = mid.clone();
                let _ = leaf.intern(Context::try_new(vec![30]).ok()?).ok()?;

                assert!(leaf.is_monotonic_extension_of(&w_base_1));
                assert!(leaf.is_monotonic_extension_of(&w_mid_2));
                assert!(!mid.is_monotonic_extension_of(&leaf.provenance_witness()));

                let _ = base.intern(Context::try_new(vec![99]).ok()?).ok()?;
                assert!(!leaf.is_monotonic_extension_of(&base.provenance_witness()));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}
