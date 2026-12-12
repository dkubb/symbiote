//! Verus formal proofs for `symbiote-context`.

use alloc::vec::Vec;
use vstd::prelude::*;

use crate::{Context, ContextError, ContextId, MAX_CONTEXT_ITEMS};

verin::verus! {
    /// Proves that a [`ContextId`] carries its verified range invariant
    /// (`1..=9_223_372_036_854_775_807`) with zero extra preconditions,
    /// so adding 1 never overflows `u64`.
    pub fn context_id_next_raw(id: ContextId) -> (out: u64)
        ensures
            2 <= out && out <= 9_223_372_036_854_775_808,
            out == id@ + 1,
    {
        *id.as_inner() + 1
    }

    /// Proves that extending a bounded [`Context<u64>`] enforces
    /// `MAX_CONTEXT_ITEMS` and preserves exact item concatenation.
    pub fn exec_extend_u64(base: &Context<u64>, suffix: &[u64]) -> (out: Result<Context<u64>, ContextError>)
        ensures
            out matches Ok(ctx) ==> (
                ctx@ =~= base@ + suffix@
                && ctx@.len() <= MAX_CONTEXT_ITEMS
            ),
            out matches Err(err) ==> (
                err == ContextError::LimitExceeded
                && base@.len() + suffix@.len() > MAX_CONTEXT_ITEMS
            ),
    {
        let base_items = base.items();
        let remaining = MAX_CONTEXT_ITEMS - base_items.len();
        if suffix.len() > remaining {
            return Err(ContextError::LimitExceeded);
        }
        let mut combined: Vec<u64> = Vec::new();
        let mut i: usize = 0;
        while i < base_items.len()
            invariant
                i <= base_items.len(),
                combined@.len() == i,
                forall|k: int| 0 <= k && k < i ==> #[trigger] combined@[k] == base_items@[k],
            decreases base_items.len() - i,
        {
            combined.push(base_items[i]);
            i = i + 1;
        }
        let mut j: usize = 0;
        while j < suffix.len()
            invariant
                j <= suffix.len(),
                base_items@.len() + suffix@.len() <= MAX_CONTEXT_ITEMS,
                combined@.len() == base_items@.len() + j,
                forall|k: int|
                    0 <= k && k < base_items@.len() ==> #[trigger] combined@[k] == base_items@[k],
                forall|m: int|
                    base_items@.len() <= m && m < base_items@.len() + j ==> #[trigger] combined@[m]
                        == suffix@[m - base_items@.len()],
            decreases suffix.len() - j,
        {
            combined.push(suffix[j]);
            j = j + 1;
        }
        proof {
            assert(combined@ =~= base@ + suffix@);
        }
        Context::try_new(combined)
    }
}
