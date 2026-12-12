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
    pub fn exec_extend_u64(
        base: &Context<u64>,
        suffix: &[u64],
    ) -> (out: Result<Context<u64>, ContextError>)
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

    /// Lifts a slice of slices into a sequence of sequences for specifications.
    pub open spec fn spec_slice_views<T>(inputs: Seq<&[T]>) -> Seq<Seq<T>> {
        Seq::new(inputs.len(), |k: int| inputs[k]@)
    }

    /// Returns `true` when every input sequence starts with `inputs[0][0..p]`.
    pub open spec fn spec_is_common_prefix<T>(inputs: Seq<Seq<T>>, p: int) -> bool {
        inputs.len() > 0 && 0 <= p && (forall|k: int|
            #![trigger inputs[k]]
            0 <= k && k < inputs.len() ==> (
                p <= inputs[k].len()
                && (forall|i: int|
                    0 <= i && i < p ==> #[trigger] inputs[k][i] == inputs[0][i])
            ))
    }

    /// Returns `true` when `p` cannot be extended by one more item across all inputs.
    pub open spec fn spec_is_maximal_common_prefix<T>(inputs: Seq<Seq<T>>, p: int) -> bool {
        inputs.len() > 0 && (
            (exists|k: int| 0 <= k && k < inputs.len() && (#[trigger] inputs[k]).len() == p)
            || (exists|k: int|
                0 <= k && k < inputs.len()
                && p < (#[trigger] inputs[k]).len()
                && p < inputs[0].len()
                && inputs[k][p] != inputs[0][p])
        )
    }

    /// Longest common prefix length of two sequences starting at `idx`.
    pub open spec fn spec_pair_lcp_from<T>(a: Seq<T>, b: Seq<T>, idx: int) -> int
        decreases (if 0 <= idx && idx <= a.len() && idx <= b.len() { a.len() - idx } else { 0 }),
    {
        if idx < 0 || idx >= a.len() || idx >= b.len() || a[idx] != b[idx] {
            idx
        } else {
            spec_pair_lcp_from(a, b, idx + 1)
        }
    }

    /// Longest common prefix length of the first `count` sequences in `inputs`.
    pub open spec fn spec_common_prefix_len_upto<T>(inputs: Seq<Seq<T>>, count: int) -> int
        decreases count,
    {
        if count <= 0 || inputs.len() == 0 {
            0
        } else if count == 1 {
            inputs[0].len() as int
        } else {
            let prev = spec_common_prefix_len_upto(inputs, count - 1);
            let cur = inputs[count - 1];
            let bound = if prev <= cur.len() { prev } else { cur.len() as int };
            spec_pair_lcp_from(inputs[0].subrange(0, bound), cur.subrange(0, bound), 0)
        }
    }

    /// Longest common prefix length across all sequences in `inputs` (`0` if empty).
    pub open spec fn spec_common_prefix_len<T>(inputs: Seq<Seq<T>>) -> int {
        spec_common_prefix_len_upto(inputs, inputs.len() as int)
    }

    /// Helper lemma characterizing [`spec_pair_lcp_from`].
    proof fn lemma_pair_lcp_from_props<T>(a: Seq<T>, b: Seq<T>, idx: int)
        requires
            0 <= idx,
            idx <= a.len(),
            idx <= b.len(),
            forall|i: int| 0 <= i && i < idx ==> #[trigger] a[i] == b[i],
        ensures
            idx <= spec_pair_lcp_from(a, b, idx),
            spec_pair_lcp_from(a, b, idx) <= a.len(),
            spec_pair_lcp_from(a, b, idx) <= b.len(),
            forall|i: int|
                0 <= i && i < spec_pair_lcp_from(a, b, idx) ==> #[trigger] a[i] == b[i],
            spec_pair_lcp_from(a, b, idx) == a.len()
                || spec_pair_lcp_from(a, b, idx) == b.len()
                || a[spec_pair_lcp_from(a, b, idx)] != b[spec_pair_lcp_from(a, b, idx)],
        decreases a.len() - idx,
    {
        if idx < a.len() && idx < b.len() && a[idx] == b[idx] {
            lemma_pair_lcp_from_props(a, b, idx + 1);
        }
    }

    /// Induction helper proving prefix and maximality properties for `inputs[0..count]`.
    proof fn lemma_common_prefix_upto_props<T>(inputs: Seq<Seq<T>>, count: int)
        requires
            1 <= count,
            count <= inputs.len(),
        ensures
            spec_is_common_prefix(inputs.subrange(0, count), spec_common_prefix_len_upto(inputs, count)),
            spec_is_maximal_common_prefix(inputs.subrange(0, count), spec_common_prefix_len_upto(inputs, count)),
        decreases count,
    {
        let sub = inputs.subrange(0, count);
        if count == 1 {
            let p = inputs[0].len() as int;
            assert(sub[0] == inputs[0]);
            assert(sub[0].len() == p);
        } else {
            lemma_common_prefix_upto_props(inputs, count - 1);
            let prev_sub = inputs.subrange(0, count - 1);
            let prev = spec_common_prefix_len_upto(inputs, count - 1);
            let cur = inputs[count - 1];
            let bound = if prev <= cur.len() { prev } else { cur.len() as int };
            let a_sub = inputs[0].subrange(0, bound);
            let b_sub = cur.subrange(0, bound);
            assert(prev_sub[0] == inputs[0]);
            assert(0 <= prev && prev <= inputs[0].len());
            lemma_pair_lcp_from_props(a_sub, b_sub, 0);
            let p = spec_pair_lcp_from(a_sub, b_sub, 0);
            assert(p == spec_common_prefix_len_upto(inputs, count));

            assert forall|k: int|
                #![trigger sub[k]]
                0 <= k && k < sub.len() implies (
                    p <= sub[k].len()
                    && (forall|i: int| 0 <= i && i < p ==> #[trigger] sub[k][i] == sub[0][i])
                ) by {
                if k < count - 1 {
                    assert(prev_sub[k] == sub[k]);
                    assert(p <= prev);
                    assert(prev <= prev_sub[k].len());
                    assert forall|i: int| 0 <= i && i < p implies #[trigger] sub[k][i] == sub[0][i] by {
                        assert(prev_sub[k][i] == prev_sub[0][i]);
                    };
                } else {
                    assert(sub[k] == cur);
                    assert(p <= bound);
                    assert(bound <= cur.len());
                    assert forall|i: int| 0 <= i && i < p implies #[trigger] sub[k][i] == sub[0][i] by {
                        assert(a_sub[i] == b_sub[i]);
                    };
                }
            };

            if p < bound {
                assert(a_sub[p] != b_sub[p]);
                assert(sub[count - 1] == cur);
                assert(sub[count - 1][p] != sub[0][p]);
            } else if prev > cur.len() {
                assert(p == cur.len());
                assert(sub[count - 1] == cur);
                assert(sub[count - 1].len() == p);
            } else {
                assert(p == prev);
                if exists|k: int| 0 <= k && k < prev_sub.len() && (#[trigger] prev_sub[k]).len() == prev {
                    let k = choose|k: int|
                        0 <= k && k < prev_sub.len() && (#[trigger] prev_sub[k]).len() == prev;
                    assert(sub[k] == prev_sub[k]);
                    assert(sub[k].len() == p);
                } else {
                    let k = choose|k: int|
                        0 <= k && k < prev_sub.len()
                        && prev < (#[trigger] prev_sub[k]).len()
                        && prev < prev_sub[0].len()
                        && prev_sub[k][prev] != prev_sub[0][prev];
                    assert(sub[k] == prev_sub[k]);
                    assert(sub[k][p] != sub[0][p]);
                }
            }
        }
    }

    /// Law 1: Every input starts with the returned common prefix of length `p`.
    pub proof fn common_prefix_is_prefix_of_all<T>(inputs: Seq<Seq<T>>)
        requires
            inputs.len() > 0,
        ensures
            spec_is_common_prefix(inputs, spec_common_prefix_len(inputs)),
    {
        lemma_common_prefix_upto_props(inputs, inputs.len() as int);
        assert(inputs.subrange(0, inputs.len() as int) =~= inputs);
    }

    /// Law 2: Either `p` equals the shortest input length, or two inputs differ at index `p`.
    pub proof fn common_prefix_is_maximal<T>(inputs: Seq<Seq<T>>)
        requires
            inputs.len() > 0,
        ensures
            spec_is_maximal_common_prefix(inputs, spec_common_prefix_len(inputs)),
    {
        lemma_common_prefix_upto_props(inputs, inputs.len() as int);
        assert(inputs.subrange(0, inputs.len() as int) =~= inputs);
    }

    /// Any integer satisfying both common-prefix and maximality equals [`spec_common_prefix_len`].
    proof fn lemma_common_prefix_unique<T>(inputs: Seq<Seq<T>>, p: int)
        requires
            inputs.len() > 0,
            spec_is_common_prefix(inputs, p),
            spec_is_maximal_common_prefix(inputs, p),
        ensures
            p == spec_common_prefix_len(inputs),
    {
        common_prefix_is_prefix_of_all(inputs);
        common_prefix_is_maximal(inputs);
        let q = spec_common_prefix_len(inputs);
        if p < q {
            if exists|k: int| 0 <= k && k < inputs.len() && (#[trigger] inputs[k]).len() == p {
                let k = choose|k: int| 0 <= k && k < inputs.len() && (#[trigger] inputs[k]).len() == p;
                assert(q <= inputs[k].len());
            } else {
                let k = choose|k: int|
                    0 <= k && k < inputs.len()
                    && p < (#[trigger] inputs[k]).len()
                    && p < inputs[0].len()
                    && inputs[k][p] != inputs[0][p];
                assert(inputs[k][p] == inputs[0][p]);
            }
        } else if q < p {
            if exists|k: int| 0 <= k && k < inputs.len() && (#[trigger] inputs[k]).len() == q {
                let k = choose|k: int| 0 <= k && k < inputs.len() && (#[trigger] inputs[k]).len() == q;
                assert(p <= inputs[k].len());
            } else {
                let k = choose|k: int|
                    0 <= k && k < inputs.len()
                    && q < (#[trigger] inputs[k]).len()
                    && q < inputs[0].len()
                    && inputs[k][q] != inputs[0][q];
                assert(inputs[k][q] == inputs[0][q]);
            }
        }
    }

    /// Verified executable longest-common-prefix computation over `&[&[u64]]`.
    pub fn exec_common_prefix_len_u64(inputs: &[&[u64]]) -> (out: usize)
        ensures
            inputs@.len() == 0 ==> out == 0,
            inputs@.len() > 0 ==> (
                out as int == spec_common_prefix_len(spec_slice_views(inputs@))
                && spec_is_common_prefix(spec_slice_views(inputs@), out as int)
                && spec_is_maximal_common_prefix(spec_slice_views(inputs@), out as int)
            ),
    {
        if inputs.len() == 0 {
            return 0;
        }
        let first = inputs[0];
        let mut prefix_len: usize = first.len();
        let mut idx: usize = 1;
        proof {
            let init = spec_slice_views(inputs@).subrange(0, 1);
            assert(init[0] == first@);
            assert(init[0].len() == prefix_len as int);
        }
        while idx < inputs.len()
            invariant
                1 <= idx && idx <= inputs@.len(),
                first@ == inputs@[0]@,
                prefix_len <= first@.len(),
                spec_is_common_prefix(
                    spec_slice_views(inputs@).subrange(0, idx as int),
                    prefix_len as int,
                ),
                spec_is_maximal_common_prefix(
                    spec_slice_views(inputs@).subrange(0, idx as int),
                    prefix_len as int,
                ),
            decreases inputs@.len() - idx,
        {
            let other = inputs[idx];
            let limit = if prefix_len <= other.len() { prefix_len } else { other.len() };
            let mut matched: usize = 0;
            while matched < limit && first[matched] == other[matched]
                invariant
                    matched <= limit,
                    limit <= prefix_len,
                    limit <= other@.len(),
                    prefix_len <= first@.len(),
                    forall|i: int| 0 <= i && i < matched ==> #[trigger] other@[i] == first@[i],
                decreases limit - matched,
            {
                matched = matched + 1;
            }
            let ghost prev_len = prefix_len as int;
            let ghost prev_sub = spec_slice_views(inputs@).subrange(0, idx as int);
            prefix_len = matched;
            idx = idx + 1;
            proof {
                let next_sub = spec_slice_views(inputs@).subrange(0, idx as int);
                assert(next_sub[0] == first@);
                assert(prev_sub[0] == first@);
                assert(next_sub[(idx - 1) as int] == other@);
                assert forall|k: int|
                    #![trigger next_sub[k]]
                    0 <= k && k < next_sub.len() implies (
                        prefix_len as int <= next_sub[k].len()
                        && (forall|i: int|
                            0 <= i && i < prefix_len as int ==> #[trigger] next_sub[k][i] == next_sub[0][i])
                    ) by {
                    if k < (idx - 1) as int {
                        assert(prev_sub[k] == next_sub[k]);
                        assert(prefix_len as int <= prev_len);
                        assert forall|i: int|
                            0 <= i && i < prefix_len as int implies #[trigger] next_sub[k][i] == next_sub[0][i] by {
                            assert(prev_sub[k][i] == prev_sub[0][i]);
                        };
                    } else {
                        assert(next_sub[k] == other@);
                    }
                };
                if prefix_len < limit {
                    assert(other@[prefix_len as int] != first@[prefix_len as int]);
                    assert(next_sub[(idx - 1) as int][prefix_len as int] != next_sub[0][prefix_len as int]);
                } else if prev_len > other@.len() {
                    assert(prefix_len as int == other@.len());
                    assert(next_sub[(idx - 1) as int].len() == prefix_len as int);
                } else {
                    assert(prefix_len as int == prev_len);
                    if exists|k: int| 0 <= k && k < prev_sub.len() && (#[trigger] prev_sub[k]).len() == prev_len {
                        let k = choose|k: int|
                            0 <= k && k < prev_sub.len() && (#[trigger] prev_sub[k]).len() == prev_len;
                        assert(next_sub[k] == prev_sub[k]);
                        assert(next_sub[k].len() == prefix_len as int);
                    } else {
                        let k = choose|k: int|
                            0 <= k && k < prev_sub.len()
                            && prev_len < (#[trigger] prev_sub[k]).len()
                            && prev_len < prev_sub[0].len()
                            && prev_sub[k][prev_len] != prev_sub[0][prev_len];
                        assert(next_sub[k] == prev_sub[k]);
                        assert(next_sub[k][prefix_len as int] != next_sub[0][prefix_len as int]);
                    }
                }
            }
        }
        proof {
            let views = spec_slice_views(inputs@);
            assert(views.subrange(0, views.len() as int) =~= views);
            lemma_common_prefix_unique(views, prefix_len as int);
        }
        prefix_len
    }
}
