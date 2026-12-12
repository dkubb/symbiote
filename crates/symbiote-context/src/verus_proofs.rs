//! Verus formal proofs for `symbiote-context`.

use crate::ContextId;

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
}
