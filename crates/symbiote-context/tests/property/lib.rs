use alloc::vec;
use alloc::vec::Vec;

use proptest::prelude::*;

use super::{
    Context, ContextError, ContextId, ContextItemBytes, ContextStore, ContextStoreError,
    MAX_CONTEXT_ITEMS, MAX_CONTEXT_TOTAL_BYTES, check_slices_byte_limit, common_prefix_len,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PropCollidingByte(u8);

impl core::hash::Hash for PropCollidingByte {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        state.write_u8(0xAA);
    }
}

impl ContextItemBytes for PropCollidingByte {
    fn context_item_bytes(&self) -> usize {
        1
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        self.0.feed_canonical_bytes(sink);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PropSyntheticBytes(usize);

impl ContextItemBytes for PropSyntheticBytes {
    fn context_item_bytes(&self) -> usize {
        self.0
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        self.0.feed_canonical_bytes(sink);
    }
}

mod check_slices_byte_limit {
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_sum_across_arbitrary_slice_partitions(
            groups in prop::collection::vec(
                prop::collection::vec(
                    prop_oneof![
                        0usize..=1024,
                        (MAX_CONTEXT_TOTAL_BYTES / 2 - 2)..=(MAX_CONTEXT_TOTAL_BYTES / 2 + 2),
                    ],
                    0..=4,
                ),
                0..=6,
            ),
        ) {
            let owned: Vec<Vec<PropSyntheticBytes>> = groups
                .iter()
                .map(|g| g.iter().copied().map(PropSyntheticBytes).collect())
                .collect();
            let slices: Vec<&[PropSyntheticBytes]> = owned.iter().map(Vec::as_slice).collect();
            let sum: u128 = groups
                .iter()
                .flatten()
                .map(|&n| u128::try_from(n).unwrap_or(0))
                .sum();
            let max_u128 = u128::try_from(MAX_CONTEXT_TOTAL_BYTES).unwrap_or(0);
            if sum <= max_u128 {
                prop_assert_eq!(
                    check_slices_byte_limit(&slices),
                    Ok(usize::try_from(sum).unwrap_or(0))
                );
            } else {
                prop_assert_eq!(
                    check_slices_byte_limit(&slices),
                    Err(ContextError::ByteLimitExceeded)
                );
            }
        }
    }
}

mod context {
    use super::*;

    mod try_singleton {
        use super::*;

        proptest! {
            #[test]
            fn always_holds_single_bounded_item(item in any::<u64>()) {
                let res = Context::try_singleton(item);
                prop_assert!(res.is_ok());
                if let Ok(ctx) = res {
                    prop_assert_eq!(ctx.len(), 1);
                    prop_assert!(!ctx.is_empty());
                    prop_assert_eq!(ctx.items(), &[item]);
                    prop_assert_eq!(ctx.total_payload_bytes(), core::mem::size_of::<u64>());
                }
            }
        }
    }

    mod extend {
        use super::*;

        proptest! {
            #[test]
            fn enforces_byte_limit_contract_by_construction(
                base_sizes in prop::collection::vec(0usize..=MAX_CONTEXT_TOTAL_BYTES / 2, 0..=8),
                suffix_sizes in prop::collection::vec(0usize..=MAX_CONTEXT_TOTAL_BYTES / 2, 0..=8),
            ) {
                let base_items: Vec<PropSyntheticBytes> =
                    base_sizes.iter().copied().map(PropSyntheticBytes).collect();
                let suffix_items: Vec<PropSyntheticBytes> =
                    suffix_sizes.iter().copied().map(PropSyntheticBytes).collect();
                if let Ok(base) = Context::try_new(base_items) {
                    let sum: u128 = base_sizes
                        .iter()
                        .chain(suffix_sizes.iter())
                        .map(|&n| u128::try_from(n).unwrap_or(0))
                        .sum();
                    let res = base.extend(&suffix_items);
                    if sum <= u128::try_from(MAX_CONTEXT_TOTAL_BYTES).unwrap_or(0) {
                        prop_assert!(res.is_ok());
                        if let Ok(ctx) = res {
                            prop_assert_eq!(
                                ctx.total_payload_bytes(),
                                usize::try_from(sum).unwrap_or(0)
                            );
                        }
                    } else {
                        prop_assert_eq!(res, Err(ContextError::ByteLimitExceeded));
                    }
                }
            }

            #[test]
            fn enforces_exact_item_count_boundary_at_max_context_items(
                base_len in (MAX_CONTEXT_ITEMS - 2)..=MAX_CONTEXT_ITEMS,
                suffix_len in 0usize..=3,
            ) {
                let base = Context::try_new(vec![1u8; base_len]);
                prop_assert!(base.is_ok());
                if let Ok(base) = base {
                    let suffix = vec![2u8; suffix_len];
                    let res = base.extend(&suffix);
                    if base_len + suffix_len <= MAX_CONTEXT_ITEMS {
                        prop_assert_eq!(res.map(|c| c.len()), Ok(base_len + suffix_len));
                    } else {
                        prop_assert_eq!(res, Err(ContextError::LimitExceeded));
                    }
                }
            }
        }
    }

