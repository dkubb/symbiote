use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

#[cfg(feature = "proptest")]
use proptest::prelude::*;

#[cfg(any(feature = "serde", feature = "proptest"))]
use symbiote_context::EffectiveInput;
use symbiote_context::{
    BoundedSlices, BoundedStaticStr, Context, ContextError, ContextId, ContextItemBytes,
    ContextStore, ContextStoreError, EXPECTED_MAX_CONTEXT_ITEMS,
    EXPECTED_MAX_CONTEXT_STORE_ENTRIES, EXPECTED_MAX_CONTEXT_TOTAL_BYTES, MAX_CONTEXT_ITEMS,
    MAX_CONTEXT_STORE_ENTRIES, MAX_CONTEXT_TOTAL_BYTES, check_slices_byte_limit,
};

#[test]
fn context_id_const_new_ordering_and_parsing() {
    let first = ContextId::const_new::<1>();
    let second = ContextId::const_new::<2>();
    assert!(first < second);
    assert_eq!(first.as_u64(), 1);
    assert_eq!(second.as_u64(), 2);
    assert_eq!(first.to_string(), "1");
    assert_eq!(second.to_string(), "2");
    assert_eq!("42".parse::<ContextId>().ok(), ContextId::try_from_u64(42));
    assert_eq!(ContextId::try_from_u64(0), None);
    assert_eq!(ContextId::try_from_u64(9_223_372_036_854_775_808), None);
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
fn context_item_bytes_and_try_new_enforce_byte_bound_by_construction() {
    #[derive(Debug, PartialEq, Eq)]
    struct SyntheticBytes(usize);

    impl ContextItemBytes for SyntheticBytes {
        fn context_item_bytes(&self) -> usize {
            self.0
        }

        fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
            self.0.feed_canonical_bytes(sink);
        }
    }

    let checked = (|| -> Option<()> {
        assert_eq!(EXPECTED_MAX_CONTEXT_ITEMS * 2, MAX_CONTEXT_ITEMS);
        assert_eq!(EXPECTED_MAX_CONTEXT_TOTAL_BYTES * 2, MAX_CONTEXT_TOTAL_BYTES);
        assert_eq!(EXPECTED_MAX_CONTEXT_STORE_ENTRIES * 2 - 1, MAX_CONTEXT_STORE_ENTRIES);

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

        assert_eq!(
            Context::try_new(vec![SyntheticBytes(MAX_CONTEXT_TOTAL_BYTES), SyntheticBytes(1)]),
            Err(ContextError::ByteLimitExceeded)
        );
        assert_eq!(
            Context::try_new(vec![SyntheticBytes(usize::MAX), SyntheticBytes(usize::MAX)]),
            Err(ContextError::ByteLimitExceeded)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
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

mod bounded_slices {
    use super::*;

    #[test]
    fn exist_only_within_both_limits_and_join_in_order() {
        let items: Vec<u64> = (0..=256).collect();
        let (half, more) = items.split_at(MAX_CONTEXT_ITEMS / 2);
        let bytes = [vec![0u8; MAX_CONTEXT_TOTAL_BYTES / 2]];
        let one = [vec![0u8]];

        let full = BoundedSlices::try_new(vec![half, &more[1..]]);
        assert_eq!(
            full.map(|slices| slices.to_context()),
            Context::try_new([half, &more[1..]].concat())
        );
        assert_eq!(
            BoundedSlices::try_new(vec![half, more]).map(|_| ()),
            Err(ContextError::LimitExceeded)
        );
        let full = BoundedSlices::try_new(vec![&bytes[..], &bytes[..]]);
        assert_eq!(
            full.map(|slices| slices.to_context().total_payload_bytes()),
            Ok(MAX_CONTEXT_TOTAL_BYTES)
        );
        assert_eq!(
            BoundedSlices::try_new(vec![&bytes[..], &bytes[..], &one[..]]).map(|_| ()),
            Err(ContextError::ByteLimitExceeded)
        );
    }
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

        fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
            self.bytes.feed_canonical_bytes(sink);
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

    #[test]
    fn streams_without_precollecting_sizes_and_short_circuits_on_overflow() {
        struct CountingBytesItem {
            bytes: usize,
            reads: alloc::sync::Arc<AtomicUsize>,
        }

        impl ContextItemBytes for CountingBytesItem {
            fn context_item_bytes(&self) -> usize {
                let _ = self.reads.fetch_add(1, Ordering::Relaxed);
                self.bytes
            }

            fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                self.bytes.feed_canonical_bytes(sink);
            }
        }

        let first_reads = alloc::sync::Arc::new(AtomicUsize::new(0));
        let trailing_reads = alloc::sync::Arc::new(AtomicUsize::new(0));
        let first = [
            CountingBytesItem {
                bytes: MAX_CONTEXT_TOTAL_BYTES,
                reads: alloc::sync::Arc::clone(&first_reads),
            },
            CountingBytesItem { bytes: 1, reads: alloc::sync::Arc::clone(&first_reads) },
            CountingBytesItem { bytes: 1, reads: alloc::sync::Arc::clone(&trailing_reads) },
        ];
        let second =
            [CountingBytesItem { bytes: 1, reads: alloc::sync::Arc::clone(&trailing_reads) }];

        assert_eq!(
            check_slices_byte_limit(&[&first[..], &second[..]]),
            Err(ContextError::ByteLimitExceeded)
        );
        // Streaming exits immediately on item index 1 without visiting later items or slices.
        assert_eq!(first_reads.load(Ordering::Relaxed), 2);
        assert_eq!(trailing_reads.load(Ordering::Relaxed), 0);
    }
}

mod bounded_static_str {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_small_literal_and_rejects_oversized_static_str() {
            assert_eq!(BoundedStaticStr::empty().as_str(), "");
            let small = BoundedStaticStr::try_new("goal");
            assert!(small.is_some());
            if let Some(bounded) = small {
                assert_eq!(bounded.as_str(), "goal");
            }
            let oversized: &'static str =
                alloc::boxed::Box::leak("x".repeat(MAX_CONTEXT_TOTAL_BYTES + 1).into_boxed_str());
            assert_eq!(BoundedStaticStr::try_new(oversized), None);
        }

        #[test]
        fn enforces_exact_two_mib_byte_limit_for_ascii_and_multibyte_utf8() {
            let exact_ascii: &'static str =
                alloc::boxed::Box::leak("x".repeat(2_097_152).into_boxed_str());
            assert_eq!(
                BoundedStaticStr::try_new(exact_ascii).map(|s| s.as_str().len()),
                Some(2_097_152)
            );
            let oversized_ascii: &'static str =
                alloc::boxed::Box::leak("x".repeat(2_097_153).into_boxed_str());
            assert_eq!(BoundedStaticStr::try_new(oversized_ascii), None);

            // Multibyte UTF-8 enforces byte length (2 bytes per `é`), not char count.
            let exact_utf8: &'static str =
                alloc::boxed::Box::leak("é".repeat(1_048_576).into_boxed_str());
            assert_eq!(exact_utf8.len(), 2_097_152);
            assert_eq!(
                BoundedStaticStr::try_new(exact_utf8).map(|s| s.as_str().len()),
                Some(2_097_152)
            );
            let oversized_utf8: &'static str =
                alloc::boxed::Box::leak("é".repeat(1_048_577).into_boxed_str());
            assert_eq!(oversized_utf8.len(), 2_097_154);
            assert_eq!(BoundedStaticStr::try_new(oversized_utf8), None);
        }
    }
}

mod context {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    mod try_from_slices {
        use super::*;

        #[test]
        fn concatenates_slices_and_rejects_item_and_byte_overflows_with_zero_clones() {
            let clones = alloc::sync::Arc::new(AtomicUsize::new(0));
            let a = [
                CountedItem { tag: 1, bytes: 10, clones: alloc::sync::Arc::clone(&clones) },
                CountedItem { tag: 2, bytes: 20, clones: alloc::sync::Arc::clone(&clones) },
            ];
            let b = [CountedItem { tag: 3, bytes: 30, clones: alloc::sync::Arc::clone(&clones) }];

            let empty = Context::<CountedItem>::try_from_slices(&[]);
            assert!(empty.is_ok_and(|c| c.is_empty() && c.total_payload_bytes() == 0));

            let ok = Context::try_from_slices(&[&a[..], &b[..]]);
            assert!(ok.is_ok());
            if let Ok(ctx) = ok {
                assert_eq!(ctx.len(), 3);
                assert_eq!(ctx.total_payload_bytes(), 60);
                assert_eq!(ctx.items()[0].tag, 1);
                assert_eq!(ctx.items()[1].tag, 2);
                assert_eq!(ctx.items()[2].tag, 3);
            }
            assert_eq!(clones.load(Ordering::Relaxed), 3);

            // Item count overflow (> MAX_CONTEXT_ITEMS) rejects with zero clones.
            clones.store(0, Ordering::Relaxed);
            let full: Vec<CountedItem> = (0..MAX_CONTEXT_ITEMS)
                .map(|_| CountedItem { tag: 7, bytes: 1, clones: alloc::sync::Arc::clone(&clones) })
                .collect();
            let extra =
                [CountedItem { tag: 8, bytes: 1, clones: alloc::sync::Arc::clone(&clones) }];
            assert_eq!(
                Context::try_from_slices(&[full.as_slice(), extra.as_slice()]),
                Err(ContextError::LimitExceeded)
            );
            assert_eq!(clones.load(Ordering::Relaxed), 0);

            // Byte limit overflow (> MAX_CONTEXT_TOTAL_BYTES) rejects with zero clones.
            let half = [CountedItem {
                tag: 9,
                bytes: MAX_CONTEXT_TOTAL_BYTES,
                clones: alloc::sync::Arc::clone(&clones),
            }];
            assert_eq!(
                Context::try_from_slices(&[half.as_slice(), extra.as_slice()]),
                Err(ContextError::ByteLimitExceeded)
            );
            assert_eq!(clones.load(Ordering::Relaxed), 0);
        }
    }

    mod try_singleton {
        use super::*;

        #[test]
        fn creates_bounded_single_item_context_and_rejects_oversized_item() {
            let ctx = Context::try_singleton("goal");
            assert!(ctx.is_ok());
            if let Ok(ctx) = ctx {
                assert_eq!(ctx.len(), 1);
                assert!(!ctx.is_empty());
                assert_eq!(ctx.items(), &["goal"]);
                assert_eq!(ctx.total_payload_bytes(), 4);
            }
            let huge = MeasuredItem { tag: 1, bytes: MAX_CONTEXT_TOTAL_BYTES + 1 };
            assert_eq!(Context::try_singleton(huge), Err(ContextError::ByteLimitExceeded));
        }
    }

    mod from_static_str {
        use super::*;

        #[test]
        fn constructs_single_item_string_context_from_bounded_static_str() {
            let bounded = BoundedStaticStr::try_new("goal");
            assert!(bounded.is_some());
            if let Some(bounded) = bounded {
                let ctx = Context::from_static_str(bounded);
                assert_eq!(ctx.len(), 1);
                assert_eq!(ctx.items(), &["goal".to_string()]);
                assert_eq!(ctx.total_payload_bytes(), 4);
            }
        }
    }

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

        fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
            self.bytes.feed_canonical_bytes(sink);
        }
    }

    mod extend {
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
                assert_eq!(base.extend(&over), Err(ContextError::ByteLimitExceeded));
                assert_eq!(clones.load(Ordering::Relaxed), 0);

                let full = Context::try_new(vec![0u8; MAX_CONTEXT_ITEMS]).ok()?;
                assert_eq!(full.extend(&[1u8]), Err(ContextError::LimitExceeded));

                // Exact MAX_CONTEXT_ITEMS boundary (255 + 1 = 256 succeeds; 255 + 2 fails).
                let almost_full = Context::try_new(vec![0u8; MAX_CONTEXT_ITEMS - 1]).ok()?;
                let exact_full = almost_full.extend(&[1u8]).ok()?;
                assert_eq!(exact_full.len(), MAX_CONTEXT_ITEMS);
                assert_eq!(almost_full.extend(&[1u8, 2u8]), Err(ContextError::LimitExceeded));

                let fits = [make(3, MAX_CONTEXT_TOTAL_BYTES / 2 - 1)];
                let extended = base.extend(&fits).ok()?;
                assert_eq!(extended.len(), 2);
                assert_eq!(extended.total_payload_bytes(), MAX_CONTEXT_TOTAL_BYTES);
                assert_eq!(clones.load(Ordering::Relaxed), 2);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_all_error_and_success_paths_on_single_item_type() {
            let ok_item = MeasuredItem { tag: 1, bytes: 4 };
            let huge_item = MeasuredItem { tag: 2, bytes: MAX_CONTEXT_TOTAL_BYTES + 1 };

            let full = Context::try_new(vec![ok_item; MAX_CONTEXT_ITEMS]);
            let small = Context::try_new(vec![ok_item]);
            let checked = full.ok().zip(small.ok()).map(|(full, small)| {
                assert_eq!(full.extend(&[ok_item]), Err(ContextError::LimitExceeded));
                assert_eq!(small.extend(&[huge_item]), Err(ContextError::ByteLimitExceeded));
                assert_eq!(small.extend(&[ok_item]).map(|c| c.len()), Ok(2));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod join {
        use super::*;

        #[test]
        fn rejects_empty_item_and_byte_overflows_with_zero_clones() {
            let checked = (|| -> Option<()> {
                assert_eq!(Context::<u8>::join(&[]), Err(ContextError::EmptyJoin));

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
                assert_eq!(Context::join(&[&left, &right]), Err(ContextError::ByteLimitExceeded));
                assert_eq!(clones.load(Ordering::Relaxed), 0);

                let big_a = Context::try_new((0..200u16).collect()).ok()?;
                let big_b = Context::try_new((1000..1200u16).collect()).ok()?;
                assert_eq!(Context::join(&[&big_a, &big_b]), Err(ContextError::LimitExceeded));

                // Exact MAX_CONTEXT_ITEMS disjoint join boundary (128 + 128 = 256; 128 + 129 fails).
                let half = MAX_CONTEXT_ITEMS / 2;
                let half_a = Context::try_new((0..u16::try_from(half).ok()?).collect()).ok()?;
                let half_b =
                    Context::try_new((1000..1000 + u16::try_from(half).ok()?).collect()).ok()?;
                let exact_join = Context::join(&[&half_a, &half_b]).ok()?;
                assert_eq!(exact_join.len(), MAX_CONTEXT_ITEMS);
                let over_b =
                    Context::try_new((1000..1000 + u16::try_from(half + 1).ok()?).collect())
                        .ok()?;
                assert_eq!(Context::join(&[&half_a, &over_b]), Err(ContextError::LimitExceeded));

                let small_l = Context::try_new(vec![make(0, 10), make(1, 20)]).ok()?;
                let small_r = Context::try_new(vec![make(0, 10), make(2, 30)]).ok()?;
                let joined = Context::join(&[&small_l, &small_r]).ok()?;
                assert_eq!(joined.len(), 3);
                assert_eq!(joined.total_payload_bytes(), 60);
                assert_eq!(clones.load(Ordering::Relaxed), 3);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_all_error_and_success_paths_on_single_item_type() {
            let ok_item = MeasuredItem { tag: 1, bytes: 4 };
            let half_item_a = MeasuredItem { tag: 2, bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1 };
            let half_item_b = MeasuredItem { tag: 3, bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1 };

            let full = Context::try_new(vec![ok_item; MAX_CONTEXT_ITEMS]);
            let half_a = Context::try_new(vec![half_item_a]);
            let half_b = Context::try_new(vec![half_item_b]);
            let checked =
                full.ok().zip(half_a.ok()).zip(half_b.ok()).map(|((full, half_a), half_b)| {
                    assert_eq!(Context::<MeasuredItem>::join(&[]), Err(ContextError::EmptyJoin));
                    let full_b = Context::try_new(vec![
                        MeasuredItem { tag: 9, bytes: 4 };
                        MAX_CONTEXT_ITEMS
                    ]);
                    if let Ok(full_b) = full_b {
                        assert_eq!(
                            Context::join(&[&full, &full_b]),
                            Err(ContextError::LimitExceeded)
                        );
                    }
                    assert_eq!(
                        Context::join(&[&half_a, &half_b]),
                        Err(ContextError::ByteLimitExceeded)
                    );
                    assert_eq!(Context::join(&[&half_a]).map(|c| c.len()), Ok(1));
                    assert_eq!(Context::join(&[&half_a, &half_a]).map(|c| c.len()), Ok(1));
                    let small_a =
                        Context::try_new(vec![ok_item, MeasuredItem { tag: 4, bytes: 4 }]);
                    let small_b =
                        Context::try_new(vec![ok_item, MeasuredItem { tag: 5, bytes: 4 }]);
                    if let (Ok(small_a), Ok(small_b)) = (small_a, small_b) {
                        assert_eq!(Context::join(&[&small_a, &small_b]).map(|c| c.len()), Ok(3));
                    }
                });
            assert_eq!(checked, Some(()));
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::*;

            #[test]
            fn rejects_non_sequence_bad_item_and_oversized_wire_shapes() {
                assert!(serde_json::from_str::<Context<u8>>("123").is_err());
                assert_eq!(
                    serde_json::from_str::<Context<u8>>("[1,2]").ok().map(|c| c.len()),
                    Some(2)
                );
                assert!(serde_json::from_str::<Context<u8>>(r#"["not-a-u8"]"#).is_err());
                let oversized =
                    serde_json::to_string(&vec![0u8; MAX_CONTEXT_ITEMS + 1]).unwrap_or_default();
                assert!(serde_json::from_str::<Context<u8>>(&oversized).is_err());

                let over_bytes = serde_json::to_string(&vec![
                    "a".repeat(MAX_CONTEXT_TOTAL_BYTES / 2 + 1),
                    "b".repeat(MAX_CONTEXT_TOTAL_BYTES / 2 + 1),
                ])
                .unwrap_or_default();
                let byte_err = serde_json::from_str::<Context<alloc::string::String>>(&over_bytes);
                assert!(byte_err.is_err());
            }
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

                fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                    self.0.feed_canonical_bytes(sink);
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
                assert_eq!(store.max_payload_bytes(), 0);
                assert_eq!(store.next_id(), Some(ContextId::const_new::<1>()));
                let c1 = Context::try_new(vec!["alpha".into()]).ok()?;
                let id1 = store.intern(c1.clone()).ok()?;
                assert_eq!(store.max_payload_bytes(), 5);
                assert_eq!(id1, ContextId::const_new::<1>());
                assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));
                assert_eq!(store.intern(c1), Ok(id1));
                assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));

                assert_eq!(
                    Context::try_new(vec!["x".repeat(MAX_CONTEXT_TOTAL_BYTES), "!".into()]),
                    Err(ContextError::ByteLimitExceeded)
                );
                assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));

                let max_id = ContextId::const_new::<9_223_372_036_854_775_807>();
                let mut at_max = ContextStore::<u8>::with_start_id(max_id);
                assert_eq!(at_max.next_id(), Some(max_id));
                assert_eq!(at_max.intern(Context::try_new(vec![1]).ok()?), Ok(max_id));
                assert_eq!(at_max.next_id(), None);
                assert_eq!(
                    at_max.intern(Context::try_new(vec![2]).ok()?),
                    Err(ContextError::LimitExceeded)
                );
                assert_eq!(at_max.next_id(), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_store_capacity_and_resolves_hash_collisions() {
            let checked = (|| -> Option<()> {
                // Capacity limit fails closed without advancing next_id.
                let entries = measured_entries(MAX_CONTEXT_STORE_ENTRIES);
                let mut full_store = ContextStore::from_entries(entries).ok()?;
                let next_before = full_store.next_id();
                let extra =
                    Context::try_new(vec![MeasuredItem { tag: u32::MAX, bytes: 1 }]).ok()?;
                assert_eq!(full_store.intern(extra), Err(ContextError::StoreCapacityExceeded));
                assert_eq!(full_store.next_id(), next_before);

                // Distinct values sharing an identical hash get distinct IDs; duplicate reuses ID.
                let mut col = ContextStore::<CollidingByte>::new();
                let a = Context::try_new(vec![CollidingByte(1)]).ok()?;
                let b = Context::try_new(vec![CollidingByte(2)]).ok()?;
                let id_a = col.intern(a.clone()).ok()?;
                let id_b = col.intern(b.clone()).ok()?;
                assert_eq!(id_a, ContextId::const_new::<1>());
                assert_eq!(id_b, ContextId::const_new::<2>());
                assert_eq!(col.next_id(), Some(ContextId::const_new::<3>()));
                assert_eq!(col.intern(a), Ok(id_a));
                assert_eq!(col.intern(b), Ok(id_b));
                assert_eq!(col.next_id(), Some(ContextId::const_new::<3>()));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn avoids_spurious_eq_checks_for_uniform_byte_family() {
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

                fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                    self.byte.feed_canonical_bytes(sink);
                }
            }

            let checked = (|| -> Option<()> {
                let eq_calls = alloc::sync::Arc::new(AtomicUsize::new(0));
                let make_ctx = |byte: u8| {
                    let items: Vec<EqCountedByte> = (0..256)
                        .map(|_| EqCountedByte {
                            byte,
                            eq_calls: alloc::sync::Arc::clone(&eq_calls),
                        })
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

                // 192 distinct repeated-byte contexts intern without spurious
                // full-context equality comparisons during insertion or resize.
                assert_eq!(store.len(), 192);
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
    }

    mod intern_with_persist {
        use super::*;

        #[test]
        fn persists_fresh_valid_entries_and_rolls_back_on_error_or_rejection() {
            let checked = (|| -> Option<()> {
                let mut store = ContextStore::<alloc::string::String>::new();
                let ok_ctx = Context::try_new(vec!["hello".into()]).ok()?;
                assert_eq!(
                    Context::try_new(vec!["a".repeat(MAX_CONTEXT_TOTAL_BYTES), "b".into()]),
                    Err(ContextError::ByteLimitExceeded)
                );

                let mut calls = 0usize;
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

        #[test]
        fn covers_byte_limit_persist_duplicate_range_and_capacity_on_single_monomorphization() {
            fn intern_once(
                store: &mut ContextStore<MeasuredItem>,
                ctx: Context<MeasuredItem>,
                fail_persist: bool,
            ) -> Result<Result<ContextId, ContextError>, &'static str> {
                store.intern_with_persist(
                    ctx,
                    |_, _| if fail_persist { Err("persist") } else { Ok(()) },
                )
            }

            let checked = (|| -> Option<()> {
                let ok_ctx = Context::try_new(vec![MeasuredItem { tag: 1, bytes: 1 }]).ok()?;
                assert_eq!(
                    Context::try_new(vec![MeasuredItem {
                        tag: 2,
                        bytes: MAX_CONTEXT_TOTAL_BYTES + 1,
                    }]),
                    Err(ContextError::ByteLimitExceeded)
                );
                let mut store: ContextStore<MeasuredItem> = ContextStore::new();
                assert_eq!(intern_once(&mut store, ok_ctx.clone(), true), Err("persist"));
                assert_eq!(store.next_id(), Some(ContextId::const_new::<1>()));
                assert_eq!(
                    intern_once(&mut store, ok_ctx.clone(), false),
                    Ok(Ok(ContextId::const_new::<1>()))
                );
                assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));
                assert_eq!(
                    intern_once(&mut store, ok_ctx.clone(), true),
                    Ok(Ok(ContextId::const_new::<1>()))
                );
                assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));

                let mut max_store: ContextStore<MeasuredItem> = ContextStore::with_start_id(
                    ContextId::const_new::<9_223_372_036_854_775_807>(),
                );
                assert!(matches!(intern_once(&mut max_store, ok_ctx, false), Ok(Ok(_))));
                assert_eq!(max_store.next_id(), None);
                let next_ctx = Context::try_new(vec![MeasuredItem { tag: 3, bytes: 1 }]).ok()?;
                assert_eq!(
                    intern_once(&mut max_store, next_ctx, false),
                    Ok(Err(ContextError::LimitExceeded))
                );
                assert_eq!(max_store.next_id(), None);

                let entries = measured_entries(MAX_CONTEXT_STORE_ENTRIES);
                let mut full_store = ContextStore::from_entries(entries).ok()?;
                let full_next = full_store.next_id();
                let extra_ctx =
                    Context::try_new(vec![MeasuredItem { tag: u32::MAX, bytes: 1 }]).ok()?;
                assert_eq!(
                    intern_once(&mut full_store, extra_ctx, false),
                    Ok(Err(ContextError::StoreCapacityExceeded))
                );
                assert_eq!(full_store.next_id(), full_next);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn resolves_hash_collisions_and_skips_persist_only_for_equal_values() {
            let checked = (|| -> Option<()> {
                let mut store = ContextStore::<CollidingByte>::new();
                let a = Context::try_new(vec![CollidingByte(1)]).ok()?;
                let b = Context::try_new(vec![CollidingByte(2)]).ok()?;

                let mut calls = 0usize;
                assert_eq!(
                    store.intern_with_persist(a.clone(), |id, _| -> Result<(), &'static str> {
                        calls += 1;
                        assert_eq!(id, ContextId::const_new::<1>());
                        Ok(())
                    }),
                    Ok(Ok(ContextId::const_new::<1>()))
                );
                assert_eq!(calls, 1);
                assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));

                // Failed persist of distinct colliding value preserves store & next_id.
                assert_eq!(
                    store.intern_with_persist(b.clone(), |id, _| {
                        calls += 1;
                        assert_eq!(id, ContextId::const_new::<2>());
                        Err("disk")
                    }),
                    Err("disk")
                );
                assert_eq!(calls, 2);
                assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));
                assert_eq!(store.find_id(&b), None);

                // Succeeding persist of distinct colliding value commits under a fresh ID.
                assert_eq!(
                    store.intern_with_persist(b.clone(), |id, _| -> Result<(), &'static str> {
                        calls += 1;
                        assert_eq!(id, ContextId::const_new::<2>());
                        Ok(())
                    }),
                    Ok(Ok(ContextId::const_new::<2>()))
                );
                assert_eq!(calls, 3);
                assert_eq!(store.next_id(), Some(ContextId::const_new::<3>()));

                // Re-interning either colliding value skips persist and returns existing ID.
                assert_eq!(
                    store.intern_with_persist(a, |_, _| -> Result<(), &'static str> {
                        calls += 1;
                        Ok(())
                    }),
                    Ok(Ok(ContextId::const_new::<1>()))
                );
                assert_eq!(
                    store.intern_with_persist(b, |_, _| -> Result<(), &'static str> {
                        calls += 1;
                        Ok(())
                    }),
                    Ok(Ok(ContextId::const_new::<2>()))
                );
                assert_eq!(calls, 3);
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
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_all_validation_and_capacity_errors_on_single_vec_monomorphization() {
            let checked = (|| -> Option<()> {
                let ok_ctx = Context::try_new(vec![MeasuredItem { tag: 1, bytes: 1 }]).ok()?;

                let dup_id_vec = vec![
                    (ContextId::const_new::<1>(), ok_ctx.clone()),
                    (ContextId::const_new::<1>(), ok_ctx.clone()),
                ];
                assert!(matches!(
                    ContextStore::from_entries(dup_id_vec),
                    Err(ContextStoreError::DuplicateId(_))
                ));

                let dup_ctx_vec = vec![
                    (ContextId::const_new::<1>(), ok_ctx.clone()),
                    (ContextId::const_new::<2>(), ok_ctx),
                ];
                assert!(matches!(
                    ContextStore::from_entries(dup_ctx_vec),
                    Err(ContextStoreError::DuplicateContext { .. })
                ));

                let mut entries = measured_entries(MAX_CONTEXT_STORE_ENTRIES);
                assert!(ContextStore::from_entries(entries.clone()).is_ok());
                let extra_ctx =
                    Context::try_new(vec![MeasuredItem { tag: u32::MAX, bytes: 1 }]).ok()?;
                let extra_id =
                    ContextId::try_from_u64(u64::try_from(MAX_CONTEXT_STORE_ENTRIES + 1).ok()?)?;
                entries.push((extra_id, extra_ctx));
                assert!(matches!(
                    ContextStore::from_entries(entries),
                    Err(ContextStoreError::CapacityExceeded { .. })
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn computes_exact_next_id_boundaries_and_resolves_hash_collisions() {
            let checked = (|| -> Option<()> {
                let empty: ContextStore<CollidingByte> =
                    ContextStore::from_entries(Vec::new()).ok()?;
                assert_eq!(empty.next_id(), Some(ContextId::const_new::<1>()));

                let a = Context::try_new(vec![CollidingByte(1)]).ok()?;
                let b = Context::try_new(vec![CollidingByte(2)]).ok()?;
                let max_id = ContextId::const_new::<9_223_372_036_854_775_807>();
                let at_max = ContextStore::from_entries([
                    (ContextId::const_new::<4>(), a.clone()),
                    (max_id, b.clone()),
                ])
                .ok()?;
                assert_eq!(at_max.next_id(), None);
                assert_eq!(at_max.find_id(&a), Some(ContextId::const_new::<4>()));
                assert_eq!(at_max.find_id(&b), Some(max_id));

                assert_eq!(
                    ContextStore::from_entries([
                        (ContextId::const_new::<4>(), a.clone()),
                        (ContextId::const_new::<9>(), a),
                    ]),
                    Err(ContextStoreError::DuplicateContext {
                        existing: ContextId::const_new::<4>(),
                        duplicate: ContextId::const_new::<9>(),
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

        #[test]
        fn enforces_capacity_duplicate_byte_limit_and_hash_collision_contracts() {
            let checked = (|| -> Option<()> {
                let id1 = ContextId::const_new::<1>();
                let id2 = ContextId::const_new::<2>();
                let id10 = ContextId::const_new::<10>();

                // Hash-colliding distinct values succeed and preserve explicit watermark.
                let a = Context::try_new(vec![CollidingByte(1)]).ok()?;
                let b = Context::try_new(vec![CollidingByte(2)]).ok()?;
                let col = ContextStore::from_entries_with_next_id(
                    [(id1, a.clone()), (id2, b.clone())],
                    Some(id10),
                )
                .ok()?;
                assert_eq!(col.next_id(), Some(id10));
                assert_eq!(col.find_id(&a), Some(id1));
                assert_eq!(col.find_id(&b), Some(id2));

                // DuplicateId fails closed.
                assert_eq!(
                    ContextStore::from_entries_with_next_id(
                        [(id1, a.clone()), (id1, b)],
                        Some(id10)
                    ),
                    Err(ContextStoreError::DuplicateId(id1))
                );

                // DuplicateContext (same hash + equal value) fails closed.
                assert_eq!(
                    ContextStore::from_entries_with_next_id(
                        [(id1, a.clone()), (id2, a)],
                        Some(id10)
                    ),
                    Err(ContextStoreError::DuplicateContext { existing: id1, duplicate: id2 })
                );

                // CapacityExceeded fails closed.
                let mut entries = measured_entries(MAX_CONTEXT_STORE_ENTRIES);
                let extra_ctx =
                    Context::try_new(vec![MeasuredItem { tag: u32::MAX, bytes: 1 }]).ok()?;
                let extra_id =
                    ContextId::try_from_u64(u64::try_from(MAX_CONTEXT_STORE_ENTRIES + 1).ok()?)?;
                entries.push((extra_id, extra_ctx));
                assert!(matches!(
                    ContextStore::from_entries_with_next_id(entries, None),
                    Err(ContextStoreError::CapacityExceeded { .. })
                ));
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

                // Deep clone chain past the 16-hop lineage depth resets cleanly and fails closed.
                let mut deep = s0.clone();
                for _ in 0..=16usize {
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

    mod partial_eq {
        mod eq {
            use super::super::*;

            #[test]
            fn distinguishes_same_next_id_with_different_entry_counts() {
                let mut populated: ContextStore<u32> = ContextStore::new();
                let inserted = Context::try_new(vec![1]).and_then(|ctx| populated.intern(ctx));
                assert!(inserted.is_ok());

                let empty_same_next: ContextStore<u32> =
                    ContextStore::with_start_id(ContextId::const_new::<2>());
                assert_eq!(populated, populated.clone());
                assert_ne!(populated, empty_same_next);
                assert_ne!(populated, ContextStore::new());
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CollidingByte(u8);

impl core::hash::Hash for CollidingByte {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        state.write_u8(0xAA);
    }
}

impl ContextItemBytes for CollidingByte {
    fn context_item_bytes(&self) -> usize {
        1
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        self.0.feed_canonical_bytes(sink);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct MeasuredItem {
    tag: u32,
    bytes: usize,
}

impl ContextItemBytes for MeasuredItem {
    fn context_item_bytes(&self) -> usize {
        self.bytes
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        self.tag.feed_canonical_bytes(sink);
        self.bytes.feed_canonical_bytes(sink);
    }
}

fn measured_entries(count: usize) -> Vec<(ContextId, Context<MeasuredItem>)> {
    let mut entries = Vec::with_capacity(count + 1);
    for i in 0..count {
        let id = ContextId::try_from_u64(u64::try_from(i + 1).unwrap_or(1));
        let ctx =
            Context::try_new(vec![MeasuredItem { tag: u32::try_from(i).unwrap_or(0), bytes: 1 }]);
        if let (Some(id), Ok(ctx)) = (id, ctx) {
            entries.push((id, ctx));
        }
    }
    assert_eq!(entries.len(), count);
    entries
}

mod context_item_bytes {
    use alloc::borrow::Cow;
    use alloc::boxed::Box;
    use alloc::string::ToString;
    use alloc::vec::Vec;

    use super::ContextItemBytes;

    fn collect_bytes<T: ContextItemBytes + ?Sized>(value: &T) -> Vec<u8> {
        let mut out = Vec::new();
        value.feed_canonical_bytes(&mut |chunk| out.extend_from_slice(chunk));
        out
    }

    #[test]
    fn byte_slice_returns_slice_length_and_feeds_canonical_bytes_for_all_builtin_impls() {
        let slice: &[u8] = b"hello";
        assert_eq!(slice.context_item_bytes(), 5);
        assert_eq!(collect_bytes(slice), [5u64.to_le_bytes().as_slice(), b"hello"].concat());
        assert_eq!(collect_bytes(&b"hi".to_vec()), [2u64.to_le_bytes().as_slice(), b"hi"].concat());
        assert_eq!(collect_bytes("ab"), [2u64.to_le_bytes().as_slice(), b"ab"].concat());
        assert_eq!(
            collect_bytes(&"ab".to_string()),
            [2u64.to_le_bytes().as_slice(), b"ab"].concat()
        );
        let r: &&str = &"x";
        assert_eq!(collect_bytes(r), [1u64.to_le_bytes().as_slice(), b"x"].concat());
        assert_eq!(collect_bytes(&Box::new(7u8)), [7u8]);
        let cow: Cow<'_, str> = Cow::Borrowed("c");
        assert_eq!(collect_bytes(&cow), [1u64.to_le_bytes().as_slice(), b"c"].concat());
        assert_eq!(collect_bytes(&Option::<u8>::None), [0u8]);
        assert_eq!(collect_bytes(&Some(9u8)), [1u8, 9u8]);
        assert_eq!(collect_bytes(&1u8), [1u8]);
        assert_eq!(collect_bytes(&2u16), 2u16.to_le_bytes());
        assert_eq!(collect_bytes(&3u32), 3u32.to_le_bytes());
        assert_eq!(collect_bytes(&4u64), 4u64.to_le_bytes());
        assert_eq!(collect_bytes(&5u128), 5u128.to_le_bytes());
        assert_eq!(collect_bytes(&(-1i8)), (-1i8).to_le_bytes());
        assert_eq!(collect_bytes(&(-2i16)), (-2i16).to_le_bytes());
        assert_eq!(collect_bytes(&(-3i32)), (-3i32).to_le_bytes());
        assert_eq!(collect_bytes(&(-4i64)), (-4i64).to_le_bytes());
        assert_eq!(collect_bytes(&(-5i128)), (-5i128).to_le_bytes());
        assert_eq!(collect_bytes(&6usize), 6u64.to_le_bytes());
        assert_eq!(collect_bytes(&(-6isize)), (-6i64).to_le_bytes());
        assert_eq!((-6isize).context_item_bytes(), core::mem::size_of::<isize>());
        assert_eq!(collect_bytes(&true), [1u8]);
        assert_eq!(true.context_item_bytes(), core::mem::size_of::<bool>());
        assert_eq!(collect_bytes(&'A'), u32::from('A').to_le_bytes());
        assert_eq!('A'.context_item_bytes(), core::mem::size_of::<char>());
        assert_eq!(collect_bytes(&()), b"");
        assert_eq!(().context_item_bytes(), 0);
    }
}

mod context_store_error {
    mod display {
        mod fmt {
            use super::super::super::ContextStoreError;
            use alloc::string::ToString;

            #[test]
            fn formats_capacity_exceeded_variant() {
                let cap_err = ContextStoreError::CapacityExceeded { count: 65_538, max: 65_537 };
                assert!(cap_err.to_string().contains("exceeds maximum 65537"));
            }
        }
    }
}

#[cfg(feature = "serde")]
mod context_error {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::ContextError;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<ContextError>("123").is_err());
            }
        }
    }
}

mod context_single_type_paths {
    use alloc::string::String;
    use alloc::vec;

    use super::{Context, ContextError, MAX_CONTEXT_ITEMS, MAX_CONTEXT_TOTAL_BYTES};

    #[test]
    fn try_new_and_try_singleton_cover_all_outcomes_for_string_items() {
        assert_eq!(
            Context::<String>::try_new(vec![String::from("ok")]).map(|ctx| ctx.len()),
            Ok(1)
        );
        assert_eq!(
            Context::<String>::try_new(vec![String::new(); MAX_CONTEXT_ITEMS + 1]),
            Err(ContextError::LimitExceeded)
        );
        assert_eq!(
            Context::<String>::try_new(vec!["a".repeat(MAX_CONTEXT_TOTAL_BYTES + 1)]),
            Err(ContextError::ByteLimitExceeded)
        );
        assert_eq!(
            Context::<String>::try_singleton(String::from("one")).map(|ctx| ctx.len()),
            Ok(1)
        );
        assert_eq!(
            Context::<String>::try_singleton("a".repeat(MAX_CONTEXT_TOTAL_BYTES + 1)),
            Err(ContextError::ByteLimitExceeded)
        );
    }
}
