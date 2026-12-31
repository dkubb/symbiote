//! Verus formal proofs and specification definitions for `symbiote-context`.

#![cfg(verus_keep_ghost)]

use vstd::prelude::*;

use crate::{Context, ContextId, MAX_CONTEXT_ITEMS};

verin::verus! {
    /// Proves that a [`ContextId`] carries its verified range invariant
    /// (`1..=9_223_372_036_854_775_807`) with zero extra preconditions,
    /// so adding 1 never overflows `u64`.
    pub fn context_id_next_raw(id: ContextId) -> (out: u64)
        ensures
            2 <= out && out <= 9_223_372_036_854_775_808,
            out == id@ + 1,
    {
        id.as_u64() + 1
    }

    /// Lifts a slice of slices into a sequence of sequences for specifications.
    pub open spec fn spec_slice_views<T>(inputs: Seq<&[T]>) -> Seq<Seq<T>> {
        Seq::new(inputs.len(), |k: int| inputs[k]@)
    }

    /// Concatenates the first `count` sequences in `slices`.
    pub open spec fn spec_concat_slices_upto<T>(slices: Seq<Seq<T>>, count: int) -> Seq<T>
        decreases count,
    {
        if count <= 0 || slices.len() == 0 {
            Seq::empty()
        } else {
            spec_concat_slices_upto(slices, count - 1) + slices[count - 1]
        }
    }

    /// Concatenates all sequences in `slices` in order.
    pub open spec fn spec_concat_slices<T>(slices: Seq<Seq<T>>) -> Seq<T> {
        spec_concat_slices_upto(slices, slices.len() as int)
    }

    /// Step decomposition of [`spec_concat_slices_upto`].
    pub(crate) proof fn lemma_concat_slices_upto_step<T>(slices: Seq<Seq<T>>, count: int)
        requires
            1 <= count && count <= slices.len(),
        ensures
            spec_concat_slices_upto(slices, count)
                =~= spec_concat_slices_upto(slices, count - 1) + slices[count - 1],
            spec_concat_slices_upto(slices, count).len()
                == spec_concat_slices_upto(slices, count - 1).len() + slices[count - 1].len(),
    {
    }

    /// The first `lo` sequences are a prefix of the first `hi` in [`spec_concat_slices_upto`].
    pub(crate) proof fn lemma_concat_slices_upto_prefix<T>(
        slices: Seq<Seq<T>>,
        lo: int,
        hi: int,
    )
        requires
            0 <= lo && lo <= hi && hi <= slices.len(),
        ensures
            ({
                let start = spec_concat_slices_upto(slices, lo);
                let all = spec_concat_slices_upto(slices, hi);
                start.len() <= all.len() && all.subrange(0, start.len() as int) =~= start
            }),
        decreases hi - lo,
    {
        if lo < hi {
            lemma_concat_slices_upto_prefix(slices, lo, hi - 1);
            let start = spec_concat_slices_upto(slices, lo);
            let shorter = spec_concat_slices_upto(slices, hi - 1);
            assert(spec_concat_slices_upto(slices, hi) =~= shorter + slices[hi - 1]);
            assert(shorter.subrange(0, start.len() as int) =~= start);
        }
    }

    /// One more sequence at the end adds its items at the end of [`spec_concat_slices`].
    pub(crate) proof fn lemma_concat_slices_push<T>(slices: Seq<Seq<T>>, last: Seq<T>)
        ensures
            spec_concat_slices(slices.push(last)) =~= spec_concat_slices(slices) + last,
    {
        let count = slices.len() as int;
        lemma_concat_slices_upto_push(slices, last, count);
        assert(slices.push(last)[count] == last);
        if count == 0 {
            assert(spec_concat_slices(slices) =~= Seq::<T>::empty());
        }
    }

    /// The first `count` sequences concatenate to the same items after one more is added.
    proof fn lemma_concat_slices_upto_push<T>(slices: Seq<Seq<T>>, last: Seq<T>, count: int)
        requires
            0 <= count && count <= slices.len(),
        ensures
            spec_concat_slices_upto(slices.push(last), count)
                == spec_concat_slices_upto(slices, count),
        decreases count,
    {
        if count > 0 {
            lemma_concat_slices_upto_push(slices, last, count - 1);
        }
    }

    /// Adds up the bytes of `items`, where `size` gives the bytes of one item.
    pub open spec fn spec_item_bytes<T>(items: Seq<T>, size: spec_fn(T) -> nat) -> nat
        decreases items.len(),
    {
        if items.len() == 0 {
            0
        } else {
            spec_item_bytes(items.drop_last(), size) + size(items.last())
        }
    }

    /// Adding one item adds its bytes to [`spec_item_bytes`].
    pub(crate) proof fn lemma_item_bytes_push<T>(items: Seq<T>, item: T, size: spec_fn(T) -> nat)
        ensures
            spec_item_bytes(items.push(item), size) == spec_item_bytes(items, size) + size(item),
    {
        assert(items.push(item).drop_last() =~= items);
    }

    /// A prefix never holds more bytes than the whole sequence.
    pub(crate) proof fn lemma_item_bytes_prefix<T>(
        prefix: Seq<T>,
        rest: Seq<T>,
        size: spec_fn(T) -> nat,
    )
        ensures
            spec_item_bytes(prefix, size) <= spec_item_bytes(prefix + rest, size),
        decreases rest.len(),
    {
        if rest.len() == 0 {
            assert(prefix + rest =~= prefix);
        } else {
            assert((prefix + rest).drop_last() =~= prefix + rest.drop_last());
            lemma_item_bytes_prefix(prefix, rest.drop_last(), size);
        }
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
    pub(crate) proof fn lemma_common_prefix_unique<T>(inputs: Seq<Seq<T>>, p: int)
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
    pub(crate) proof fn lemma_suffix_concat_upto_step<T>(inputs: Seq<Seq<T>>, p: int, count: int)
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
    pub(crate) proof fn lemma_suffix_concat_upto_mono<T>(
        inputs: Seq<Seq<T>>,
        p: int,
        lo: int,
        hi: int,
    )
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
}