    mod join {
        use super::*;

        proptest! {
            #[test]
            fn enforces_byte_limit_contract_on_joined_contexts(
                raw_inputs in prop::collection::vec(
                    prop::collection::vec(
                        prop_oneof![
                            0usize..=1024,
                            (MAX_CONTEXT_TOTAL_BYTES / 2 - 2)..=(MAX_CONTEXT_TOTAL_BYTES / 2 + 2),
                        ],
                        0..=4,
                    ),
                    1..=5,
                ),
            ) {
                let contexts: Vec<Context<PropSyntheticBytes>> = raw_inputs
                    .iter()
                    .filter_map(|items| {
                        Context::try_new(
                            items.iter().copied().map(PropSyntheticBytes).collect(),
                        )
                        .ok()
                    })
                    .collect();
                let refs: Vec<&Context<PropSyntheticBytes>> = contexts.iter().collect();
                let joined = Context::join(&refs);
                if let Ok(ctx) = joined {
                    prop_assert!(ctx.len() <= MAX_CONTEXT_ITEMS);
                    prop_assert!(ctx.total_payload_bytes() <= MAX_CONTEXT_TOTAL_BYTES);
                    let expected_bytes: usize =
                        ctx.items().iter().map(ContextItemBytes::context_item_bytes).sum();
                    prop_assert_eq!(ctx.total_payload_bytes(), expected_bytes);
                }
            }

            #[test]
            fn enforces_exact_disjoint_join_count_boundary_at_max_context_items(
                left_len in (MAX_CONTEXT_ITEMS / 2 - 2)..=(MAX_CONTEXT_ITEMS / 2 + 2),
                right_len in (MAX_CONTEXT_ITEMS / 2 - 2)..=(MAX_CONTEXT_ITEMS / 2 + 2),
            ) {
                let left = Context::try_new((0..u16::try_from(left_len).unwrap_or(0)).collect());
                let right = Context::try_new(
                    (1000..1000 + u16::try_from(right_len).unwrap_or(0)).collect(),
                );
                prop_assert!(left.is_ok() && right.is_ok());
                if let (Ok(left), Ok(right)) = (left, right) {
                    let res = Context::join(&[&left, &right]);
                    if left_len + right_len <= MAX_CONTEXT_ITEMS {
                        prop_assert_eq!(res.map(|c| c.len()), Ok(left_len + right_len));
                    } else {
                        prop_assert_eq!(res, Err(ContextError::LimitExceeded));
                    }
                }
            }
        }
    }

    mod total_payload_bytes {
        use super::*;

        proptest! {
            #[test]
            fn accepts_iff_exact_sum_within_max_context_total_bytes(
                sizes in prop::collection::vec(
                    prop_oneof![
                        0usize..=4_096,
                        (MAX_CONTEXT_TOTAL_BYTES / 2 - 4)..=(MAX_CONTEXT_TOTAL_BYTES / 2 + 4),
                        (MAX_CONTEXT_TOTAL_BYTES - 2)..=(MAX_CONTEXT_TOTAL_BYTES + 2),
                    ],
                    0..=8,
                ),
            ) {
                let exact_sum: u128 = sizes.iter().map(|&n| u128::try_from(n).unwrap_or(0)).sum();
                let items: Vec<PropSyntheticBytes> =
                    sizes.into_iter().map(PropSyntheticBytes).collect();
                let res = Context::try_new(items);
                let max_u128 = u128::try_from(MAX_CONTEXT_TOTAL_BYTES).unwrap_or(0);
                if exact_sum <= max_u128 {
                    prop_assert!(res.is_ok());
                    if let Ok(ctx) = res {
                        prop_assert_eq!(
                            ctx.total_payload_bytes(),
                            usize::try_from(exact_sum).unwrap_or(0)
                        );
                    }
                } else {
                    prop_assert_eq!(res, Err(ContextError::ByteLimitExceeded));
                }
            }
        }
    }
    mod try_from_slices {
        use super::*;

