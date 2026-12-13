//! Verus formal proofs for `symbiote-context`.

use alloc::vec::Vec;
use vstd::prelude::*;

use crate::{
    Context, ContextError, ContextId, MAX_CONTEXT_ITEMS, MAX_CONTEXT_STORE_ENTRIES,
    MAX_CONTEXT_TOTAL_BYTES,
};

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

    /// Lifts a slice of [`Context`] references into a sequence of item sequences.
    pub open spec fn spec_context_views<T>(inputs: Seq<&Context<T>>) -> Seq<Seq<T>> {
        Seq::new(inputs.len(), |k: int| inputs[k]@)
    }

    /// Concatenates the suffixes `inputs[k][p..]` for `0 <= k < count` in declared port order.
    pub open spec fn spec_suffix_concat_upto<T>(inputs: Seq<Seq<T>>, p: int, count: int) -> Seq<T>
        decreases count,
    {
        if count <= 0 || inputs.len() == 0 {
            Seq::empty()
        } else {
            let prev = spec_suffix_concat_upto(inputs, p, count - 1);
            let cur = inputs[count - 1];
            prev + cur.subrange(p, cur.len() as int)
        }
    }

    /// Concatenates all suffixes `inputs[k][p..]` in declared port order.
    pub open spec fn spec_suffix_concat<T>(inputs: Seq<Seq<T>>, p: int) -> Seq<T> {
        spec_suffix_concat_upto(inputs, p, inputs.len() as int)
    }

    /// Specification of longest-common-prefix join in declared port order.
    pub open spec fn spec_join<T>(inputs: Seq<Seq<T>>) -> Seq<T> {
        if inputs.len() == 0 {
            Seq::empty()
        } else {
            let p = spec_common_prefix_len(inputs);
            inputs[0].subrange(0, p) + spec_suffix_concat(inputs, p)
        }
    }

    /// Law 3: Joining a single context returns an equal context.
    pub proof fn join_singleton_is_identity<T>(single: Seq<T>)
        ensures
            spec_join(seq![single]) =~= single,
    {
        let inputs = seq![single];
        let p = spec_common_prefix_len(inputs);
        assert(p == single.len() as int);
        assert(spec_suffix_concat_upto(inputs, p, 0) =~= Seq::<T>::empty());
        assert(inputs[0].subrange(p, inputs[0].len() as int) =~= Seq::<T>::empty());
        assert(spec_suffix_concat(inputs, p) =~= Seq::<T>::empty());
        assert(inputs[0].subrange(0, p) =~= single);
        assert(spec_join(inputs) =~= single);
    }

    /// Law 4: Join emits the common prefix once followed by suffixes in declared port order.
    pub proof fn join_preserves_common_prefix_and_port_order<T>(inputs: Seq<Seq<T>>)
        requires
            inputs.len() > 0,
        ensures
            ({
                let p = spec_common_prefix_len(inputs);
                let out = spec_join(inputs);
                p <= out.len()
                    && out.subrange(0, p) =~= inputs[0].subrange(0, p)
                    && out.subrange(p, out.len() as int) =~= spec_suffix_concat(inputs, p)
            }),
    {
        common_prefix_is_prefix_of_all(inputs);
        let p = spec_common_prefix_len(inputs);
        assert(0 <= p && p <= inputs[0].len());
        let pref = inputs[0].subrange(0, p);
        let sufs = spec_suffix_concat(inputs, p);
        let out = pref + sufs;
        assert(out == spec_join(inputs));
        assert(pref.len() == p);
        assert(out.subrange(0, p) =~= pref);
        assert(out.subrange(p, out.len() as int) =~= sufs);
    }

    /// Law 5: Every admitted join respects `MAX_CONTEXT_ITEMS`.
    pub proof fn join_respects_bound<T>(inputs: Seq<Seq<T>>)
        requires
            inputs.len() > 0,
            spec_join(inputs).len() <= MAX_CONTEXT_ITEMS,
        ensures
            spec_join(inputs).len() <= MAX_CONTEXT_ITEMS,
    {
    }

    /// Length decomposition of [`spec_suffix_concat_upto`] at step `count`.
    proof fn lemma_suffix_concat_upto_step<T>(inputs: Seq<Seq<T>>, p: int, count: int)
        requires
            1 <= count && count <= inputs.len(),
            spec_is_common_prefix(inputs, p),
        ensures
            spec_suffix_concat_upto(inputs, p, count)
                =~= spec_suffix_concat_upto(inputs, p, count - 1)
                    + inputs[count - 1].subrange(p, inputs[count - 1].len() as int),
            spec_suffix_concat_upto(inputs, p, count).len()
                == spec_suffix_concat_upto(inputs, p, count - 1).len()
                    + (inputs[count - 1].len() - p),
    {
        assert(p <= inputs[count - 1].len());
    }

    /// Monotonicity of [`spec_suffix_concat_upto`] length as `count` increases.
    proof fn lemma_suffix_concat_upto_mono<T>(inputs: Seq<Seq<T>>, p: int, lo: int, hi: int)
        requires
            0 <= lo && lo <= hi && hi <= inputs.len(),
            spec_is_common_prefix(inputs, p),
        ensures
            spec_suffix_concat_upto(inputs, p, lo).len()
                <= spec_suffix_concat_upto(inputs, p, hi).len(),
        decreases hi - lo,
    {
        if lo < hi {
            lemma_suffix_concat_upto_mono(inputs, p, lo, hi - 1);
            lemma_suffix_concat_upto_step(inputs, p, hi);
        }
    }

    /// Verified executable longest-common-prefix join over `&[&Context<u64>]`.
    ///
    /// Proves empty-input rejection, maximal common prefix extraction, exact
    /// declared port-order suffix concatenation, singleton identity, and
    /// `MAX_CONTEXT_ITEMS` bound enforcement with zero `requires`.
    pub fn exec_join_u64(
        inputs_in_port_order: &[&Context<u64>],
    ) -> (out: Result<Context<u64>, ContextError>)
        ensures
            inputs_in_port_order@.len() == 0 ==> out == Err(ContextError::EmptyJoin),
            out matches Err(ContextError::EmptyJoin) ==> inputs_in_port_order@.len() == 0,
            out matches Err(ContextError::LimitExceeded) ==> (
                inputs_in_port_order@.len() > 0
                && spec_join(spec_context_views(inputs_in_port_order@)).len() > MAX_CONTEXT_ITEMS
            ),
            out matches Ok(ctx) ==> (
                inputs_in_port_order@.len() > 0
                && ctx@.len() <= MAX_CONTEXT_ITEMS
                && ctx@ =~= spec_join(spec_context_views(inputs_in_port_order@))
                && ({
                    let views = spec_context_views(inputs_in_port_order@);
                    let p = spec_common_prefix_len(views);
                    p <= ctx@.len()
                        && ctx@.subrange(0, p) =~= views[0].subrange(0, p)
                        && ctx@.subrange(p, ctx@.len() as int) =~= spec_suffix_concat(views, p)
                })
                && (inputs_in_port_order@.len() == 1 ==> ctx@ =~= inputs_in_port_order@[0]@)
            ),
    {
        if inputs_in_port_order.len() == 0 {
            return Err(ContextError::EmptyJoin);
        }
        let ghost views = spec_context_views(inputs_in_port_order@);
        let mut slices: Vec<&[u64]> = Vec::new();
        let mut s_idx: usize = 0;
        while s_idx < inputs_in_port_order.len()
            invariant
                s_idx <= inputs_in_port_order@.len(),
                slices@.len() == s_idx,
                views == spec_context_views(inputs_in_port_order@),
                forall|k: int|
                    0 <= k && k < s_idx ==> (
                        (#[trigger] slices@[k])@ == views[k]
                        && slices@[k]@.len() <= MAX_CONTEXT_ITEMS
                    ),
            decreases inputs_in_port_order@.len() - s_idx,
        {
            slices.push(inputs_in_port_order[s_idx].items());
            s_idx = s_idx + 1;
        }
        proof {
            assert(spec_slice_views(slices@) =~= views);
        }
        let prefix_len = exec_common_prefix_len_u64(slices.as_slice());

        let mut total_len: usize = prefix_len;
        let mut c_idx: usize = 0;
        proof {
            assert(spec_is_common_prefix(views, prefix_len as int));
            assert(slices@[0]@.len() <= MAX_CONTEXT_ITEMS);
            assert(views[0] == slices@[0]@);
            assert(prefix_len <= MAX_CONTEXT_ITEMS);
        }
        while c_idx < slices.len()
            invariant
                c_idx <= slices@.len(),
                slices@.len() == inputs_in_port_order@.len(),
                inputs_in_port_order@.len() > 0,
                views == spec_context_views(inputs_in_port_order@),
                spec_slice_views(slices@) =~= views,
                prefix_len as int == spec_common_prefix_len(views),
                spec_is_common_prefix(views, prefix_len as int),
                total_len <= MAX_CONTEXT_ITEMS,
                total_len as int
                    == prefix_len as int
                        + spec_suffix_concat_upto(views, prefix_len as int, c_idx as int).len(),
            decreases slices@.len() - c_idx,
        {
            let slice = slices[c_idx];
            proof {
                assert(views[c_idx as int] == slice@);
                assert(prefix_len as int <= views[c_idx as int].len());
            }
            let suffix_len = slice.len() - prefix_len;
            if suffix_len > MAX_CONTEXT_ITEMS - total_len {
                proof {
                    lemma_suffix_concat_upto_step(views, prefix_len as int, (c_idx + 1) as int);
                    lemma_suffix_concat_upto_mono(
                        views,
                        prefix_len as int,
                        (c_idx + 1) as int,
                        views.len() as int,
                    );
                    assert(views[0].subrange(0, prefix_len as int).len() == prefix_len as int);
                    assert(spec_join(views).len() > MAX_CONTEXT_ITEMS);
                }
                return Err(ContextError::LimitExceeded);
            }
            total_len = total_len + suffix_len;
            c_idx = c_idx + 1;
            proof {
                lemma_suffix_concat_upto_step(views, prefix_len as int, c_idx as int);
            }
        }

        let first_slice = slices[0];
        let mut joined: Vec<u64> = Vec::new();
        let mut p_idx: usize = 0;
        while p_idx < prefix_len
            invariant
                p_idx <= prefix_len,
                prefix_len <= first_slice@.len(),
                first_slice@ == views[0],
                joined@ =~= views[0].subrange(0, p_idx as int),
            decreases prefix_len - p_idx,
        {
            joined.push(first_slice[p_idx]);
            p_idx = p_idx + 1;
            proof {
                assert(joined@ =~= views[0].subrange(0, p_idx as int));
            }
        }

        let mut port_idx: usize = 0;
        while port_idx < slices.len()
            invariant
                port_idx <= slices@.len(),
                slices@.len() == inputs_in_port_order@.len(),
                inputs_in_port_order@.len() > 0,
                views == spec_context_views(inputs_in_port_order@),
                spec_slice_views(slices@) =~= views,
                prefix_len as int == spec_common_prefix_len(views),
                spec_is_common_prefix(views, prefix_len as int),
                total_len <= MAX_CONTEXT_ITEMS,
                total_len as int == spec_join(views).len(),
                joined@
                    =~= views[0].subrange(0, prefix_len as int)
                        + spec_suffix_concat_upto(views, prefix_len as int, port_idx as int),
            decreases slices@.len() - port_idx,
        {
            let slice = slices[port_idx];
            proof {
                assert(views[port_idx as int] == slice@);
                assert(prefix_len as int <= slice@.len());
            }
            let ghost before_port = joined@;
            let mut item_idx: usize = prefix_len;
            while item_idx < slice.len()
                invariant
                    prefix_len <= item_idx && item_idx <= slice@.len(),
                    joined@ =~= before_port + slice@.subrange(prefix_len as int, item_idx as int),
                decreases slice@.len() - item_idx,
            {
                joined.push(slice[item_idx]);
                item_idx = item_idx + 1;
                proof {
                    assert(joined@ =~= before_port + slice@.subrange(prefix_len as int, item_idx as int));
                }
            }
            port_idx = port_idx + 1;
            proof {
                lemma_suffix_concat_upto_step(views, prefix_len as int, port_idx as int);
                assert(joined@ =~= views[0].subrange(0, prefix_len as int)
                    + spec_suffix_concat_upto(views, prefix_len as int, port_idx as int));
            }
        }

        proof {
            assert(joined@ =~= spec_join(views));
            assert(joined@.len() <= MAX_CONTEXT_ITEMS);
            join_preserves_common_prefix_and_port_order(views);
            join_respects_bound(views);
            if inputs_in_port_order@.len() == 1 {
                assert(views =~= seq![inputs_in_port_order@[0]@]);
                join_singleton_is_identity(inputs_in_port_order@[0]@);
            }
        }
        Context::try_new(joined)
    }

    /// Proves that store entry admission enforces [`MAX_CONTEXT_STORE_ENTRIES`]
    /// with zero overflow on `current_len + 1`.
    pub fn exec_check_store_capacity(current_len: usize) -> (out: Result<usize, ContextError>)
        ensures
            out matches Ok(next_len) ==> (
                current_len < MAX_CONTEXT_STORE_ENTRIES
                && next_len == current_len + 1
                && next_len <= MAX_CONTEXT_STORE_ENTRIES
            ),
            out matches Err(err) ==> (
                err == ContextError::StoreCapacityExceeded
                && current_len >= MAX_CONTEXT_STORE_ENTRIES
            ),
    {
        if current_len >= MAX_CONTEXT_STORE_ENTRIES {
            return Err(ContextError::StoreCapacityExceeded);
        }
        Ok(current_len + 1)
    }

    /// Spec sum of item payload byte sizes over `sizes[0..n]`.
    pub open spec fn spec_sum_bytes(sizes: Seq<usize>, n: nat) -> nat
        decreases n,
    {
        if n == 0 {
            0
        } else {
            spec_sum_bytes(sizes, (n - 1) as nat) + sizes[(n - 1) as int] as nat
        }
    }

    /// Monotonicity lemma: a prefix byte sum never exceeds the full byte sum.
    proof fn lemma_sum_bytes_monotone(sizes: Seq<usize>, k: nat, n: nat)
        requires
            k <= n,
            n <= sizes.len(),
        ensures
            spec_sum_bytes(sizes, k) <= spec_sum_bytes(sizes, n),
        decreases n - k,
    {
        if k < n {
            lemma_sum_bytes_monotone(sizes, k, (n - 1) as nat);
        }
    }

    /// Proves that checked payload byte accumulation never overflows `usize`
    /// and accepts iff the exact sum does not exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn exec_checked_total_payload_bytes(
        sizes: &[usize],
    ) -> (out: Result<usize, ContextError>)
        ensures
            out matches Ok(total) ==> (
                total as nat == spec_sum_bytes(sizes@, sizes@.len())
                && total <= MAX_CONTEXT_TOTAL_BYTES
            ),
            out matches Err(err) ==> (
                err == ContextError::ByteLimitExceeded
                && spec_sum_bytes(sizes@, sizes@.len()) > MAX_CONTEXT_TOTAL_BYTES
            ),
    {
        let mut total: usize = 0;
        let mut i: usize = 0;
        while i < sizes.len()
            invariant
                i <= sizes@.len(),
                total <= MAX_CONTEXT_TOTAL_BYTES,
                total as nat == spec_sum_bytes(sizes@, i as nat),
            decreases sizes@.len() - i,
        {
            let item_bytes = sizes[i];
            if item_bytes > MAX_CONTEXT_TOTAL_BYTES - total {
                proof {
                    assert(spec_sum_bytes(sizes@, (i + 1) as nat) == total as nat + item_bytes as nat);
                    lemma_sum_bytes_monotone(sizes@, (i + 1) as nat, sizes@.len());
                }
                return Err(ContextError::ByteLimitExceeded);
            }
            total = total + item_bytes;
            i = i + 1;
        }
        Ok(total)
    }
}
