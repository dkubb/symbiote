//! Verus-verified structural kernels and formal proofs for `symbiote-petri`.

use alloc::vec::Vec;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Map, Seq, int, nat, old};

use crate::id::{PlaceId, TransitionId};
use crate::net::MAX_OUTPUT_PLACES;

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
                && i < j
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
                && i < j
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

    /// Return `true` when input arc `arc` matches a `Token` carrying canonical guard tag `token_tag`.
    ///
    /// Mirrors [`crate::token::GuardedToken::guard_tag`]: an unguarded arc (`None`) matches
    /// every token, and a guarded arc (`Some(guard)`) matches iff `guard == token_tag`.
    pub open spec fn spec_arc_matches_tag(arc: RawInputArc, token_tag: usize) -> bool {
        match arc.2 {
            None => true,
            Some(guard) => guard == token_tag,
        }
    }

    /// Prove that equality-based guard matching against a token's single canonical
    /// `guard_tag` makes distinct sibling guards (`g1 != g2`) mutually disjoint on
    /// every token (`BUG-026` / `PROOF-CANDIDATE-002`).
    pub proof fn distinct_guards_disjoint_on_token<G>(token_tag: G, g1: G, g2: G)
        requires
            token_tag == g1,
            token_tag == g2,
        ensures
            g1 == g2,
    {
    }

    /// Prove that under `ConflictsResolved` (`spec_arcs_conflict_resolved`) and
    /// single-tag guard matching (`spec_arc_matches_tag`), at most one `Transition`
    /// reading from `place` can match any given token tag (covering both guarded
    /// and unguarded arcs).
    pub proof fn conflicts_resolved_at_most_one_transition_matches_token(
        arcs: Seq<RawInputArc>,
        i: int,
        j: int,
        place: u16,
        token_tag: usize,
    )
        requires
            spec_arcs_conflict_resolved(arcs),
            0 <= i < arcs.len(),
            0 <= j < arcs.len(),
            arcs[i].1 == place,
            arcs[j].1 == place,
            spec_arc_matches_tag(arcs[i], token_tag),
            spec_arc_matches_tag(arcs[j], token_tag),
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

    /// Count how many integer values in `[lo..=hi]` do not appear in `existing`.
    pub open spec fn spec_fresh_count_in_range(existing: Seq<u16>, lo: int, hi: int) -> nat
        decreases if lo <= hi { hi - lo + 1 } else { 0 },
    {
        if lo > hi {
            0
        } else {
            let tail = spec_fresh_count_in_range(existing, lo + 1, hi);
            if exists|i: int| 0 <= i < existing.len() && (#[trigger] existing[i]) as int == lo {
                tail
            } else {
                tail + 1
            }
        }
    }

    /// Prove that `spec_fresh_count_in_range` splits additively across `[lo..=mid]` and `[mid+1..=hi]`.
    proof fn lemma_fresh_count_split(existing: Seq<u16>, lo: int, mid: int, hi: int)
        requires
            lo <= mid < hi,
        ensures
            spec_fresh_count_in_range(existing, lo, hi)
                == spec_fresh_count_in_range(existing, lo, mid)
                    + spec_fresh_count_in_range(existing, mid + 1, hi),
        decreases mid - lo,
    {
        if lo < mid {
            lemma_fresh_count_split(existing, lo + 1, mid, hi);
        } else {
            assert(spec_fresh_count_in_range(existing, lo + 1, mid) == 0);
        }
    }

    /// Prove that every integer in `[lo..=hi]` is fresh when `existing` is empty.
    proof fn lemma_fresh_count_empty(lo: int, hi: int)
        requires
            lo <= hi + 1,
        ensures
            spec_fresh_count_in_range(Seq::empty(), lo, hi) == (hi - lo + 1) as nat,
        decreases if lo <= hi { hi - lo + 1 } else { 0 },
    {
        if lo <= hi {
            lemma_fresh_count_empty(lo + 1, hi);
        }
    }

    /// Prove that appending a value strictly below `lo` does not change freshness in `[lo..=hi]`.
    proof fn lemma_fresh_count_push_below(prefix: Seq<u16>, val: u16, lo: int, hi: int)
        requires
            (val as int) < lo,
            lo <= hi + 1,
        ensures
            spec_fresh_count_in_range(prefix.push(val), lo, hi)
                == spec_fresh_count_in_range(prefix, lo, hi),
        decreases if lo <= hi { hi - lo + 1 } else { 0 },
    {
        if lo <= hi {
            let pushed = prefix.push(val);
            assert((exists|i: int| 0 <= i < pushed.len() && (#[trigger] pushed[i]) as int == lo)
                <==> (exists|i: int| 0 <= i < prefix.len() && (#[trigger] prefix[i]) as int == lo))
            by {
                if exists|i: int| 0 <= i < pushed.len() && (#[trigger] pushed[i]) as int == lo {
                    let i = choose|i: int| 0 <= i < pushed.len() && (#[trigger] pushed[i]) as int == lo;
                    assert(i < prefix.len());
                    assert(prefix[i] == pushed[i]);
                }
                if exists|i: int| 0 <= i < prefix.len() && (#[trigger] prefix[i]) as int == lo {
                    let i = choose|i: int| 0 <= i < prefix.len() && (#[trigger] prefix[i]) as int == lo;
                    assert(pushed[i] == prefix[i]);
                }
            };
            lemma_fresh_count_push_below(prefix, val, lo + 1, hi);
        }
    }

    /// Prove that appending one element reduces `spec_fresh_count_in_range` by at most 1.
    proof fn lemma_fresh_count_push_at_most_one(prefix: Seq<u16>, val: u16, lo: int, hi: int)
        requires
            lo <= hi + 1,
        ensures
            spec_fresh_count_in_range(prefix.push(val), lo, hi) + 1
                >= spec_fresh_count_in_range(prefix, lo, hi),
        decreases if lo <= hi { hi - lo + 1 } else { 0 },
    {
        if lo <= hi {
            let pushed = prefix.push(val);
            if (val as int) == lo {
                lemma_fresh_count_push_below(prefix, val, lo + 1, hi);
            } else {
                assert((exists|i: int| 0 <= i < pushed.len() && (#[trigger] pushed[i]) as int == lo)
                    <==> (exists|i: int| 0 <= i < prefix.len() && (#[trigger] prefix[i]) as int == lo))
                by {
                    if exists|i: int| 0 <= i < pushed.len() && (#[trigger] pushed[i]) as int == lo {
                        let i = choose|i: int| 0 <= i < pushed.len() && (#[trigger] pushed[i]) as int == lo;
                        assert(i < prefix.len());
                        assert(prefix[i] == pushed[i]);
                    }
                    if exists|i: int| 0 <= i < prefix.len() && (#[trigger] prefix[i]) as int == lo {
                        let i = choose|i: int| 0 <= i < prefix.len() && (#[trigger] prefix[i]) as int == lo;
                        assert(pushed[i] == prefix[i]);
                    }
                };
                lemma_fresh_count_push_at_most_one(prefix, val, lo + 1, hi);
            }
        }
    }

    /// Prove the pigeonhole lower bound: at least `(hi - lo + 1) - existing.len()` values
    /// in `[lo..=hi]` are disjoint from `existing`.
    proof fn lemma_fresh_count_lower_bound(existing: Seq<u16>, lo: int, hi: int)
        requires
            lo <= hi + 1,
        ensures
            spec_fresh_count_in_range(existing, lo, hi) + existing.len() >= (hi - lo + 1) as nat,
        decreases existing.len(),
    {
        if existing.len() == 0 {
            assert(existing =~= Seq::empty());
            lemma_fresh_count_empty(lo, hi);
        } else {
            let prefix = existing.drop_last();
            let last = existing.last();
            assert(existing =~= prefix.push(last));
            lemma_fresh_count_lower_bound(prefix, lo, hi);
            lemma_fresh_count_push_at_most_one(prefix, last, lo, hi);
        }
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
            forall|k: int| 0 <= k < old(out)@.len()
                ==> (#[trigger] final(out)@[k]) == old(out)@[k],
            forall|k: int| old(out)@.len() <= k < final(out)@.len()
                ==> lo <= (#[trigger] final(out)@[k]),
            final(out)@.len() <= target_count,
            final(out)@.len() >= old(out)@.len(),
            final(out)@.len() == if old(out)@.len() + spec_fresh_count_in_range(existing@, lo as int, hi as int) <= target_count as nat {
                old(out)@.len() + spec_fresh_count_in_range(existing@, lo as int, hi as int)
            } else {
                target_count as nat
            },
            spec_fresh_ids(final(out)@, existing@, max_id),
            forall|k: int| 0 <= k < final(out)@.len() ==> (#[trigger] final(out)@[k]) <= hi,
        decreases hi - lo,
    {
        if out.len() == target_count {
            return;
        }
        if lo == hi {
            proof {
                assert(spec_fresh_count_in_range(existing@, lo as int + 1, hi as int) == 0);
            }
            if !slice_contains_u16(existing, lo) {
                out.push(lo);
            }
            return;
        }
        let mid = lo + (hi - lo) / 2;
        proof {
            lemma_fresh_count_split(existing@, lo as int, mid as int, hi as int);
        }
        collect_fresh_u16_in_range(existing, lo, mid, target_count, max_id, out);
        collect_fresh_u16_in_range(existing, mid + 1, hi, target_count, max_id, out);
    }

    /// Allocate up to `count` fresh strictly increasing IDs in `1..=max_id` disjoint from `existing`,
    /// returning exactly `count` IDs whenever `existing.len() + count <= max_id`.
    pub(crate) fn allocate_fresh_u16_ids(
        existing: &[u16],
        count: usize,
        max_id: u16,
    ) -> (out: Vec<u16>)
        requires
            max_id >= 1,
        ensures
            out@.len() == (if spec_fresh_count_in_range(existing@, 1, max_id as int) <= count as nat {
                spec_fresh_count_in_range(existing@, 1, max_id as int)
            } else {
                count as nat
            }),
            out@.len() <= count,
            existing@.len() + count <= max_id as int ==> out@.len() == count,
            spec_fresh_ids(out@, existing@, max_id),
    {
        let mut fresh = Vec::with_capacity(count.min(usize::from(max_id)));
        collect_fresh_u16_in_range(existing, 1, max_id, count, max_id, &mut fresh);
        proof {
            lemma_fresh_count_lower_bound(existing@, 1, max_id as int);
        }
        fresh
    }

    /// Convert raw `1..=4096` values into `PlaceId`s preserving exact length and values.
    fn collect_place_ids_from_raw(raws: &[u16], idx: usize, out: &mut Vec<PlaceId>)
        requires
            idx <= raws@.len(),
            old(out)@.len() == idx,
            forall|k: int| 0 <= k < raws@.len() ==> 1 <= (#[trigger] raws@[k]) <= 4096,
            forall|k: int| 0 <= k < idx ==> (#[trigger] old(out)@[k])@ == raws@[k],
        ensures
            final(out)@.len() == raws@.len(),
            forall|k: int| 0 <= k < raws@.len() ==> (#[trigger] final(out)@[k])@ == raws@[k],
        decreases raws@.len() - idx,
    {
        if idx == raws.len() {
            return;
        }
        if let Some(id) = PlaceId::try_from_u16(raws[idx]) {
            out.push(id);
        }
        collect_place_ids_from_raw(raws, idx + 1, out);
    }

    /// Convert raw `1..=4096` values into `TransitionId`s preserving exact length and values.
    fn collect_transition_ids_from_raw(raws: &[u16], idx: usize, out: &mut Vec<TransitionId>)
        requires
            idx <= raws@.len(),
            old(out)@.len() == idx,
            forall|k: int| 0 <= k < raws@.len() ==> 1 <= (#[trigger] raws@[k]) <= 4096,
            forall|k: int| 0 <= k < idx ==> (#[trigger] old(out)@[k])@ == raws@[k],
        ensures
            final(out)@.len() == raws@.len(),
            forall|k: int| 0 <= k < raws@.len() ==> (#[trigger] final(out)@[k])@ == raws@[k],
        decreases raws@.len() - idx,
    {
        if idx == raws.len() {
            return;
        }
        if let Some(id) = TransitionId::try_from_u16(raws[idx]) {
            out.push(id);
        }
        collect_transition_ids_from_raw(raws, idx + 1, out);
    }

    /// Allocate `count` fresh strictly increasing `PlaceId`s disjoint from `existing_raw`.
    ///
    /// Guarantees exact length `out.len() == count` whenever `existing_raw.len() + count <= 4096`.
    pub(crate) fn allocate_fresh_place_ids(
        existing_raw: &[u16],
        count: usize,
    ) -> (out: Vec<PlaceId>)
        ensures
            out@.len() <= count,
            out@.len() == (if spec_fresh_count_in_range(existing_raw@, 1, 4096) <= count as nat {
                spec_fresh_count_in_range(existing_raw@, 1, 4096)
            } else {
                count as nat
            }),
            existing_raw@.len() + count <= 4096 ==> out@.len() == count,
            forall|a: int, b: int|
                0 <= a < b < out@.len() ==> (#[trigger] out@[a])@ < (#[trigger] out@[b])@,
            forall|k: int, e: int|
                0 <= k < out@.len() && 0 <= e < existing_raw@.len()
                ==> (#[trigger] out@[k])@ != (#[trigger] existing_raw@[e]),
    {
        let raws = allocate_fresh_u16_ids(existing_raw, count, 4096);
        let mut out = Vec::with_capacity(raws.len());
        collect_place_ids_from_raw(&raws, 0, &mut out);
        out
    }

    /// Allocate `count` fresh strictly increasing `TransitionId`s disjoint from `existing_raw`.
    ///
    /// Guarantees exact length `out.len() == count` whenever `existing_raw.len() + count <= 4096`.
    pub(crate) fn allocate_fresh_transition_ids(
        existing_raw: &[u16],
        count: usize,
    ) -> (out: Vec<TransitionId>)
        ensures
            out@.len() <= count,
            out@.len() == (if spec_fresh_count_in_range(existing_raw@, 1, 4096) <= count as nat {
                spec_fresh_count_in_range(existing_raw@, 1, 4096)
            } else {
                count as nat
            }),
            existing_raw@.len() + count <= 4096 ==> out@.len() == count,
            forall|a: int, b: int|
                0 <= a < b < out@.len() ==> (#[trigger] out@[a])@ < (#[trigger] out@[b])@,
            forall|k: int, e: int|
                0 <= k < out@.len() && 0 <= e < existing_raw@.len()
                ==> (#[trigger] out@[k])@ != (#[trigger] existing_raw@[e]),
    {
        let raws = allocate_fresh_u16_ids(existing_raw, count, 4096);
        let mut out = Vec::with_capacity(raws.len());
        collect_transition_ids_from_raw(&raws, 0, &mut out);
        out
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

    /// Prove that an isolated continuation remap via injective fresh `trans_map` and `place_map`
    /// preserves `ConflictsResolved` on the remapped child and remains strictly disjoint from
    /// all existing parent and reserved continuation arcs.
    pub proof fn remap_preserves_conflicts_resolved(
        existing_arcs: Seq<RawInputArc>,
        child_arcs: Seq<RawInputArc>,
        trans_map: Map<usize, usize>,
        place_map: Map<u16, u16>,
    )
        requires
            spec_arcs_conflict_resolved(child_arcs),
            forall|k: int|
                0 <= k < child_arcs.len() ==> (
                    trans_map.dom().contains((#[trigger] child_arcs[k]).0)
                    && place_map.dom().contains(child_arcs[k].1)
                ),
            forall|a: int, b: int|
                0 <= a < child_arcs.len() && 0 <= b < child_arcs.len()
                && place_map[(#[trigger] child_arcs[a]).1] == place_map[(#[trigger] child_arcs[b]).1]
                ==> child_arcs[a].1 == child_arcs[b].1,
            forall|a: int, b: int|
                0 <= a < child_arcs.len() && 0 <= b < child_arcs.len()
                && trans_map[(#[trigger] child_arcs[a]).0] == trans_map[(#[trigger] child_arcs[b]).0]
                ==> child_arcs[a].0 == child_arcs[b].0,
            forall|e_idx: int, c_idx: int|
                0 <= e_idx < existing_arcs.len() && 0 <= c_idx < child_arcs.len()
                ==> (
                    place_map[(#[trigger] child_arcs[c_idx]).1] != (#[trigger] existing_arcs[e_idx]).1
                    && trans_map[child_arcs[c_idx].0] != existing_arcs[e_idx].0
                ),
        ensures
            ({
                let remapped = Seq::new(
                    child_arcs.len(),
                    |k: int| spec_remap_arc(child_arcs[k], trans_map, place_map),
                );
                spec_arcs_conflict_resolved(remapped)
                    && (forall|e_idx: int, c_idx: int|
                        0 <= e_idx < existing_arcs.len() && 0 <= c_idx < remapped.len()
                        ==> (
                            (#[trigger] remapped[c_idx]).1 != (#[trigger] existing_arcs[e_idx]).1
                            && remapped[c_idx].0 != existing_arcs[e_idx].0
                        ))
            }),
    {
        let remapped = Seq::new(
            child_arcs.len(),
            |k: int| spec_remap_arc(child_arcs[k], trans_map, place_map),
        );
        assert forall|i: int, j: int|
            0 <= i < remapped.len() && 0 <= j < remapped.len()
            implies !spec_pair_has_conflict(#[trigger] remapped[i], #[trigger] remapped[j])
        by {
            if remapped[i].0 != remapped[j].0 && remapped[i].1 == remapped[j].1 {
                assert(place_map[child_arcs[i].1] == place_map[child_arcs[j].1]);
                assert(child_arcs[i].1 == child_arcs[j].1);
                assert(child_arcs[i].0 != child_arcs[j].0);
                assert(!spec_pair_has_conflict(child_arcs[i], child_arcs[j]));
            }
        };
    }

    /// Remap every raw `PlaceId` in `places` through `place_map`.
    pub open spec fn spec_remap_places(places: Seq<u16>, place_map: Map<u16, u16>) -> Seq<u16> {
        Seq::new(places.len(), |k: int| place_map[places[k]])
    }

    /// Prove that injective place remapping preserves exact occurrence counts (and therefore
    /// exact `Terminal` in-degree `1`) for every remapped place in `child`.
    pub proof fn remap_preserves_terminal_in_degree(
        child_outputs: Seq<u16>,
        place_map: Map<u16, u16>,
        term: u16,
    )
        requires
            place_map.dom().contains(term),
            forall|k: int|
                0 <= k < child_outputs.len() ==> place_map.dom().contains(#[trigger] child_outputs[k]),
            forall|k: int|
                0 <= k < child_outputs.len()
                && place_map[#[trigger] child_outputs[k]] == place_map[term]
                ==> child_outputs[k] == term,
        ensures
            spec_count_in_seq(spec_remap_places(child_outputs, place_map), place_map[term])
                == spec_count_in_seq(child_outputs, term),
        decreases child_outputs.len(),
    {
        let remapped = spec_remap_places(child_outputs, place_map);
        if child_outputs.len() == 0 {
            assert(remapped.len() == 0);
        } else {
            let prefix = child_outputs.drop_last();
            let remapped_prefix = spec_remap_places(prefix, place_map);
            assert(remapped.drop_last() =~= remapped_prefix);
            let last_idx = child_outputs.len() - 1;
            assert(remapped.last() == place_map[child_outputs[last_idx]]);
            assert((remapped.last() == place_map[term]) <==> (child_outputs.last() == term));
            remap_preserves_terminal_in_degree(prefix, place_map, term);
        }
    }

    /// Substitute every occurrence of `child_exit` in `child_outputs` with `target_outputs`,
    /// remapping all non-exit child places through `place_map`.
    pub open spec fn spec_substitute_child_outputs(
        child_outputs: Seq<u16>,
        child_exit: u16,
        target_outputs: Seq<u16>,
        place_map: Map<u16, u16>,
    ) -> Seq<u16>
        decreases child_outputs.len(),
    {
        if child_outputs.len() == 0 {
            Seq::empty()
        } else {
            let prefix = spec_substitute_child_outputs(
                child_outputs.drop_last(),
                child_exit,
                target_outputs,
                place_map,
            );
            if child_outputs.last() == child_exit {
                prefix + target_outputs
            } else {
                prefix.push(place_map[child_outputs.last()])
            }
        }
    }

    /// Prove that substituting `child_exit -> target_outputs` in `child_outputs` yields exact
    /// multiplicity `spec_count_in_seq(child_outputs, child_exit) * spec_count_in_seq(target_outputs, term)`
    /// for every parent place `term` disjoint from remapped non-exit child places.
    pub proof fn lemma_substitute_child_outputs_count(
        child_outputs: Seq<u16>,
        child_exit: u16,
        target_outputs: Seq<u16>,
        place_map: Map<u16, u16>,
        term: u16,
    )
        requires
            forall|k: int|
                0 <= k < child_outputs.len() && (#[trigger] child_outputs[k]) != child_exit
                ==> (
                    place_map.dom().contains(child_outputs[k])
                    && place_map[child_outputs[k]] != term
                ),
        ensures
            spec_count_in_seq(
                spec_substitute_child_outputs(child_outputs, child_exit, target_outputs, place_map),
                term,
            ) == spec_count_in_seq(child_outputs, child_exit)
                * spec_count_in_seq(target_outputs, term),
        decreases child_outputs.len(),
    {
        if child_outputs.len() == 0 {
            let sub =
                spec_substitute_child_outputs(child_outputs, child_exit, target_outputs, place_map);
            assert(sub.len() == 0);
            assert(spec_count_in_seq(sub, term) == 0);
            assert(spec_count_in_seq(child_outputs, child_exit) == 0);
            let tgt_count = spec_count_in_seq(target_outputs, term);
            assert(0nat * tgt_count == 0nat) by (nonlinear_arith);
        } else {
            let prefix_raw = child_outputs.drop_last();
            let last_idx = child_outputs.len() - 1;
            assert(child_outputs[last_idx] == child_outputs.last());
            assert forall|k: int|
                0 <= k < prefix_raw.len() && (#[trigger] prefix_raw[k]) != child_exit
                implies (
                    place_map.dom().contains(prefix_raw[k])
                    && place_map[prefix_raw[k]] != term
                )
            by {
                assert(prefix_raw[k] == child_outputs[k]);
            };
            lemma_substitute_child_outputs_count(prefix_raw, child_exit, target_outputs, place_map, term);
            let prefix_sub =
                spec_substitute_child_outputs(prefix_raw, child_exit, target_outputs, place_map);
            let prev_exit = spec_count_in_seq(prefix_raw, child_exit);
            let tgt_count = spec_count_in_seq(target_outputs, term);
            if child_outputs.last() == child_exit {
                lemma_count_concat(prefix_sub, target_outputs, term);
                assert((prev_exit + 1) * tgt_count == prev_exit * tgt_count + tgt_count)
                    by (nonlinear_arith);
            } else {
                let mapped_last = place_map[child_outputs.last()];
                let pushed = prefix_sub.push(mapped_last);
                assert(pushed.drop_last() =~= prefix_sub);
                assert(pushed.last() == mapped_last);
                assert(mapped_last != term);
                assert(spec_count_in_seq(pushed, term) == spec_count_in_seq(prefix_sub, term));
            }
        }
    }

    /// Prove that structural `WorkflowNet::splice` with full `child_exit -> target_outputs`
    /// substitution yields exact `Terminal` in-degree
    /// `count(other_parent_outputs, term) + count(child_outputs, child_exit) * count(target_outputs, term)`.
    ///
    /// Consequently, parent `Terminal` in-degree `1` is preserved if and only if either
    /// `target_outputs` does not write `term` or `child.exit()` has exact in-degree `1`.
    pub proof fn splice_preserves_terminal_in_degree(
        other_parent_outputs: Seq<u16>,
        target_outputs: Seq<u16>,
        child_outputs: Seq<u16>,
        child_exit: u16,
        place_map: Map<u16, u16>,
        spliced_entry: u16,
        term: u16,
    )
        requires
            spec_count_in_seq(other_parent_outputs + target_outputs, term) == 1,
            spliced_entry != term,
            forall|k: int|
                0 <= k < child_outputs.len() && (#[trigger] child_outputs[k]) != child_exit
                ==> (
                    place_map.dom().contains(child_outputs[k])
                    && place_map[child_outputs[k]] != term
                ),
        ensures
            ({
                let rewired_parent_outputs = other_parent_outputs + Seq::empty().push(spliced_entry);
                let substituted_child_outputs =
                    spec_substitute_child_outputs(child_outputs, child_exit, target_outputs, place_map);
                let spliced_outputs = rewired_parent_outputs + substituted_child_outputs;
                spec_count_in_seq(spliced_outputs, term)
                    == spec_count_in_seq(other_parent_outputs, term)
                        + spec_count_in_seq(child_outputs, child_exit)
                            * spec_count_in_seq(target_outputs, term)
            }),
            ({
                let rewired_parent_outputs = other_parent_outputs + Seq::empty().push(spliced_entry);
                let substituted_child_outputs =
                    spec_substitute_child_outputs(child_outputs, child_exit, target_outputs, place_map);
                let spliced_outputs = rewired_parent_outputs + substituted_child_outputs;
                (spec_count_in_seq(spliced_outputs, term) == 1)
                    <==> (spec_count_in_seq(target_outputs, term) == 0
                        || spec_count_in_seq(child_outputs, child_exit) == 1)
            }),
            // Contrast: keeping `target_outputs` on `target` AND adding substituted child outputs
            // with `child_exit` in-degree >= 1 violates exact in-degree 1 whenever `target_outputs`
            // writes to `term`.
            (spec_count_in_seq(target_outputs, term) == 1
                && spec_count_in_seq(child_outputs, child_exit) >= 1) ==> (
                spec_count_in_seq(
                    (other_parent_outputs + target_outputs)
                        + spec_substitute_child_outputs(
                            child_outputs,
                            child_exit,
                            target_outputs,
                            place_map,
                        ),
                    term,
                ) >= 2
            ),
    {
        lemma_count_concat(other_parent_outputs, target_outputs, term);
        lemma_substitute_child_outputs_count(child_outputs, child_exit, target_outputs, place_map, term);

        let entry_seq = Seq::empty().push(spliced_entry);
        assert(entry_seq.len() == 1);
        assert(entry_seq.drop_last().len() == 0);
        assert(entry_seq.last() == spliced_entry);
        assert(spec_count_in_seq(entry_seq.drop_last(), term) == 0);
        assert(spec_count_in_seq(entry_seq, term) == 0);

        let rewired_parent = other_parent_outputs + entry_seq;
        lemma_count_concat(other_parent_outputs, entry_seq, term);

        let substituted =
            spec_substitute_child_outputs(child_outputs, child_exit, target_outputs, place_map);
        lemma_count_concat(rewired_parent, substituted, term);
        lemma_count_concat(other_parent_outputs + target_outputs, substituted, term);

        let other_c = spec_count_in_seq(other_parent_outputs, term);
        let tgt_c = spec_count_in_seq(target_outputs, term);
        let exit_c = spec_count_in_seq(child_outputs, child_exit);
        assert((other_c + exit_c * tgt_c == 1) <==> (tgt_c == 0 || exit_c == 1))
            by (nonlinear_arith)
            requires
                other_c + tgt_c == 1,
        ;
        assert(tgt_c == 1 && exit_c >= 1 ==> 1 + exit_c * tgt_c >= 2)
            by (nonlinear_arith);
    }

    /// Sum of physical place counts across every active isolated continuation in a scope.
    pub open spec fn spec_sum_physical_places(cont_places: Seq<Seq<u16>>) -> nat
        decreases cont_places.len(),
    {
        if cont_places.len() == 0 {
            0
        } else {
            spec_sum_physical_places(cont_places.drop_last()) + cont_places.last().len()
        }
    }

    /// Sum of logical place counts (`places.len() - 1`, excluding each continuation's exit)
    /// across every active isolated continuation in a scope.
    pub open spec fn spec_sum_logical_places(cont_places: Seq<Seq<u16>>) -> nat
        decreases cont_places.len(),
    {
        if cont_places.len() == 0 {
            0
        } else {
            spec_sum_logical_places(cont_places.drop_last()) + (cont_places.last().len() - 1) as nat
        }
    }

    /// Prove that when every continuation `WorkflowNet` declares at least 2 places (distinct
    /// `entry` and `exit`), total physical places equals logical places plus continuation count,
    /// and the number of continuations is bounded by their total logical places.
    pub proof fn lemma_continuation_physical_vs_logical_places(cont_places: Seq<Seq<u16>>)
        requires
            forall|i: int| 0 <= i < cont_places.len() ==> (#[trigger] cont_places[i]).len() >= 2,
        ensures
            spec_sum_physical_places(cont_places)
                == spec_sum_logical_places(cont_places) + cont_places.len(),
            cont_places.len() <= spec_sum_logical_places(cont_places),
        decreases cont_places.len(),
    {
        if cont_places.len() > 0 {
            let prefix = cont_places.drop_last();
            assert forall|i: int| 0 <= i < prefix.len() implies (#[trigger] prefix[i]).len() >= 2 by {
                assert(prefix[i] == cont_places[i]);
            };
            assert(cont_places[cont_places.len() - 1] == cont_places.last());
            lemma_continuation_physical_vs_logical_places(prefix);
        }
    }

    /// Prove that scope-wide logical place and transition budgets (`<= 1024`) bound the actual
    /// reserved place and transition identifier slices so `allocate_fresh_place_ids` and
    /// `allocate_fresh_transition_ids` always satisfy their exact-cardinality postconditions.
    pub proof fn isolated_splice_fresh_ids_fit(
        active_places: Seq<u16>,
        cont_places: Seq<Seq<u16>>,
        existing_places_raw: Seq<u16>,
        child_places: nat,
        existing_transitions_raw: Seq<u16>,
        active_transitions: nat,
        cont_transitions: nat,
        child_transitions: nat,
    )
        requires
            forall|i: int| 0 <= i < cont_places.len() ==> (#[trigger] cont_places[i]).len() >= 2,
            active_places.len() + spec_sum_logical_places(cont_places) <= 1024,
            child_places <= 1024,
            existing_places_raw.len() <= active_places.len() + spec_sum_physical_places(cont_places),
            existing_transitions_raw.len() <= active_transitions + cont_transitions,
            active_transitions + cont_transitions + child_transitions <= 1024,
        ensures
            cont_places.len() <= 1024,
            existing_places_raw.len() + child_places <= 4096,
            spec_fresh_count_in_range(existing_places_raw, 1, 4096) >= child_places,
            existing_transitions_raw.len() + child_transitions <= 4096,
            spec_fresh_count_in_range(existing_transitions_raw, 1, 4096) >= child_transitions,
    {
        lemma_continuation_physical_vs_logical_places(cont_places);
        lemma_fresh_count_lower_bound(existing_places_raw, 1, 4096);
        lemma_fresh_count_lower_bound(existing_transitions_raw, 1, 4096);
    }

    /// Recursive weighted rewritten output-place count for one child transition under
    /// `child_exit -> target_outputs` substitution (`PROOF-CANDIDATE-018`).
    pub open spec fn spec_rewritten_output_count(
        child_outputs: Seq<u16>,
        child_exit: u16,
        exit_weight: nat,
    ) -> nat
        decreases child_outputs.len(),
    {
        if child_outputs.len() == 0 {
            0
        } else {
            let prefix = child_outputs.drop_last();
            let weight: nat = if child_outputs.last() == child_exit { exit_weight } else { 1 };
            spec_rewritten_output_count(prefix, child_exit, exit_weight) + weight
        }
    }

    /// Prove that `spec_substitute_child_outputs` produces a sequence whose exact length
    /// equals `spec_rewritten_output_count(child_outputs, child_exit, target_outputs.len())`.
    pub proof fn lemma_substitute_child_outputs_len_eq_rewritten_count(
        child_outputs: Seq<u16>,
        child_exit: u16,
        target_outputs: Seq<u16>,
        place_map: Map<u16, u16>,
    )
        ensures
            spec_substitute_child_outputs(child_outputs, child_exit, target_outputs, place_map)
                .len() == spec_rewritten_output_count(
                child_outputs,
                child_exit,
                target_outputs.len(),
            ),
        decreases child_outputs.len(),
    {
        if child_outputs.len() > 0 {
            lemma_substitute_child_outputs_len_eq_rewritten_count(
                child_outputs.drop_last(),
                child_exit,
                target_outputs,
                place_map,
            );
        }
    }

    /// Prove that injective remapping of transition outputs (`splice_isolated`) preserves
    /// exact length and therefore preserves `<= MAX_OUTPUT_PLACES`.
    pub proof fn lemma_remap_places_preserves_output_cap(
        child_outputs: Seq<u16>,
        place_map: Map<u16, u16>,
    )
        requires
            child_outputs.len() <= MAX_OUTPUT_PLACES,
        ensures
            spec_remap_places(child_outputs, place_map).len() == child_outputs.len(),
            spec_remap_places(child_outputs, place_map).len() <= MAX_OUTPUT_PLACES,
    {
    }

    /// Verified executable check that rewriting `child_outputs` with `exit_weight` per
    /// `child_exit` occurrence stays within [`MAX_OUTPUT_PLACES`] (`64`).
    ///
    /// Returns `Ok(count)` iff `spec_rewritten_output_count(...) <= MAX_OUTPUT_PLACES`,
    /// or `Err(saturated_total)` with `saturated_total > MAX_OUTPUT_PLACES` otherwise.
    pub(crate) fn check_rewritten_output_count(
        child_outputs: &[u16],
        child_exit: u16,
        exit_weight: usize,
    ) -> (out: Result<usize, usize>)
        ensures
            out matches Ok(count) ==> (
                count as nat
                    == spec_rewritten_output_count(child_outputs@, child_exit, exit_weight as nat)
                && count <= MAX_OUTPUT_PLACES
            ),
            out matches Err(overflow) ==> (
                overflow > MAX_OUTPUT_PLACES
                && spec_rewritten_output_count(child_outputs@, child_exit, exit_weight as nat)
                    > MAX_OUTPUT_PLACES
                && (spec_rewritten_output_count(child_outputs@, child_exit, exit_weight as nat)
                    <= usize::MAX as nat
                    ==> overflow as nat
                        == spec_rewritten_output_count(
                            child_outputs@,
                            child_exit,
                            exit_weight as nat,
                        ))
                && (spec_rewritten_output_count(child_outputs@, child_exit, exit_weight as nat)
                    > usize::MAX as nat
                    ==> overflow == usize::MAX)
            ),
    {
        let mut total: usize = 0;
        let mut idx: usize = 0;
        while idx < child_outputs.len()
            invariant
                idx <= child_outputs@.len(),
                ({
                    let expected = spec_rewritten_output_count(
                        child_outputs@.subrange(0, idx as int),
                        child_exit,
                        exit_weight as nat,
                    );
                    (expected <= usize::MAX as nat ==> total as nat == expected)
                        && (expected > usize::MAX as nat ==> total == usize::MAX)
                }),
            decreases child_outputs@.len() - idx,
        {
            let weight = if child_outputs[idx] == child_exit { exit_weight } else { 1 };
            let next_total = total.saturating_add(weight);
            proof {
                let sub_prev = child_outputs@.subrange(0, idx as int);
                let sub_next = child_outputs@.subrange(0, (idx + 1) as int);
                assert(sub_next.drop_last() =~= sub_prev);
                assert(sub_next.last() == child_outputs@[idx as int]);
                let prev_expected = spec_rewritten_output_count(
                    sub_prev,
                    child_exit,
                    exit_weight as nat,
                );
                let next_expected = spec_rewritten_output_count(
                    sub_next,
                    child_exit,
                    exit_weight as nat,
                );
                assert(next_expected == prev_expected + weight as nat);
            }
            total = next_total;
            idx += 1;
        }
        proof {
            assert(child_outputs@.subrange(0, child_outputs@.len() as int) =~= child_outputs@);
        }
        if total > MAX_OUTPUT_PLACES {
            Err(total)
        } else {
            Ok(total)
        }
    }

    /// Prove sibling isolation and `ConflictsResolved` preservation for `WorkflowNet::splice_isolated`
    /// (`BUG-003`):
    ///
    /// When parent `parent_arcs` remains unmodified and two sibling continuations `child1_arcs`
    /// and `child2_arcs` are remapped through injective fresh ID maps where `C1` is disjoint
    /// from `parent` and `C2` reserves `parent` + `C1`:
    /// 1. `parent_arcs`, `remapped_c1`, `remapped_c2`, and their union `parent + C1 + C2` all
    ///    satisfy `spec_arcs_conflict_resolved`.
    /// 2. `C1` and `C2` have pairwise disjoint places and transitions from `parent` and from
    ///    each other, so an unspliced sibling token flowing through `parent` never enters `C1`
    ///    or `C2`.
    /// 3. Firing any transition inside `C1` (with inputs/outputs strictly in `C1`'s fresh place
    ///    set) preserves every token count on every place belonging to `parent` or `C2`.
    pub proof fn splice_isolated_preserves_sibling_isolation(
        parent_arcs: Seq<RawInputArc>,
        child1_arcs: Seq<RawInputArc>,
        trans_map_1: Map<usize, usize>,
        place_map_1: Map<u16, u16>,
        child2_arcs: Seq<RawInputArc>,
        trans_map_2: Map<usize, usize>,
        place_map_2: Map<u16, u16>,
        m: Map<u16, nat>,
        c1_fire_in: Seq<u16>,
        c1_fire_out: Seq<u16>,
        other_place: u16,
    )
        requires
            spec_arcs_conflict_resolved(parent_arcs),
            spec_arcs_conflict_resolved(child1_arcs),
            spec_arcs_conflict_resolved(child2_arcs),
            // Child 1 maps are total, injective, and disjoint from parent.
            forall|k: int|
                0 <= k < child1_arcs.len() ==> (
                    trans_map_1.dom().contains((#[trigger] child1_arcs[k]).0)
                    && place_map_1.dom().contains(child1_arcs[k].1)
                ),
            forall|a: int, b: int|
                0 <= a < child1_arcs.len() && 0 <= b < child1_arcs.len()
                && place_map_1[(#[trigger] child1_arcs[a]).1]
                    == place_map_1[(#[trigger] child1_arcs[b]).1]
                ==> child1_arcs[a].1 == child1_arcs[b].1,
            forall|a: int, b: int|
                0 <= a < child1_arcs.len() && 0 <= b < child1_arcs.len()
                && trans_map_1[(#[trigger] child1_arcs[a]).0]
                    == trans_map_1[(#[trigger] child1_arcs[b]).0]
                ==> child1_arcs[a].0 == child1_arcs[b].0,
            forall|p_idx: int, c_idx: int|
                0 <= p_idx < parent_arcs.len() && 0 <= c_idx < child1_arcs.len()
                ==> (
                    place_map_1[(#[trigger] child1_arcs[c_idx]).1]
                        != (#[trigger] parent_arcs[p_idx]).1
                    && trans_map_1[child1_arcs[c_idx].0] != parent_arcs[p_idx].0
                ),
            // Child 2 maps are total, injective, and disjoint from both parent and remapped C1.
            forall|k: int|
                0 <= k < child2_arcs.len() ==> (
                    trans_map_2.dom().contains((#[trigger] child2_arcs[k]).0)
                    && place_map_2.dom().contains(child2_arcs[k].1)
                ),
            forall|a: int, b: int|
                0 <= a < child2_arcs.len() && 0 <= b < child2_arcs.len()
                && place_map_2[(#[trigger] child2_arcs[a]).1]
                    == place_map_2[(#[trigger] child2_arcs[b]).1]
                ==> child2_arcs[a].1 == child2_arcs[b].1,
            forall|a: int, b: int|
                0 <= a < child2_arcs.len() && 0 <= b < child2_arcs.len()
                && trans_map_2[(#[trigger] child2_arcs[a]).0]
                    == trans_map_2[(#[trigger] child2_arcs[b]).0]
                ==> child2_arcs[a].0 == child2_arcs[b].0,
            forall|p_idx: int, c_idx: int|
                0 <= p_idx < parent_arcs.len() && 0 <= c_idx < child2_arcs.len()
                ==> (
                    place_map_2[(#[trigger] child2_arcs[c_idx]).1]
                        != (#[trigger] parent_arcs[p_idx]).1
                    && trans_map_2[child2_arcs[c_idx].0] != parent_arcs[p_idx].0
                ),
            forall|c1_idx: int, c2_idx: int|
                0 <= c1_idx < child1_arcs.len() && 0 <= c2_idx < child2_arcs.len()
                ==> (
                    place_map_2[(#[trigger] child2_arcs[c2_idx]).1]
                        != place_map_1[(#[trigger] child1_arcs[c1_idx]).1]
                    && trans_map_2[child2_arcs[c2_idx].0] != trans_map_1[child1_arcs[c1_idx].0]
                ),
            // Firing inside C1 only reads/writes C1's own places, disjoint from `other_place`.
            spec_enabled(m, c1_fire_in),
            forall|i: int| 0 <= i < c1_fire_in.len() ==> (#[trigger] c1_fire_in[i]) != other_place,
            forall|i: int| 0 <= i < c1_fire_out.len() ==> (#[trigger] c1_fire_out[i]) != other_place,
        ensures
            ({
                let remapped_1 = Seq::new(
                    child1_arcs.len(),
                    |k: int| spec_remap_arc(child1_arcs[k], trans_map_1, place_map_1),
                );
                let remapped_2 = Seq::new(
                    child2_arcs.len(),
                    |k: int| spec_remap_arc(child2_arcs[k], trans_map_2, place_map_2),
                );
                let combined = parent_arcs + remapped_1 + remapped_2;
                spec_arcs_conflict_resolved(remapped_1)
                    && spec_arcs_conflict_resolved(remapped_2)
                    && spec_arcs_conflict_resolved(combined)
                    && (forall|i: int, j: int|
                        0 <= i < remapped_1.len() && 0 <= j < remapped_2.len()
                        ==> (
                            (#[trigger] remapped_1[i]).1 != (#[trigger] remapped_2[j]).1
                            && remapped_1[i].0 != remapped_2[j].0
                        ))
                    && spec_marking_count(spec_fire_marking(m, c1_fire_in, c1_fire_out), other_place)
                        == spec_marking_count(m, other_place)
            }),
    {
        splice_preserves_conflicts_resolved(parent_arcs, child1_arcs, trans_map_1, place_map_1);
        let remapped_1 = Seq::new(
            child1_arcs.len(),
            |k: int| spec_remap_arc(child1_arcs[k], trans_map_1, place_map_1),
        );
        let parent_plus_1 = parent_arcs + remapped_1;
        assert forall|e_idx: int, c_idx: int|
            0 <= e_idx < parent_plus_1.len() && 0 <= c_idx < child2_arcs.len()
            implies (
                place_map_2[(#[trigger] child2_arcs[c_idx]).1]
                    != (#[trigger] parent_plus_1[e_idx]).1
                && trans_map_2[child2_arcs[c_idx].0] != parent_plus_1[e_idx].0
            ) by {
            if e_idx < parent_arcs.len() {
                assert(parent_plus_1[e_idx] == parent_arcs[e_idx]);
            } else {
                let c1_idx = e_idx - parent_arcs.len();
                assert(parent_plus_1[e_idx] == remapped_1[c1_idx]);
            }
        };
        splice_preserves_conflicts_resolved(parent_plus_1, child2_arcs, trans_map_2, place_map_2);
        remap_preserves_conflicts_resolved(parent_arcs, child1_arcs, trans_map_1, place_map_1);
        remap_preserves_conflicts_resolved(parent_plus_1, child2_arcs, trans_map_2, place_map_2);

        fire_count_preservation(m, c1_fire_in, c1_fire_out, other_place);
        if spec_count_in_seq(c1_fire_in, other_place) > 0 {
            let idx = lemma_count_pos_implies_exists(c1_fire_in, other_place);
            assert(c1_fire_in[idx] == other_place);
        }
        if spec_count_in_seq(c1_fire_out, other_place) > 0 {
            let idx = lemma_count_pos_implies_exists(c1_fire_out, other_place);
            assert(c1_fire_out[idx] == other_place);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/proofs.rs"]
mod tests;