        proptest! {
            #[test]
            fn concatenates_exact_items_and_enforces_item_and_byte_caps(
                chunks in prop::collection::vec(
                    prop::collection::vec(
                        prop_oneof![
                            0usize..=1024,
                            (MAX_CONTEXT_TOTAL_BYTES / 2)..=(MAX_CONTEXT_TOTAL_BYTES / 2 + 2),
                        ],
                        0..=90,
                    ),
                    0..=5,
                ),
            ) {
                let item_vecs: Vec<Vec<PropSyntheticBytes>> = chunks
                    .iter()
                    .map(|c| c.iter().copied().map(PropSyntheticBytes).collect())
                    .collect();
                let slices: Vec<&[PropSyntheticBytes]> =
                    item_vecs.iter().map(Vec::as_slice).collect();
                let total_items: usize = chunks.iter().map(Vec::len).sum();
                let total_bytes: u128 = chunks
                    .iter()
                    .flat_map(|c| c.iter())
                    .map(|&n| u128::try_from(n).unwrap_or(0))
                    .sum();
                let res = Context::try_from_slices(&slices);
                if total_items > MAX_CONTEXT_ITEMS {
                    prop_assert_eq!(res, Err(ContextError::LimitExceeded));
                } else if total_bytes > u128::try_from(MAX_CONTEXT_TOTAL_BYTES).unwrap_or(0) {
                    prop_assert_eq!(res, Err(ContextError::ByteLimitExceeded));
                } else {
                    let expected: Vec<PropSyntheticBytes> =
                        item_vecs.into_iter().flatten().collect();
                    prop_assert!(res.is_ok());
                    if let Ok(ctx) = res {
                        prop_assert_eq!(ctx.items(), expected.as_slice());
                        prop_assert_eq!(
                            ctx.total_payload_bytes(),
                            usize::try_from(total_bytes).unwrap_or(0)
                        );
                    }
                }
            }
        }
    }
}

mod context_store {
    use super::*;

    mod find_id {
        use super::*;

        proptest! {
            #[test]
            fn returns_assigned_id_for_present_contexts_and_none_for_absent(
                values in prop::collection::vec(0_u8..48, 0..=40),
                probe in 48_u8..64,
            ) {
                let mut store = ContextStore::<u8>::new();
                let mut expected = alloc::collections::BTreeMap::new();
                for v in values {
                    let ctx = Context::try_new(vec![v]);
                    prop_assert!(ctx.is_ok());
                    if let Ok(ctx) = ctx {
                        let id = store.intern(ctx.clone());
                        prop_assert!(id.is_ok());
                        if let Ok(id) = id {
                            let _ = expected.entry(v).or_insert(id);
                            prop_assert_eq!(store.find_id(&ctx), expected.get(&v).copied());
                        }
                    }
                }
                let absent = Context::try_new(vec![probe]);
                prop_assert!(absent.is_ok());
                if let Ok(absent) = absent {
                    prop_assert_eq!(store.find_id(&absent), None);
                }
            }
        }
    }

    mod intern {
        use super::*;

