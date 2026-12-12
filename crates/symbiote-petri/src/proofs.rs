//! Verus-verified structural kernels and formal proofs for `symbiote-petri`.

use alloc::vec::Vec;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Map, Seq, int, nat, old};

/// Flattened input-arc tuple `(transition_idx, place_raw, guard_class)` for Verus checking.
pub(crate) type RawInputArc = (usize, u16, Option<usize>);

verin::verus! {
    /// Specification predicate identifying a pair of arcs that violates `ConflictsResolved`.
    pub open spec fn spec_pair_has_conflict(a: RawInputArc, b: RawInputArc) -> bool {
        a.0 != b.0 && a.1 == b.1 && (a.2.is_none() || b.2.is_none() || a.2 == b.2)
    }

    /// `ConflictsResolved` invariant over a sequence of flattened input arcs.
    pub open spec fn spec_arcs_conflict_resolved(arcs: Seq<RawInputArc>) -> bool {
        forall|i: int, j: int|
            0 <= i < arcs.len() && 0 <= j < arcs.len()
            ==> !spec_pair_has_conflict(#[trigger] arcs[i], #[trigger] arcs[j])
    }

    /// Check whether two individual arcs conflict.
    fn pair_has_conflict(a: RawInputArc, b: RawInputArc) -> (out: bool)
        ensures
            out == spec_pair_has_conflict(a, b),
    {
        if a.0 != b.0 && a.1 == b.1 {
            match (a.2, b.2) {
                (Some(ga), Some(gb)) => ga == gb,
                _ => true,
            }
        } else {
            false
        }
    }

    /// Search for a conflicting pair with left index in `[a_lo..a_hi)` and right index in `[b_lo..b_hi)`.
    fn find_conflict_between(
        arcs: &[RawInputArc],
        a_lo: usize,
        a_hi: usize,
        b_lo: usize,
        b_hi: usize,
    ) -> (out: Option<(usize, usize)>)
        requires
            a_lo <= a_hi <= arcs@.len(),
            b_lo <= b_hi <= arcs@.len(),
        ensures
            out.is_none() <==> (
                forall|i: int, j: int|
                    a_lo <= i < a_hi && b_lo <= j < b_hi
                    ==> !spec_pair_has_conflict(#[trigger] arcs@[i], #[trigger] arcs@[j])
            ),
            out matches Some((i, j)) ==> (
                a_lo <= i < a_hi
                && b_lo <= j < b_hi
                && spec_pair_has_conflict(arcs@[i as int], arcs@[j as int])
            ),
        decreases (a_hi - a_lo) + (b_hi - b_lo),
    {
        if a_lo == a_hi || b_lo == b_hi {
            return None;
        }
        let a_len = a_hi - a_lo;
        let b_len = b_hi - b_lo;
        if a_len == 1 && b_len == 1 {
            if pair_has_conflict(arcs[a_lo], arcs[b_lo]) {
                return Some((a_lo, b_lo));
            }
            return None;
        }
        if a_len >= b_len {
            let mid = a_lo + a_len / 2;
            if let Some(found) = find_conflict_between(arcs, a_lo, mid, b_lo, b_hi) {
                return Some(found);
            }
            find_conflict_between(arcs, mid, a_hi, b_lo, b_hi)
        } else {
            let mid = b_lo + b_len / 2;
            if let Some(found) = find_conflict_between(arcs, a_lo, a_hi, b_lo, mid) {
                return Some(found);
            }
            find_conflict_between(arcs, a_lo, a_hi, mid, b_hi)
        }
    }

    /// Search for a conflicting pair within `arcs[lo..hi]` using balanced divide-and-conquer.
    fn find_conflict_in_range(
        arcs: &[RawInputArc],
        lo: usize,
        hi: usize,
    ) -> (out: Option<(usize, usize)>)
        requires
            lo <= hi <= arcs@.len(),
        ensures
            out.is_none() <==> (
                forall|i: int, j: int|
                    lo <= i < hi && lo <= j < hi
                    ==> !spec_pair_has_conflict(#[trigger] arcs@[i], #[trigger] arcs@[j])
            ),
            out matches Some((i, j)) ==> (
                lo <= i < hi
                && lo <= j < hi
                && spec_pair_has_conflict(arcs@[i as int], arcs@[j as int])
            ),
        decreases hi - lo,
    {
        let len = hi - lo;
        if len <= 1 {
            return None;
        }
        let mid = lo + len / 2;
        if let Some(found) = find_conflict_in_range(arcs, lo, mid) {
            return Some(found);
        }
        if let Some(found) = find_conflict_in_range(arcs, mid, hi) {
            return Some(found);
        }
        let cross = find_conflict_between(arcs, lo, mid, mid, hi);
        proof {
            if cross.is_none() {
                assert forall|i: int, j: int|
                    lo <= i < hi && lo <= j < hi
                    implies !spec_pair_has_conflict(#[trigger] arcs@[i], #[trigger] arcs@[j])
                by {
                    if i < mid && j >= mid {
                        assert(!spec_pair_has_conflict(arcs@[i], arcs@[j]));
                    } else if i >= mid && j < mid {
                        assert(!spec_pair_has_conflict(arcs@[j], arcs@[i]));
                    }
                };
            }
        }
        cross
    }

    /// Scan `arcs` for a pair violating `ConflictsResolved`.
    pub(crate) fn find_conflict_arc_pair(arcs: &[RawInputArc]) -> (out: Option<(usize, usize)>)
        ensures
            out.is_none() <==> spec_arcs_conflict_resolved(arcs@),
            out matches Some((i, j)) ==> (
                i < arcs@.len()
                && j < arcs@.len()
                && spec_pair_has_conflict(arcs@[i as int], arcs@[j as int])
            ),
    {
        find_conflict_in_range(arcs, 0, arcs.len())
    }

    /// Prove that under `ConflictsResolved`, at most one `Transition` sharing `place`
    /// matches any given `guard`.
    pub proof fn conflict_select_unique(
        arcs: Seq<RawInputArc>,
        i: int,
        j: int,
        place: u16,
        guard: usize,
    )
        requires
            spec_arcs_conflict_resolved(arcs),
            0 <= i < arcs.len(),
            0 <= j < arcs.len(),
            arcs[i].1 == place,
            arcs[j].1 == place,
            arcs[i].2 == Some(guard),
            arcs[j].2 == Some(guard),
        ensures
            arcs[i].0 == arcs[j].0,
    {
        assert(!spec_pair_has_conflict(arcs[i], arcs[j]));
    }

    /// Recursive multiset occurrence count of `target` in `places`.
    pub open spec fn spec_count_in_seq(places: Seq<u16>, target: u16) -> nat
        decreases places.len(),
    {
        if places.len() == 0 {
            0
        } else {
            let prefix = places.drop_last();
            let inc: nat = if places.last() == target { 1 } else { 0 };
            spec_count_in_seq(prefix, target) + inc
        }
    }

    /// Lemma: `spec_count_in_seq` distributes additively across sequence concatenation.
    pub proof fn lemma_count_concat(a: Seq<u16>, b: Seq<u16>, target: u16)
        ensures
            spec_count_in_seq(a + b, target)
                == spec_count_in_seq(a, target) + spec_count_in_seq(b, target),
        decreases b.len(),
    {
        if b.len() == 0 {
            assert(a + b =~= a);
        } else {
            let b_pre = b.drop_last();
            assert((a + b).drop_last() =~= a + b_pre);
            assert((a + b).last() == b.last());
            lemma_count_concat(a, b_pre, target);
        }
    }

    /// Count occurrences of `target` in `places[lo..hi]` with logarithmic stack depth.
    fn count_in_range(places: &[u16], lo: usize, hi: usize, target: u16) -> (out: usize)
        requires
            lo <= hi <= places@.len(),
        ensures
            out <= hi - lo,
            out as nat == spec_count_in_seq(places@.subrange(lo as int, hi as int), target),
        decreases hi - lo,
    {
        let len = hi - lo;
        if len == 0 {
            return 0;
        }
        if len == 1 {
            proof {
                let s = places@.subrange(lo as int, hi as int);
                assert(s.len() == 1);
                assert(s.drop_last().len() == 0);
                assert(spec_count_in_seq(s.drop_last(), target) == 0);
                assert(s.last() == places@[lo as int]);
            }
            if places[lo] == target {
                return 1;
            }
            return 0;
        }
        let mid = lo + len / 2;
        let left = count_in_range(places, lo, mid, target);
        let right = count_in_range(places, mid, hi, target);
        proof {
            let s_left = places@.subrange(lo as int, mid as int);
            let s_right = places@.subrange(mid as int, hi as int);
            assert(places@.subrange(lo as int, hi as int) =~= s_left + s_right);
            lemma_count_concat(s_left, s_right, target);
        }
        left + right
    }

    /// Count occurrences of `target` inside `places` with exact Verus equivalence.
    pub(crate) fn count_place_occurrences(places: &[u16], target: u16) -> (out: usize)
        ensures
            out as nat == spec_count_in_seq(places@, target),
    {
        proof {
            assert(places@.subrange(0, places@.len() as int) =~= places@);
        }
        count_in_range(places, 0, places.len(), target)
    }

    /// Multiset token count at `place` under a total `Map<u16, nat>` marking.
    pub open spec fn spec_marking_count(m: Map<u16, nat>, place: u16) -> nat {
        if m.dom().contains(place) {
            m[place]
        } else {
            0
        }
    }

    /// Multiset enablement predicate: every place holds at least as many tokens as consumed.
    pub open spec fn spec_enabled(m: Map<u16, nat>, inputs: Seq<u16>) -> bool {
        forall|p: u16| #[trigger] spec_count_in_seq(inputs, p) <= spec_marking_count(m, p)
    }

    /// Post-firing multiset marking for consuming `inputs` and producing `outputs`.
    pub open spec fn spec_fire_marking(
        m: Map<u16, nat>,
        inputs: Seq<u16>,
        outputs: Seq<u16>,
    ) -> Map<u16, nat> {
        let dom = m.dom().union(inputs.to_set()).union(outputs.to_set());
        Map::new(
            dom,
            |p: u16| (spec_marking_count(m, p) - spec_count_in_seq(inputs, p)
                + spec_count_in_seq(outputs, p)) as nat,
        )
    }

    /// Two transitions have disjoint inputs when no place appears in both input sequences.
    pub open spec fn spec_inputs_disjoint(inputs_a: Seq<u16>, inputs_b: Seq<u16>) -> bool {
        forall|i: int, j: int|
            0 <= i < inputs_a.len() && 0 <= j < inputs_b.len()
            ==> (#[trigger] inputs_a[i]) != (#[trigger] inputs_b[j])
    }

    /// Lemma: a positive occurrence count implies an index witnessing that element.
    pub proof fn lemma_count_pos_implies_exists(places: Seq<u16>, target: u16) -> (idx: int)
        requires
            spec_count_in_seq(places, target) > 0,
        ensures
            0 <= idx < places.len(),
            places[idx] == target,
        decreases places.len(),
    {
        if places.last() == target {
            places.len() - 1
        } else {
            let prefix = places.drop_last();
            let idx = lemma_count_pos_implies_exists(prefix, target);
            assert(places[idx] == prefix[idx]);
            idx
        }
    }

    /// Lemma: disjoint input sequences cannot both consume a positive count from the same place.
    pub proof fn lemma_disjoint_counts_exclusive(
        inputs_a: Seq<u16>,
        inputs_b: Seq<u16>,
        p: u16,
    )
        requires
            spec_inputs_disjoint(inputs_a, inputs_b),
        ensures
            spec_count_in_seq(inputs_a, p) == 0 || spec_count_in_seq(inputs_b, p) == 0,
    {
        if spec_count_in_seq(inputs_a, p) > 0 && spec_count_in_seq(inputs_b, p) > 0 {
            let i = lemma_count_pos_implies_exists(inputs_a, p);
            let j = lemma_count_pos_implies_exists(inputs_b, p);
            assert(inputs_a[i] == inputs_b[j]);
        }
    }

    /// Prove exact multiset count preservation on `fire`:
    /// `post_count == pre_count - consumed + produced`.
    pub proof fn fire_count_preservation(
        m: Map<u16, nat>,
        inputs: Seq<u16>,
        outputs: Seq<u16>,
        p: u16,
    )
        requires
            spec_enabled(m, inputs),
        ensures
            spec_marking_count(spec_fire_marking(m, inputs, outputs), p)
                == spec_marking_count(m, p) - spec_count_in_seq(inputs, p)
                    + spec_count_in_seq(outputs, p),
    {
        assert(spec_count_in_seq(inputs, p) <= spec_marking_count(m, p));
        let post = spec_fire_marking(m, inputs, outputs);
        if !post.dom().contains(p) {
            if spec_count_in_seq(inputs, p) > 0 {
                let idx = lemma_count_pos_implies_exists(inputs, p);
                assert(inputs.contains(p)) by {
                    assert(inputs[idx] == p);
                };
                assert(inputs.to_set().contains(p));
            }
            if spec_count_in_seq(outputs, p) > 0 {
                let idx = lemma_count_pos_implies_exists(outputs, p);
                assert(outputs.contains(p)) by {
                    assert(outputs[idx] == p);
                };
                assert(outputs.to_set().contains(p));
            }
            assert(!m.dom().contains(p));
        }
    }

    /// Prove the multiset token-count diamond commutation law for two input-disjoint
    /// enabled transitions: firing `a` then `b` preserves mutual enablement and yields
    /// the exact same per-place token counts (`Map<u16, nat>`) as firing `b` then `a`.
    ///
    /// On colored canonical `Marking<T>` values, fixed-index firing additionally requires
    /// no cross-write into the other transition's input places so canonical insertion does
    /// not shift saved indices; value-selected firing commutes for all input-disjoint pairs.
    pub proof fn fire_disjoint_commutes(
        m: Map<u16, nat>,
        in_a: Seq<u16>,
        out_a: Seq<u16>,
        in_b: Seq<u16>,
        out_b: Seq<u16>,
    )
        requires
            spec_enabled(m, in_a),
            spec_enabled(m, in_b),
            spec_inputs_disjoint(in_a, in_b),
        ensures
            spec_enabled(spec_fire_marking(m, in_a, out_a), in_b),
            spec_enabled(spec_fire_marking(m, in_b, out_b), in_a),
            spec_fire_marking(spec_fire_marking(m, in_a, out_a), in_b, out_b)
                =~= spec_fire_marking(spec_fire_marking(m, in_b, out_b), in_a, out_a),
    {
        let m_a = spec_fire_marking(m, in_a, out_a);
        let m_b = spec_fire_marking(m, in_b, out_b);
        let m_ab = spec_fire_marking(m_a, in_b, out_b);
        let m_ba = spec_fire_marking(m_b, in_a, out_a);

        assert forall|p: u16| #[trigger] spec_count_in_seq(in_b, p) <= spec_marking_count(m_a, p)
        by {
            lemma_disjoint_counts_exclusive(in_a, in_b, p);
            fire_count_preservation(m, in_a, out_a, p);
        };

        assert forall|p: u16| #[trigger] spec_count_in_seq(in_a, p) <= spec_marking_count(m_b, p)
        by {
            lemma_disjoint_counts_exclusive(in_a, in_b, p);
            fire_count_preservation(m, in_b, out_b, p);
        };

        assert(m_ab.dom() =~= m_ba.dom());
        assert forall|p: u16| #[trigger] m_ab.dom().contains(p) implies m_ab[p] == m_ba[p]
        by {
            lemma_disjoint_counts_exclusive(in_a, in_b, p);
            fire_count_preservation(m, in_a, out_a, p);
            fire_count_preservation(m_a, in_b, out_b, p);
            fire_count_preservation(m, in_b, out_b, p);
            fire_count_preservation(m_b, in_a, out_a, p);
        };
    }

    /// Check whether `needle` appears in `haystack[lo..hi]` with logarithmic stack depth.
    fn contains_in_range(haystack: &[u16], lo: usize, hi: usize, needle: u16) -> (out: bool)
        requires
            lo <= hi <= haystack@.len(),
        ensures
            out <==> (
                exists|i: int| lo <= i < hi && (#[trigger] haystack@[i]) == needle
            ),
        decreases hi - lo,
    {
        let len = hi - lo;
        if len == 0 {
            return false;
        }
        if len == 1 {
            return haystack[lo] == needle;
        }
        let mid = lo + len / 2;
        if contains_in_range(haystack, lo, mid, needle) {
            return true;
        }
        contains_in_range(haystack, mid, hi, needle)
    }

    /// Check whether `needle` appears anywhere in `haystack`.
    pub(crate) fn slice_contains_u16(haystack: &[u16], needle: u16) -> (out: bool)
        ensures
            out <==> (
                exists|i: int| 0 <= i < haystack@.len() && (#[trigger] haystack@[i]) == needle
            ),
    {
        contains_in_range(haystack, 0, haystack.len(), needle)
    }

    /// Specification predicate: all elements in `ids` lie in `1..=max_id`, are strictly
    /// increasing (hence pairwise distinct), and are disjoint from `existing`.
    pub open spec fn spec_fresh_ids(ids: Seq<u16>, existing: Seq<u16>, max_id: u16) -> bool {
        (forall|k: int| 0 <= k < ids.len() ==> 1 <= (#[trigger] ids[k]) <= max_id)
            && (forall|a: int, b: int|
                0 <= a < b < ids.len() ==> (#[trigger] ids[a]) < (#[trigger] ids[b]))
            && (forall|k: int, e: int|
                0 <= k < ids.len() && 0 <= e < existing.len()
                ==> (#[trigger] ids[k]) != (#[trigger] existing[e]))
    }

    /// Collect up to `target_count` fresh `u16` IDs from `[lo..=hi]` disjoint from `existing`.
    fn collect_fresh_u16_in_range(
        existing: &[u16],
        lo: u16,
        hi: u16,
        target_count: usize,
        max_id: u16,
        out: &mut Vec<u16>,
    )
        requires
            1 <= lo <= hi <= max_id,
            old(out)@.len() <= target_count,
            spec_fresh_ids(old(out)@, existing@, max_id),
            forall|k: int| 0 <= k < old(out)@.len() ==> (#[trigger] old(out)@[k]) < lo,
        ensures
            final(out)@.len() <= target_count,
            final(out)@.len() >= old(out)@.len(),
            spec_fresh_ids(final(out)@, existing@, max_id),
            forall|k: int| 0 <= k < final(out)@.len() ==> (#[trigger] final(out)@[k]) <= hi,
        decreases hi - lo,
    {
        if out.len() == target_count {
            return;
        }
        if lo == hi {
            if !slice_contains_u16(existing, lo) {
                out.push(lo);
            }
            return;
        }
        let mid = lo + (hi - lo) / 2;
        collect_fresh_u16_in_range(existing, lo, mid, target_count, max_id, out);
        collect_fresh_u16_in_range(existing, mid + 1, hi, target_count, max_id, out);
    }

    /// Allocate up to `count` fresh strictly increasing IDs in `1..=max_id` disjoint from `existing`.
    pub(crate) fn allocate_fresh_u16_ids(
        existing: &[u16],
        count: usize,
        max_id: u16,
    ) -> (out: Vec<u16>)
        requires
            max_id >= 1,
        ensures
            out@.len() <= count,
            spec_fresh_ids(out@, existing@, max_id),
    {
        let mut fresh = Vec::with_capacity(count);
        collect_fresh_u16_in_range(existing, 1, max_id, count, max_id, &mut fresh);
        fresh
    }

    /// Remap a child input arc through injective `place_map` and `trans_map`.
    pub open spec fn spec_remap_arc(
        arc: RawInputArc,
        trans_map: Map<usize, usize>,
        place_map: Map<u16, u16>,
    ) -> RawInputArc {
        (trans_map[arc.0], place_map[arc.1], arc.2)
    }

    /// Prove that `splice` with injective fresh `place_map` and `trans_map` disjoint from
    /// parent IDs preserves both fresh-ID disjointness and `ConflictsResolved`.
    pub proof fn splice_preserves_conflicts_resolved(
        parent_arcs: Seq<RawInputArc>,
        child_arcs: Seq<RawInputArc>,
        trans_map: Map<usize, usize>,
        place_map: Map<u16, u16>,
    )
        requires
            spec_arcs_conflict_resolved(parent_arcs),
            spec_arcs_conflict_resolved(child_arcs),
            // Every child arc's transition and place are in the map domains.
            forall|k: int|
                0 <= k < child_arcs.len() ==> (
                    trans_map.dom().contains((#[trigger] child_arcs[k]).0)
                    && place_map.dom().contains(child_arcs[k].1)
                ),
            // Fresh place_map is injective on child places.
            forall|a: int, b: int|
                0 <= a < child_arcs.len() && 0 <= b < child_arcs.len()
                && place_map[(#[trigger] child_arcs[a]).1] == place_map[(#[trigger] child_arcs[b]).1]
                ==> child_arcs[a].1 == child_arcs[b].1,
            // Fresh trans_map is injective on child transitions.
            forall|a: int, b: int|
                0 <= a < child_arcs.len() && 0 <= b < child_arcs.len()
                && trans_map[(#[trigger] child_arcs[a]).0] == trans_map[(#[trigger] child_arcs[b]).0]
                ==> child_arcs[a].0 == child_arcs[b].0,
            // Fresh child places and transitions are disjoint from all parent arcs.
            forall|p_idx: int, c_idx: int|
                0 <= p_idx < parent_arcs.len() && 0 <= c_idx < child_arcs.len()
                ==> (
                    place_map[(#[trigger] child_arcs[c_idx]).1] != (#[trigger] parent_arcs[p_idx]).1
                    && trans_map[child_arcs[c_idx].0] != parent_arcs[p_idx].0
                ),
        ensures
            ({
                let remapped = Seq::new(
                    child_arcs.len(),
                    |k: int| spec_remap_arc(child_arcs[k], trans_map, place_map),
                );
                let combined = parent_arcs + remapped;
                (forall|p_idx: int, c_idx: int|
                    0 <= p_idx < parent_arcs.len() && 0 <= c_idx < remapped.len()
                    ==> (
                        (#[trigger] remapped[c_idx]).1 != (#[trigger] parent_arcs[p_idx]).1
                        && remapped[c_idx].0 != parent_arcs[p_idx].0
                    ))
                && spec_arcs_conflict_resolved(combined)
            }),
    {
        let remapped = Seq::new(
            child_arcs.len(),
            |k: int| spec_remap_arc(child_arcs[k], trans_map, place_map),
        );
        let combined = parent_arcs + remapped;
        let p_len = parent_arcs.len();

        assert forall|i: int, j: int|
            0 <= i < combined.len() && 0 <= j < combined.len()
            implies !spec_pair_has_conflict(#[trigger] combined[i], #[trigger] combined[j])
        by {
            if i < p_len && j < p_len {
                assert(combined[i] == parent_arcs[i]);
                assert(combined[j] == parent_arcs[j]);
                assert(!spec_pair_has_conflict(parent_arcs[i], parent_arcs[j]));
            } else if i >= p_len && j >= p_len {
                let ci = i - p_len;
                let cj = j - p_len;
                assert(combined[i] == remapped[ci]);
                assert(combined[j] == remapped[cj]);
                if combined[i].0 != combined[j].0 && combined[i].1 == combined[j].1 {
                    assert(place_map[child_arcs[ci].1] == place_map[child_arcs[cj].1]);
                    assert(child_arcs[ci].1 == child_arcs[cj].1);
                    assert(child_arcs[ci].0 != child_arcs[cj].0);
                    assert(!spec_pair_has_conflict(child_arcs[ci], child_arcs[cj]));
                }
            } else if i < p_len && j >= p_len {
                let cj = j - p_len;
                assert(combined[i] == parent_arcs[i]);
                assert(combined[j] == remapped[cj]);
                assert(place_map[child_arcs[cj].1] != parent_arcs[i].1);
            } else {
                let ci = i - p_len;
                assert(combined[i] == remapped[ci]);
                assert(combined[j] == parent_arcs[j]);
                assert(place_map[child_arcs[ci].1] != parent_arcs[j].1);
            }
        };
    }
}