        proptest! {
            #[test]
            fn enforces_byte_limit_and_deduplicates_across_rehash_sizes(
                sizes in prop::collection::vec(
                    prop_oneof![
                        0usize..=1024,
                        (MAX_CONTEXT_TOTAL_BYTES - 2)..=(MAX_CONTEXT_TOTAL_BYTES + 2),
                    ],
                    0..=32,
                ),
            ) {
                let mut store = ContextStore::new();
                for size in sizes {
                    let ctx = Context::try_new(vec![PropSyntheticBytes(size)]);
                    if size <= MAX_CONTEXT_TOTAL_BYTES {
                        prop_assert!(ctx.is_ok());
                        if let Ok(ctx) = ctx {
                            let res = store.intern(ctx.clone());
                            prop_assert!(res.is_ok());
                            prop_assert_eq!(store.intern(ctx.clone()), res);
                            prop_assert_eq!(store.find_id(&ctx), res.ok());
                        }
                    } else {
                        prop_assert_eq!(ctx, Err(ContextError::ByteLimitExceeded));
                    }
                }
            }

            #[test]
            fn distinguishes_hash_colliding_values_and_advances_next_id(
                values in prop::collection::vec(0_u8..16, 0..=24),
            ) {
                let mut store = ContextStore::<PropCollidingByte>::new();
                let mut expected = alloc::collections::BTreeMap::new();
                let mut next_raw = 1_u64;
                for v in values {
                    let Ok(ctx) = Context::try_new(vec![PropCollidingByte(v)]) else {
                        return Err(TestCaseError::fail("failed to build colliding context"));
                    };
                    let res = store.intern(ctx.clone());
                    if let Some(&existing) = expected.get(&v) {
                        prop_assert_eq!(res, Ok(existing));
                    } else {
                        let Some(expected_id) = ContextId::try_from_u64(next_raw) else {
                            return Err(TestCaseError::fail("invalid next_raw"));
                        };
                        prop_assert_eq!(res, Ok(expected_id));
                        let _ = expected.insert(v, expected_id);
                        next_raw += 1;
                    }
                    prop_assert_eq!(store.next_id().map(ContextId::as_u64), Some(next_raw));
                    prop_assert_eq!(store.find_id(&ctx), expected.get(&v).copied());
                }
            }
        }
    }

    mod intern_with_persist {
        use super::*;

        proptest! {
            #[test]
            fn invokes_persist_only_for_fresh_valid_contexts_and_preserves_state_on_err(
                sizes in prop::collection::vec(
                    prop_oneof![
                        0usize..=64,
                        (MAX_CONTEXT_TOTAL_BYTES - 1)..=(MAX_CONTEXT_TOTAL_BYTES + 1),
                    ],
                    0..=24,
                ),
                fail_persist in any::<bool>(),
            ) {
                let mut store = ContextStore::<PropSyntheticBytes>::new();
                for size in sizes {
                    let ctx = Context::try_new(vec![PropSyntheticBytes(size)]);
                    if size > MAX_CONTEXT_TOTAL_BYTES {
                        prop_assert_eq!(ctx, Err(ContextError::ByteLimitExceeded));
                        continue;
                    }
                    prop_assert!(ctx.is_ok());
                    if let Ok(ctx) = ctx {
                        let already = store.find_id(&ctx);
                        let len_before = store.len();
                        let next_before = store.next_id();
                        let mut called = false;
                        let res = store.intern_with_persist(ctx.clone(), |_, _| {
                            called = true;
                            if fail_persist { Err("persist-err") } else { Ok(()) }
                        });
                        if let Some(existing) = already {
                            prop_assert_eq!(res, Ok(Ok(existing)));
                            prop_assert!(!called);
                            prop_assert_eq!(store.len(), len_before);
                        } else if fail_persist {
                            prop_assert_eq!(res, Err("persist-err"));
                            prop_assert!(called);
                            prop_assert_eq!(store.len(), len_before);
                            prop_assert_eq!(store.next_id(), next_before);
                        } else {
                            prop_assert!(matches!(res, Ok(Ok(_))));
                            prop_assert!(called);
                            prop_assert_eq!(store.len(), len_before + 1);
                        }
                    }
                }
            }

            #[test]
            fn distinguishes_hash_colliding_values_and_preserves_next_id_on_persist_err(
                steps in prop::collection::vec((0_u8..12, any::<bool>()), 0..=24),
            ) {
                let mut store = ContextStore::<PropCollidingByte>::new();
                for (val, fail_persist) in steps {
                    let Ok(ctx) = Context::try_new(vec![PropCollidingByte(val)]) else {
                        return Err(TestCaseError::fail("failed to build colliding context"));
                    };
                    let existing = store.find_id(&ctx);
                    let next_before = store.next_id();
                    let len_before = store.len();
                    let mut called = false;
                    let res = store.intern_with_persist(ctx.clone(), |_, _| {
                        called = true;
                        if fail_persist { Err("persist-err") } else { Ok(()) }
                    });
                    if let Some(id) = existing {
                        prop_assert_eq!(res, Ok(Ok(id)));
                        prop_assert!(!called);
                        prop_assert_eq!(store.len(), len_before);
                        prop_assert_eq!(store.next_id(), next_before);
                    } else if fail_persist {
                        prop_assert_eq!(res, Err("persist-err"));
                        prop_assert!(called);
                        prop_assert_eq!(store.len(), len_before);
                        prop_assert_eq!(store.next_id(), next_before);
                        prop_assert_eq!(store.find_id(&ctx), None);
                    } else {
                        prop_assert_eq!(res, Ok(Ok(next_before.unwrap_or(ContextId::const_new::<1>()))));
                        prop_assert!(called);
                        prop_assert_eq!(store.len(), len_before + 1);
                        prop_assert_eq!(
                            store.next_id().map(ContextId::as_u64),
                            next_before.map(|id| id.as_u64() + 1)
                        );
                    }
                }
            }
        }
    }

    mod from_entries {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_unique_entries_and_rejects_duplicate_ids_or_values(
                raw_ids in prop::collection::vec(1_u64..=128, 0..=16),
                raw_vals in prop::collection::vec(0_u8..16, 0..=16),
            ) {
                let count = raw_ids.len().min(raw_vals.len());
                let mut entries = Vec::with_capacity(count);
                let mut seen_ids = alloc::collections::BTreeSet::new();
                let mut seen_vals = alloc::collections::BTreeSet::new();
                let mut dup_id = None;
                let mut dup_val = false;
                for i in 0..count {
                    let id = ContextId::try_from_u64(raw_ids[i]);
                    let ctx = Context::try_new(vec![raw_vals[i]]);
                    prop_assert!(id.is_some() && ctx.is_ok());
                    if let (Some(id), Ok(ctx)) = (id, ctx) {
                        if dup_id.is_none() && !dup_val {
                            if !seen_ids.insert(id) {
                                dup_id = Some(id);
                            } else if !seen_vals.insert(raw_vals[i]) {
                                dup_val = true;
                            }
                        }
                        entries.push((id, ctx));
                    }
                }
                let res = ContextStore::from_entries(entries.clone());
                if let Some(id) = dup_id {
                    prop_assert_eq!(res, Err(ContextStoreError::DuplicateId(id)));
                } else if dup_val {
                    let is_dup_ctx = matches!(res, Err(ContextStoreError::DuplicateContext { .. }));
                    prop_assert!(is_dup_ctx);
                } else {
                    prop_assert!(res.is_ok());
                    if let Ok(store) = res {
                        prop_assert_eq!(store.len(), count);
                        for (id, ctx) in &entries {
                            prop_assert_eq!(store.get(*id), Some(ctx));
                            prop_assert_eq!(store.find_id(ctx), Some(*id));
                        }
                    }
                }
            }

            #[test]
            fn handles_hash_collisions_empty_and_max_id_next_id_boundaries(
                raw_vals in prop::collection::vec(0_u8..12, 0..=8),
                use_max_id in any::<bool>(),
            ) {
                let mut entries = Vec::with_capacity(raw_vals.len());
                let mut seen_vals = alloc::collections::BTreeSet::new();
                let mut has_dup = false;
                for (idx, &v) in raw_vals.iter().enumerate() {
                    let raw_id = if use_max_id && idx + 1 == raw_vals.len() {
                        9_223_372_036_854_775_807_u64
                    } else {
                        u64::try_from(idx + 1).unwrap_or(1)
                    };
                    let Some(id) = ContextId::try_from_u64(raw_id) else {
                        return Err(TestCaseError::fail("invalid id"));
                    };
                    let Ok(ctx) = Context::try_new(vec![PropCollidingByte(v)]) else {
                        return Err(TestCaseError::fail("invalid colliding ctx"));
                    };
                    if !seen_vals.insert(v) {
                        has_dup = true;
                    }
                    entries.push((id, ctx));
                }
                let res = ContextStore::from_entries(entries.clone());
                if has_dup {
                    let is_dup = matches!(res, Err(ContextStoreError::DuplicateContext { .. }));
                    prop_assert!(is_dup);
                } else {
                    let Ok(store) = res else {
                        return Err(TestCaseError::fail("expected valid colliding store"));
                    };
                    let expected_next = if entries.is_empty() {
                        Some(ContextId::const_new::<1>())
                    } else if use_max_id {
                        None
                    } else {
                        ContextId::try_from_u64(u64::try_from(entries.len() + 1).unwrap_or(1))
                    };
                    prop_assert_eq!(store.next_id(), expected_next);
                    for (id, ctx) in &entries {
                        prop_assert_eq!(store.find_id(ctx), Some(*id));
                    }
                }
            }
        }
    }

    mod from_entries_with_next_id {
        use super::*;

        proptest! {
            #[test]
            fn accepts_watermarks_strictly_past_max_and_rejects_at_or_below_max(
                max_raw in 1_u64..=512,
                candidate_raw in 1_u64..=1024,
                use_none in any::<bool>(),
            ) {
                let max_id = ContextId::try_from_u64(max_raw);
                let candidate = ContextId::try_from_u64(candidate_raw);
                let ctx = Context::try_new(vec![1u8]);
                prop_assert!(max_id.is_some() && candidate.is_some() && ctx.is_ok());
                if let (Some(max_id), Some(candidate), Ok(ctx)) = (max_id, candidate, ctx) {
                    let watermark = if use_none { None } else { Some(candidate) };
                    let res = ContextStore::from_entries_with_next_id([(max_id, ctx)], watermark);
                    if use_none || candidate > max_id {
                        prop_assert_eq!(res.map(|s| s.next_id()), Ok(watermark));
                    } else {
                        prop_assert_eq!(
                            res,
                            Err(ContextStoreError::NextIdNotPastMax {
                                max_id,
                                next_id: candidate,
                            })
                        );
                    }
                }
            }

            #[test]
            fn enforces_duplicate_and_collision_contracts_with_explicit_watermark(
                raw_ids in prop::collection::vec(1_u64..=32, 1..=6),
                raw_vals in prop::collection::vec(0_u8..8, 1..=6),
                watermark_offset in 0_u64..=4,
            ) {
                let count = raw_ids.len().min(raw_vals.len());
                let max_id = raw_ids[..count].iter().copied().max().unwrap_or(1);
                let watermark = ContextId::try_from_u64(max_id + watermark_offset);

                let mut entries = Vec::with_capacity(count);
                let mut seen_ids = alloc::collections::BTreeSet::new();
                let mut seen_vals = alloc::collections::BTreeSet::new();
                let mut dup_id = None;
                let mut dup_val = false;
                for i in 0..count {
                    let Some(id) = ContextId::try_from_u64(raw_ids[i]) else {
                        return Err(TestCaseError::fail("invalid id"));
                    };
                    let Ok(ctx) = Context::try_new(vec![PropCollidingByte(raw_vals[i])]) else {
                        return Err(TestCaseError::fail("invalid colliding ctx"));
                    };
                    if dup_id.is_none() && !dup_val {
                        if !seen_ids.insert(id) {
                            dup_id = Some(id);
                        } else if !seen_vals.insert(raw_vals[i]) {
                            dup_val = true;
                        }
                    }
                    entries.push((id, ctx));
                }
                let res = ContextStore::from_entries_with_next_id(entries.clone(), watermark);
                if let Some(id) = dup_id {
                    prop_assert_eq!(res, Err(ContextStoreError::DuplicateId(id)));
                } else if dup_val {
                    let is_dup_ctx =
                        matches!(res, Err(ContextStoreError::DuplicateContext { .. }));
                    prop_assert!(is_dup_ctx);
                } else if watermark_offset == 0 {
                    let is_bad_wm =
                        matches!(res, Err(ContextStoreError::NextIdNotPastMax { .. }));
                    prop_assert!(is_bad_wm);
                } else {
                    let Ok(store) = res else {
                        return Err(TestCaseError::fail("expected valid store"));
                    };
                    prop_assert_eq!(store.next_id(), watermark);
                    for (id, ctx) in &entries {
                        prop_assert_eq!(store.find_id(ctx), Some(*id));
                    }
                }
            }
        }
    }

    mod provenance_witness {
        use super::*;

        proptest! {
            #[test]
            fn remains_valid_under_append_and_clones_and_rejects_divergent_forks(
                prefix in prop::collection::vec(0_u8..32, 0..=8),
                left_extra in prop::collection::vec(32_u8..64, 1..=6),
                right_extra in prop::collection::vec(64_u8..96, 1..=6),
                clone_hops in 0usize..=20,
            ) {
                let mut store = ContextStore::new();
                for v in prefix {
                    if let Ok(ctx) = Context::try_new(vec![v]) {
                        let _ = store.intern(ctx);
                    }
                }
                let w_prefix = store.provenance_witness();
                prop_assert!(store.is_monotonic_extension_of(&w_prefix));

                let mut fork = store.clone();
                for v in left_extra {
                    if let Ok(ctx) = Context::try_new(vec![v]) {
                        let _ = store.intern(ctx);
                    }
                }
                let w_left = store.provenance_witness();
                for v in right_extra {
                    if let Ok(ctx) = Context::try_new(vec![v]) {
                        let _ = fork.intern(ctx);
                    }
                }
                let w_right = fork.provenance_witness();

                prop_assert!(store.is_monotonic_extension_of(&w_prefix));
                prop_assert!(fork.is_monotonic_extension_of(&w_prefix));
                prop_assert!(!fork.is_monotonic_extension_of(&w_left));
                prop_assert!(!store.is_monotonic_extension_of(&w_right));

                let mut chained = store.clone();
                for _ in 0..clone_hops {
                    chained = chained.clone();
                }
                let expected = clone_hops < crate::MAX_STORE_LINEAGE_DEPTH;
                prop_assert_eq!(chained.is_monotonic_extension_of(&w_left), expected);
            }
        }
    }

    mod is_monotonic_extension_of {
        use super::*;

        proptest! {
            #[test]
            fn rejects_independent_rebuilt_stores_and_pre_intern_forks(
                items in prop::collection::vec(0_u8..64, 1..=8),
            ) {
                let mut orig = ContextStore::new();
                let pre_clone = orig.clone();
                for v in items {
                    if let Ok(ctx) = Context::try_new(vec![v]) {
                        let _ = orig.intern(ctx);
                    }
                }
                let w = orig.provenance_witness();
                prop_assert!(orig.is_monotonic_extension_of(&w));
                prop_assert!(!pre_clone.is_monotonic_extension_of(&w));
                if let Ok(rebuilt) = ContextStore::from_entries(orig.entries()) {
                    prop_assert!(!rebuilt.is_monotonic_extension_of(&w));
                }
            }
        }
    }
}

proptest! {
    #[test]
    fn prop_context_id_accepts_in_range(raw in 1_u64..=9_223_372_036_854_775_807) {
        let id = ContextId::try_from_u64(raw);
        prop_assert!(id.is_some());
        prop_assert_eq!(id.map(ContextId::as_u64), Some(raw));
    }

    #[test]
    fn prop_context_id_rejects_above_max(raw in 9_223_372_036_854_775_808_u64..=u64::MAX) {
        prop_assert_eq!(ContextId::try_from_u64(raw), None);
    }

    #[test]
    fn prop_context_try_new_and_extend_respect_max_bound(
        base in prop::collection::vec(any::<u16>(), 0..=MAX_CONTEXT_ITEMS),
        suffix in prop::collection::vec(any::<u16>(), 0..=64),
    ) {
        let ctx = Context::try_new(base.clone());
        prop_assert_eq!(ctx.as_ref().map(Context::items), Ok(base.as_slice()));
        let res = ctx.and_then(|c| c.extend(&suffix));
        if base.len() + suffix.len() <= MAX_CONTEXT_ITEMS {
            let mut expected = base;
            expected.extend_from_slice(&suffix);
            prop_assert_eq!(res.as_ref().map(Context::items), Ok(expected.as_slice()));
        } else {
            prop_assert_eq!(res, Err(ContextError::LimitExceeded));
        }
    }

    #[test]
    fn prop_common_prefix_len_is_common_and_maximal(
        inputs in prop::collection::vec(prop::collection::vec(0_u8..4, 0..16), 1..8),
    ) {
        let slices: Vec<&[u8]> = inputs.iter().map(Vec::as_slice).collect();
        let prefix = common_prefix_len(&slices);
        for slice in &slices {
            prop_assert!(prefix <= slice.len());
            prop_assert_eq!(&slice[..prefix], &slices[0][..prefix]);
        }
        let at_shortest = slices.iter().any(|slice| slice.len() == prefix);
        let differs_at_prefix = slices
            .iter()
            .any(|slice| slice.len() > prefix && slices[0].len() > prefix && slice[prefix] != slices[0][prefix]);
        prop_assert!(at_shortest || differs_at_prefix);
    }

    #[test]
    fn prop_join_matches_lcp_and_port_order_and_bound(
        raw_inputs in prop::collection::vec(prop::collection::vec(0_u8..4, 0..=80), 1..=6),
    ) {
        let contexts: Vec<Context<u8>> = raw_inputs
            .iter()
            .filter_map(|items| Context::try_new(items.clone()).ok())
            .collect();
        prop_assert_eq!(contexts.len(), raw_inputs.len());
        let refs: Vec<&Context<u8>> = contexts.iter().collect();
        let slices: Vec<&[u8]> = contexts.iter().map(Context::items).collect();
        let prefix = common_prefix_len(&slices);

        let mut expected = Vec::new();
        expected.extend_from_slice(&slices[0][..prefix]);
        for slice in &slices {
            expected.extend_from_slice(&slice[prefix..]);
        }

        let joined = Context::join(&refs);
        if expected.len() <= MAX_CONTEXT_ITEMS {
            prop_assert_eq!(joined.as_ref().map(Context::items), Ok(expected.as_slice()));
            prop_assert!(joined.as_ref().is_ok_and(|ctx| ctx.len() <= MAX_CONTEXT_ITEMS));
        } else {
            prop_assert_eq!(joined, Err(ContextError::LimitExceeded));
        }
    }

    #[test]
    fn prop_context_store_intern_is_idempotent_and_retrievable(
        raw_inputs in prop::collection::vec(prop::collection::vec(0_u8..4, 0..=16), 0..=12),
    ) {
        let mut store = ContextStore::new();
        for raw in raw_inputs {
            let ctx = Context::try_new(raw);
            prop_assert!(ctx.is_ok());
            if let Ok(ctx) = ctx {
                let first = store.intern(ctx.clone());
                let second = store.intern(ctx.clone());
                prop_assert_eq!(first, second);
                prop_assert_eq!(first.ok().and_then(|id| store.get(id)), Some(&ctx));
                prop_assert_eq!(store.find_id(&ctx), first.ok());
            }
        }
    }

    #[test]
    fn prop_context_store_entries_round_trip_and_advance_watermark(
        pairs in prop::collection::btree_map(
            1_u64..=1024,
            prop::collection::vec(0_u8..4, 0..=8),
            0..=12,
        ),
    ) {
        let entries: Vec<(ContextId, Context<u8>)> = pairs
            .into_iter()
            .filter_map(|(raw_id, items)| {
                ContextId::try_from_u64(raw_id).zip(Context::try_new(items).ok())
            })
            .collect();
        let mut seen_values = Vec::new();
        let mut has_dup_value = false;
        for (_, ctx) in &entries {
            if seen_values.contains(ctx) {
                has_dup_value = true;
                break;
            }
            seen_values.push(ctx.clone());
        }
        let restored = ContextStore::from_entries(entries.clone());
        if has_dup_value {
            let is_dup = matches!(restored, Err(ContextStoreError::DuplicateContext { .. }));
            prop_assert!(is_dup);
        } else {
            prop_assert!(restored.is_ok());
            if let Ok(mut store) = restored {
                prop_assert_eq!(store.entries(), entries.clone());
                let max_id = entries.iter().map(|(id, _)| id.as_u64()).max().unwrap_or(0);
                let fresh_ctx = Context::try_new(vec![99_u8]);
                if let Ok(fresh) = fresh_ctx {
                    let allocated = store.intern(fresh);
                    prop_assert_eq!(
                        allocated.map(ContextId::as_u64),
                        Ok(max_id + 1)
                    );
                }
            }
        }
    }
}
