//! Verus state-machine proofs for core `EventLog` laws.

#![cfg(verus_keep_ghost)]

use vstd::prelude::*;

verus! {
    /// Ghost representation of a bounded `(producer, seq)` identifier.
    pub ghost struct SpecEventId {
        pub producer: int,
        pub seq: int,
    }

    /// Ghost representation of one accepted fact in an `EventLog`.
    pub ghost struct SpecAccepted {
        pub id: SpecEventId,
        pub causes: Seq<SpecEventId>,
        pub depth: nat,
    }

    /// Ghost representation of an `EventLog` state.
    pub ghost struct SpecEventLog {
        pub accepted: Seq<SpecAccepted>,
        pub rejected: Set<SpecEventId>,
        pub max_events: nat,
        pub max_rejected: nat,
    }

    /// One valid transition step on `EventLog`.
    pub ghost enum SpecStep {
        Accept(SpecAccepted),
        Reject(SpecEventId),
    }
}

verin::verus! {

    /// Return `true` when `id` appears strictly before `bound` in `accepted`.
    pub open spec fn spec_appears_before(
        accepted: Seq<SpecAccepted>,
        bound: int,
        id: SpecEventId,
    ) -> bool {
        exists|j: int| 0 <= j < bound && (#[trigger] accepted[j]).id == id
    }

    /// Return `true` when `id` appears anywhere in `accepted`.
    pub open spec fn spec_contains_accepted(
        accepted: Seq<SpecAccepted>,
        id: SpecEventId,
    ) -> bool {
        spec_appears_before(accepted, accepted.len() as int, id)
    }

    /// Return `true` when every accepted fact has a unique identifier.
    pub open spec fn spec_unique_accepted_ids(accepted: Seq<SpecAccepted>) -> bool {
        forall|i: int, j: int|
            0 <= i < accepted.len() && 0 <= j < accepted.len() && i != j ==>
                (#[trigger] accepted[i]).id != (#[trigger] accepted[j]).id
    }

    /// Return `true` when accepted and rejected identifier sets are disjoint.
    pub open spec fn spec_accepted_rejected_disjoint(log: SpecEventLog) -> bool {
        forall|i: int|
            0 <= i < log.accepted.len() ==>
                !log.rejected.contains((#[trigger] log.accepted[i]).id)
    }

    /// Return `true` when every declared cause appears strictly earlier.
    pub open spec fn spec_causally_closed(accepted: Seq<SpecAccepted>) -> bool {
        forall|i: int, k: int|
            0 <= i < accepted.len() && 0 <= k < (#[trigger] accepted[i]).causes.len() ==>
                spec_appears_before(accepted, i, #[trigger] accepted[i].causes[k])
    }

    /// Return `true` when accepted fact `i` carries its exact causal depth.
    pub open spec fn spec_valid_depth_at(accepted: Seq<SpecAccepted>, i: int) -> bool {
        if accepted[i].causes.len() == 0 {
            accepted[i].depth == 0
        } else {
            (forall|k: int, j: int|
                0 <= k < accepted[i].causes.len()
                && 0 <= j < i
                && (#[trigger] accepted[j]).id == (#[trigger] accepted[i].causes[k]) ==>
                    accepted[j].depth < accepted[i].depth)
            && (exists|k: int, j: int|
                0 <= k < accepted[i].causes.len()
                && 0 <= j < i
                && (#[trigger] accepted[j]).id == (#[trigger] accepted[i].causes[k])
                && accepted[i].depth == accepted[j].depth + 1)
        }
    }

    /// Return `true` when every accepted fact carries its exact causal depth.
    pub open spec fn spec_depths_exact(accepted: Seq<SpecAccepted>) -> bool {
        forall|i: int|
            0 <= i < accepted.len() ==> #[trigger] spec_valid_depth_at(accepted, i)
    }

    /// Return `true` when `anc` is `accepted[idx]` or a transitive ancestor of it.
    pub open spec fn spec_in_causal_cone(
        accepted: Seq<SpecAccepted>,
        anc: SpecEventId,
        idx: int,
    ) -> bool
        decreases idx,
    {
        0 <= idx < accepted.len()
        && (
            accepted[idx].id == anc
            || exists|k: int, j: int|
                0 <= k < accepted[idx].causes.len()
                && 0 <= j < idx
                && (#[trigger] accepted[j]).id == (#[trigger] accepted[idx].causes[k])
                && spec_in_causal_cone(accepted, anc, j)
        )
    }

    /// Return `true` when every same-producer ancestor has strictly smaller sequence.
    pub open spec fn spec_same_producer_monotonic(accepted: Seq<SpecAccepted>) -> bool {
        forall|i: int, k: int, j: int, anc: SpecEventId|
            0 <= i < accepted.len()
            && 0 <= k < accepted[i].causes.len()
            && 0 <= j < i
            && (#[trigger] accepted[j]).id == (#[trigger] accepted[i].causes[k])
            && #[trigger] spec_in_causal_cone(accepted, anc, j)
            && anc.producer == accepted[i].id.producer ==>
                anc.seq < accepted[i].id.seq
    }

    /// Return `true` when accepted and rejected cardinalities stay within configured bounds.
    pub open spec fn spec_bounded_capacities(log: SpecEventLog) -> bool {
        log.accepted.len() <= log.max_events
        && log.rejected.len() <= log.max_rejected
    }

    /// Combined well-formedness invariant for an `EventLog`.
    pub open spec fn spec_log_wf(log: SpecEventLog) -> bool {
        spec_unique_accepted_ids(log.accepted)
        && spec_accepted_rejected_disjoint(log)
        && spec_causally_closed(log.accepted)
        && spec_depths_exact(log.accepted)
        && spec_same_producer_monotonic(log.accepted)
        && spec_bounded_capacities(log)
    }

    /// Empty `EventLog` state with explicit accepted and rejected capacity bounds.
    pub open spec fn spec_empty_log(max_events: nat, max_rejected: nat) -> SpecEventLog {
        SpecEventLog {
            accepted: Seq::empty(),
            rejected: Set::empty(),
            max_events,
            max_rejected,
        }
    }

    /// Precondition authorizing admission of `item` into `log`.
    pub open spec fn spec_can_accept(log: SpecEventLog, item: SpecAccepted) -> bool {
        log.accepted.len() < log.max_events
        && !spec_contains_accepted(log.accepted, item.id)
        && !log.rejected.contains(item.id)
        && (forall|k: int|
            0 <= k < item.causes.len() ==>
                spec_contains_accepted(log.accepted, #[trigger] item.causes[k]))
        && (if item.causes.len() == 0 {
            item.depth == 0
        } else {
            (forall|k: int, j: int|
                0 <= k < item.causes.len()
                && 0 <= j < log.accepted.len()
                && (#[trigger] log.accepted[j]).id == (#[trigger] item.causes[k]) ==>
                    log.accepted[j].depth < item.depth)
            && (exists|k: int, j: int|
                0 <= k < item.causes.len()
                && 0 <= j < log.accepted.len()
                && (#[trigger] log.accepted[j]).id == (#[trigger] item.causes[k])
                && item.depth == log.accepted[j].depth + 1)
        })
        && (forall|k: int, j: int, anc: SpecEventId|
            0 <= k < item.causes.len()
            && 0 <= j < log.accepted.len()
            && (#[trigger] log.accepted[j]).id == (#[trigger] item.causes[k])
            && #[trigger] spec_in_causal_cone(log.accepted, anc, j)
            && anc.producer == item.id.producer ==>
                anc.seq < item.id.seq)
    }

    /// State transition appending an admitted fact.
    pub open spec fn spec_accept(log: SpecEventLog, item: SpecAccepted) -> SpecEventLog {
        SpecEventLog {
            accepted: log.accepted.push(item),
            rejected: log.rejected,
            max_events: log.max_events,
            max_rejected: log.max_rejected,
        }
    }

    /// State transition permanently consuming a rejected identifier.
    pub open spec fn spec_reject(log: SpecEventLog, id: SpecEventId) -> SpecEventLog {
        SpecEventLog {
            accepted: log.accepted,
            rejected: log.rejected.insert(id),
            max_events: log.max_events,
            max_rejected: log.max_rejected,
        }
    }

    /// Return `true` when `id` may be recorded in `log.rejected` without exceeding capacity.
    pub open spec fn spec_can_reject(log: SpecEventLog, id: SpecEventId) -> bool {
        !spec_contains_accepted(log.accepted, id)
        && (log.rejected.contains(id) || log.rejected.len() < log.max_rejected)
    }

    /// Return `true` when `step` is permitted from `log`.
    pub open spec fn spec_step_allowed(log: SpecEventLog, step: SpecStep) -> bool {
        match step {
            SpecStep::Accept(item) => spec_can_accept(log, item),
            SpecStep::Reject(id) => spec_can_reject(log, id),
        }
    }

    /// Apply one transition step to `log`.
    pub open spec fn spec_apply_step(log: SpecEventLog, step: SpecStep) -> SpecEventLog {
        match step {
            SpecStep::Accept(item) => spec_accept(log, item),
            SpecStep::Reject(id) => spec_reject(log, id),
        }
    }

    /// Lemma: appending a fact preserves causal cones of all earlier indices.
    proof fn lemma_causal_cone_stable_on_push(
        accepted: Seq<SpecAccepted>,
        item: SpecAccepted,
        anc: SpecEventId,
        idx: int,
    )
        requires
            0 <= idx < accepted.len(),
        ensures
            spec_in_causal_cone(accepted.push(item), anc, idx)
                == spec_in_causal_cone(accepted, anc, idx),
        decreases idx,
    {
        let next = accepted.push(item);
        assert(next[idx] == accepted[idx]);
        if next[idx].id != anc {
            if spec_in_causal_cone(next, anc, idx) {
                let (k, j) = choose|k: int, j: int|
                    0 <= k < next[idx].causes.len()
                    && 0 <= j < idx
                    && (#[trigger] next[j]).id == (#[trigger] next[idx].causes[k])
                    && spec_in_causal_cone(next, anc, j);
                assert(next[j] == accepted[j]);
                assert(next[idx].causes[k] == accepted[idx].causes[k]);
                lemma_causal_cone_stable_on_push(accepted, item, anc, j);
                assert(spec_in_causal_cone(accepted, anc, idx));
            }
            if spec_in_causal_cone(accepted, anc, idx) {
                let (k, j) = choose|k: int, j: int|
                    0 <= k < accepted[idx].causes.len()
                    && 0 <= j < idx
                    && (#[trigger] accepted[j]).id == (#[trigger] accepted[idx].causes[k])
                    && spec_in_causal_cone(accepted, anc, j);
                assert(next[j] == accepted[j]);
                assert(next[idx].causes[k] == accepted[idx].causes[k]);
                lemma_causal_cone_stable_on_push(accepted, item, anc, j);
                assert(spec_in_causal_cone(next, anc, idx));
            }
        }
    }

    /// Law: an empty `EventLog` satisfies all invariants for any capacity bounds.
    pub proof fn lemma_empty_log_wf(max_events: nat, max_rejected: nat)
        ensures
            spec_log_wf(spec_empty_log(max_events, max_rejected)),
    {
        assert(Set::<SpecEventId>::empty().len() == 0);
    }

    /// Law: accepted and rejected identifier sets are strictly disjoint.
    pub proof fn accepted_rejected_disjoint(log: SpecEventLog, id: SpecEventId)
        requires
            spec_log_wf(log),
            spec_contains_accepted(log.accepted, id),
        ensures
            !log.rejected.contains(id),
    {
        let i = choose|j: int| 0 <= j < log.accepted.len() && (#[trigger] log.accepted[j]).id == id;
        assert(!log.rejected.contains(log.accepted[i].id));
    }

    /// Law: admitting a valid fact preserves every `EventLog` invariant.
    pub proof fn lemma_accept_preserves_wf(log: SpecEventLog, item: SpecAccepted)
        requires
            spec_log_wf(log),
            spec_can_accept(log, item),
        ensures
            spec_log_wf(spec_accept(log, item)),
    {
        let next = spec_accept(log, item);
        let n = log.accepted.len() as int;

        assert(spec_unique_accepted_ids(next.accepted)) by {
            assert forall|i: int, j: int|
                0 <= i < next.accepted.len() && 0 <= j < next.accepted.len() && i != j
            implies (#[trigger] next.accepted[i]).id != (#[trigger] next.accepted[j]).id
            by {
                if i < n && j < n {
                    assert(next.accepted[i] == log.accepted[i]);
                    assert(next.accepted[j] == log.accepted[j]);
                } else if i == n {
                    assert(next.accepted[i].id == item.id);
                    assert(next.accepted[j] == log.accepted[j]);
                    if log.accepted[j].id == item.id {
                        assert(spec_appears_before(log.accepted, n, item.id));
                    }
                } else {
                    assert(j == n);
                    assert(next.accepted[j].id == item.id);
                    assert(next.accepted[i] == log.accepted[i]);
                    if log.accepted[i].id == item.id {
                        assert(spec_appears_before(log.accepted, n, item.id));
                    }
                }
            };
        };

        assert(spec_accepted_rejected_disjoint(next)) by {
            assert forall|i: int| 0 <= i < next.accepted.len()
            implies !next.rejected.contains((#[trigger] next.accepted[i]).id)
            by {
                if i < n {
                    assert(next.accepted[i] == log.accepted[i]);
                } else {
                    assert(next.accepted[i].id == item.id);
                }
            };
        };

        assert(spec_causally_closed(next.accepted)) by {
            assert forall|i: int, k: int|
                0 <= i < next.accepted.len() && 0 <= k < (#[trigger] next.accepted[i]).causes.len()
            implies spec_appears_before(next.accepted, i, #[trigger] next.accepted[i].causes[k])
            by {
                if i < n {
                    assert(next.accepted[i] == log.accepted[i]);
                    assert(spec_appears_before(log.accepted, i, log.accepted[i].causes[k]));
                    let j = choose|j: int|
                        0 <= j < i && (#[trigger] log.accepted[j]).id == log.accepted[i].causes[k];
                    assert(next.accepted[j] == log.accepted[j]);
                } else {
                    assert(i == n);
                    assert(next.accepted[i] == item);
                    assert(spec_contains_accepted(log.accepted, item.causes[k]));
                    let j = choose|j: int|
                        0 <= j < n && (#[trigger] log.accepted[j]).id == item.causes[k];
                    assert(next.accepted[j] == log.accepted[j]);
                }
            };
        };

        assert(spec_depths_exact(next.accepted)) by {
            assert forall|i: int| 0 <= i < next.accepted.len()
            implies #[trigger] spec_valid_depth_at(next.accepted, i)
            by {
                if i < n {
                    assert(spec_valid_depth_at(log.accepted, i));
                    assert(next.accepted[i] == log.accepted[i]);
                    if next.accepted[i].causes.len() > 0 {
                        assert forall|k: int, j: int|
                            0 <= k < next.accepted[i].causes.len()
                            && 0 <= j < i
                            && (#[trigger] next.accepted[j]).id == (#[trigger] next.accepted[i].causes[k])
                        implies next.accepted[j].depth < next.accepted[i].depth
                        by {
                            assert(next.accepted[j] == log.accepted[j]);
                        };
                        let (k_w, j_w) = choose|k: int, j: int|
                            0 <= k < log.accepted[i].causes.len()
                            && 0 <= j < i
                            && (#[trigger] log.accepted[j]).id == (#[trigger] log.accepted[i].causes[k])
                            && log.accepted[i].depth == log.accepted[j].depth + 1;
                        assert(next.accepted[j_w] == log.accepted[j_w]);
                        assert(next.accepted[i].causes[k_w] == log.accepted[i].causes[k_w]);
                    }
                } else {
                    assert(i == n);
                    assert(next.accepted[i] == item);
                    if item.causes.len() > 0 {
                        assert forall|k: int, j: int|
                            0 <= k < item.causes.len()
                            && 0 <= j < n
                            && (#[trigger] next.accepted[j]).id == (#[trigger] next.accepted[i].causes[k])
                        implies next.accepted[j].depth < item.depth
                        by {
                            assert(next.accepted[j] == log.accepted[j]);
                        };
                        let (k_w, j_w) = choose|k: int, j: int|
                            0 <= k < item.causes.len()
                            && 0 <= j < n
                            && (#[trigger] log.accepted[j]).id == (#[trigger] item.causes[k])
                            && item.depth == log.accepted[j].depth + 1;
                        assert(next.accepted[j_w] == log.accepted[j_w]);
                        assert(next.accepted[i].causes[k_w] == item.causes[k_w]);
                    }
                }
            };
        };

        assert(spec_same_producer_monotonic(next.accepted)) by {
            assert forall|i: int, k: int, j: int, anc: SpecEventId|
                0 <= i < next.accepted.len()
                && 0 <= k < next.accepted[i].causes.len()
                && 0 <= j < i
                && (#[trigger] next.accepted[j]).id == (#[trigger] next.accepted[i].causes[k])
                && #[trigger] spec_in_causal_cone(next.accepted, anc, j)
                && anc.producer == next.accepted[i].id.producer
            implies anc.seq < next.accepted[i].id.seq
            by {
                assert(next.accepted[j] == log.accepted[j]);
                lemma_causal_cone_stable_on_push(log.accepted, item, anc, j);
                if i < n {
                    assert(next.accepted[i] == log.accepted[i]);
                } else {
                    assert(i == n);
                    assert(next.accepted[i] == item);
                }
            };
        };
    }

    /// Law: rejecting a non-accepted identifier within rejected capacity preserves
    /// well-formedness, leaves accepted facts unchanged, and permanently records the identifier.
    pub proof fn lemma_reject_preserves_wf(log: SpecEventLog, id: SpecEventId)
        requires
            spec_log_wf(log),
            spec_can_reject(log, id),
        ensures
            spec_log_wf(spec_reject(log, id)),
            spec_reject(log, id).accepted == log.accepted,
            spec_reject(log, id).rejected.contains(id),
            spec_reject(log, id).rejected.len() <= log.max_rejected,
    {
        let next = spec_reject(log, id);
        if log.rejected.contains(id) {
            assert(next.rejected =~= log.rejected);
            assert(next.rejected.len() == log.rejected.len());
        } else {
            vstd::set::lemma_set_insert_len(log.rejected, id);
            assert(next.rejected.len() == log.rejected.len() + 1);
        }
        assert(spec_accepted_rejected_disjoint(next)) by {
            assert forall|i: int| 0 <= i < next.accepted.len()
            implies !next.rejected.contains((#[trigger] next.accepted[i]).id)
            by {
                if next.accepted[i].id == id {
                    assert(spec_appears_before(log.accepted, log.accepted.len() as int, id));
                }
            };
        };
    }

    /// Law: once `rejected` reaches `max_rejected`, recording any fresh rejected
    /// identifier is forbidden.
    pub proof fn lemma_reject_at_capacity_forbidden(log: SpecEventLog, id: SpecEventId)
        requires
            spec_log_wf(log),
            log.rejected.len() >= log.max_rejected,
            !log.rejected.contains(id),
        ensures
            !spec_step_allowed(log, SpecStep::Reject(id)),
    {
    }

    /// Law: once an identifier is rejected, no valid transition can ever remove
    /// it from `rejected` or admit it into `accepted`.
    pub proof fn rejected_id_never_reusable(
        log: SpecEventLog,
        id: SpecEventId,
        step: SpecStep,
    )
        requires
            spec_log_wf(log),
            log.rejected.contains(id),
            spec_step_allowed(log, step),
        ensures
            spec_log_wf(spec_apply_step(log, step)),
            spec_apply_step(log, step).rejected.contains(id),
            !spec_contains_accepted(spec_apply_step(log, step).accepted, id),
    {
        let next = spec_apply_step(log, step);
        match step {
            SpecStep::Accept(item) => {
                lemma_accept_preserves_wf(log, item);
                assert(next.rejected.contains(id));
                if spec_contains_accepted(next.accepted, id) {
                    accepted_rejected_disjoint(next, id);
                }
            }
            SpecStep::Reject(other) => {
                lemma_reject_preserves_wf(log, other);
                assert(next.rejected.contains(id));
                if spec_contains_accepted(next.accepted, id) {
                    accepted_rejected_disjoint(next, id);
                }
            }
        }
    }

    /// Law: every accepted fact has depth strictly greater than each of its
    /// direct causes, and each cause appears strictly earlier in the log.
    pub proof fn depth_strictly_greater_than_causes(
        log: SpecEventLog,
        i: int,
        k: int,
        j: int,
    )
        requires
            spec_log_wf(log),
            0 <= i < log.accepted.len(),
            0 <= k < log.accepted[i].causes.len(),
            0 <= j < log.accepted.len(),
            log.accepted[j].id == log.accepted[i].causes[k],
        ensures
            j < i,
            log.accepted[j].depth < log.accepted[i].depth,
    {
        assert(spec_appears_before(log.accepted, i, log.accepted[i].causes[k]));
        let w = choose|w: int|
            0 <= w < i && (#[trigger] log.accepted[w]).id == log.accepted[i].causes[k];
        if w != j {
            assert(log.accepted[w].id != log.accepted[j].id);
        }
        assert(j == w);
        assert(spec_valid_depth_at(log.accepted, i));
    }

    /// Law: appending a new accepted fact never changes the identifier or
    /// causal depth of any earlier accepted fact.
    pub proof fn depth_stable_on_append(
        log: SpecEventLog,
        item: SpecAccepted,
        i: int,
    )
        requires
            spec_log_wf(log),
            spec_can_accept(log, item),
            0 <= i < log.accepted.len(),
        ensures
            spec_accept(log, item).accepted[i].id == log.accepted[i].id,
            spec_accept(log, item).accepted[i].depth == log.accepted[i].depth,
    {
        lemma_accept_preserves_wf(log, item);
        assert(spec_accept(log, item).accepted[i] == log.accepted[i]);
    }

    /// Return `true` when two accepted histories contain the same `(id, causes)`
    /// causal history (possibly in different valid causal linearizations).
    pub open spec fn spec_same_causal_dag(
        a: Seq<SpecAccepted>,
        b: Seq<SpecAccepted>,
    ) -> bool {
        (forall|i: int| 0 <= i < a.len() ==>
            exists|j: int| 0 <= j < b.len()
                && (#[trigger] b[j]).id == (#[trigger] a[i]).id
                && b[j].causes == a[i].causes)
        && (forall|j: int| 0 <= j < b.len() ==>
            exists|i: int| 0 <= i < a.len()
                && (#[trigger] a[i]).id == (#[trigger] b[j]).id
                && a[i].causes == b[j].causes)
    }

    /// Helper lemma proving view-independent `causal_depth` directly from
    /// uniqueness, causal closure, exact depths, and causal-history equivalence.
    proof fn lemma_depth_view_independent_seq(
        a: Seq<SpecAccepted>,
        b: Seq<SpecAccepted>,
        i: int,
        j: int,
    )
        requires
            spec_unique_accepted_ids(a),
            spec_unique_accepted_ids(b),
            spec_causally_closed(a),
            spec_causally_closed(b),
            spec_depths_exact(a),
            spec_depths_exact(b),
            spec_same_causal_dag(a, b),
            0 <= i < a.len(),
            0 <= j < b.len(),
            a[i].id == b[j].id,
        ensures
            a[i].depth == b[j].depth,
        decreases i,
    {
        let j_match = choose|jm: int|
            0 <= jm < b.len()
            && (#[trigger] b[jm]).id == a[i].id
            && b[jm].causes == a[i].causes;
        if j_match != j {
            assert(b[j_match].id != b[j].id);
        }
        assert(j_match == j);
        assert(a[i].causes == b[j].causes);
        assert(spec_valid_depth_at(a, i));
        assert(spec_valid_depth_at(b, j));

        if a[i].causes.len() == 0 {
            assert(a[i].depth == 0);
            assert(b[j].depth == 0);
        } else {
            let (k_a, i_a) = choose|k: int, ia: int|
                0 <= k < a[i].causes.len()
                && 0 <= ia < i
                && (#[trigger] a[ia]).id == (#[trigger] a[i].causes[k])
                && a[i].depth == a[ia].depth + 1;
            assert(b[j].causes[k_a] == a[i].causes[k_a]);
            assert(spec_appears_before(b, j, b[j].causes[k_a]));
            let j_a = choose|ja: int|
                0 <= ja < j && (#[trigger] b[ja]).id == b[j].causes[k_a];
            lemma_depth_view_independent_seq(a, b, i_a, j_a);
            assert(b[j_a].depth < b[j].depth);
            assert(a[i].depth <= b[j].depth);

            let (k_b, j_b) = choose|k: int, jb: int|
                0 <= k < b[j].causes.len()
                && 0 <= jb < j
                && (#[trigger] b[jb]).id == (#[trigger] b[j].causes[k])
                && b[j].depth == b[jb].depth + 1;
            assert(a[i].causes[k_b] == b[j].causes[k_b]);
            assert(spec_appears_before(a, i, a[i].causes[k_b]));
            let i_b = choose|ib: int|
                0 <= ib < i && (#[trigger] a[ib]).id == a[i].causes[k_b];
            lemma_depth_view_independent_seq(a, b, i_b, j_b);
            assert(a[i_b].depth < a[i].depth);
            assert(b[j].depth <= a[i].depth);
        }
    }

    /// Law: `causal_depth` is view-independent across all valid causal
    /// linearizations of the same causal history.
    pub proof fn depth_view_independent(
        log_a: SpecEventLog,
        log_b: SpecEventLog,
        i: int,
        j: int,
    )
        requires
            spec_log_wf(log_a),
            spec_log_wf(log_b),
            spec_same_causal_dag(log_a.accepted, log_b.accepted),
            0 <= i < log_a.accepted.len(),
            0 <= j < log_b.accepted.len(),
            log_a.accepted[i].id == log_b.accepted[j].id,
        ensures
            log_a.accepted[i].depth == log_b.accepted[j].depth,
    {
        lemma_depth_view_independent_seq(log_a.accepted, log_b.accepted, i, j);
    }

    /// Law: every accepted fact at index `i` in a well-formed `EventLog` has
    /// `depth <= i`. Consequently, whenever `accepted.len() < 65_536`, every
    /// existing cause has `depth < 65_535` (`CausalDepth::MAX`) and the next
    /// admitted fact's depth never overflows `CausalDepth`.
    pub proof fn lemma_depth_bounded_by_index(accepted: Seq<SpecAccepted>, i: int)
        requires
            spec_depths_exact(accepted),
            0 <= i < accepted.len(),
        ensures
            accepted[i].depth <= i as nat,
        decreases i,
    {
        assert(spec_valid_depth_at(accepted, i));
        if accepted[i].causes.len() == 0 {
            assert(accepted[i].depth == 0);
        } else {
            let (k, j) = choose|k: int, j: int|
                0 <= k < accepted[i].causes.len()
                && 0 <= j < i
                && (#[trigger] accepted[j]).id == (#[trigger] accepted[i].causes[k])
                && accepted[i].depth == accepted[j].depth + 1;
            lemma_depth_bounded_by_index(accepted, j);
            assert(accepted[j].depth <= j as nat);
            assert(j < i);
            assert(accepted[i].depth <= i as nat);
        }
    }

    /// Return `true` when `clock` holds, for every producer `p` present in `idx`'s
    /// causal cone, the highest-sequence ancestor from `p` in that cone, and maps
    /// absent producers to `None`.
    pub open spec fn spec_clock_matches_causal_cone(
        accepted: Seq<SpecAccepted>,
        idx: int,
        clock: Map<int, SpecEventId>,
    ) -> bool {
        0 <= idx < accepted.len()
        && (forall|p: int|
            #[trigger] clock.dom().contains(p) ==> (
                clock[p].producer == p
                && spec_in_causal_cone(accepted, clock[p], idx)
            ))
        && (forall|anc: SpecEventId|
            #[trigger] spec_in_causal_cone(accepted, anc, idx) ==> (
                clock.dom().contains(anc.producer)
                && anc.seq <= clock[anc.producer].seq
            ))
    }

    /// Law: checking same-producer monotonicity against direct causes' exact causal
    /// clocks is equivalent to checking every transitive ancestor in their causal cones.
    pub proof fn lemma_clock_monotonic_iff_cone_monotonic(
        accepted: Seq<SpecAccepted>,
        cause_idx: int,
        clock: Map<int, SpecEventId>,
        proposed: SpecEventId,
    )
        requires
            spec_clock_matches_causal_cone(accepted, cause_idx, clock),
        ensures
            (!clock.dom().contains(proposed.producer)
                || clock[proposed.producer].seq < proposed.seq)
            <==> (forall|anc: SpecEventId|
                #[trigger] spec_in_causal_cone(accepted, anc, cause_idx)
                    && anc.producer == proposed.producer
                    ==> anc.seq < proposed.seq),
    {
        if !clock.dom().contains(proposed.producer) || clock[proposed.producer].seq < proposed.seq {
            assert forall|anc: SpecEventId|
                #[trigger] spec_in_causal_cone(accepted, anc, cause_idx)
                    && anc.producer == proposed.producer
                implies anc.seq < proposed.seq by {
                assert(clock.dom().contains(anc.producer));
                assert(anc.seq <= clock[anc.producer].seq);
            };
        }
        if forall|anc: SpecEventId|
            #[trigger] spec_in_causal_cone(accepted, anc, cause_idx)
                && anc.producer == proposed.producer
            ==> anc.seq < proposed.seq
        {
            if clock.dom().contains(proposed.producer) {
                let best = clock[proposed.producer];
                assert(spec_in_causal_cone(accepted, best, cause_idx));
                assert(best.producer == proposed.producer);
                assert(best.seq < proposed.seq);
            }
        }
    }

    /// Law (`PROOF-CANDIDATE-017`): when each direct cause `j` has an exact causal clock
    /// `clocks[j]`, any merged clock `merged` satisfying the postconditions of
    /// `merge_causal_clock` (mapping `item.id.producer` to `item.id` and every other
    /// producer to the maximum-sequence entry across direct causes) holds, per producer,
    /// the exact highest-sequence ancestor in the newly accepted event's causal cone.
    pub proof fn lemma_merged_clock_matches_causal_cone(
        log: SpecEventLog,
        clocks: Seq<Map<int, SpecEventId>>,
        item: SpecAccepted,
        merged: Map<int, SpecEventId>,
    )
        requires
            spec_log_wf(log),
            spec_can_accept(log, item),
            clocks.len() == log.accepted.len(),
            forall|j: int|
                0 <= j < log.accepted.len()
                    ==> #[trigger] spec_clock_matches_causal_cone(log.accepted, j, clocks[j]),
            merged.dom().contains(item.id.producer),
            merged[item.id.producer] == item.id,
            forall|p: int|
                p != item.id.producer ==> (
                    #[trigger] merged.dom().contains(p) <==> exists|k: int, j: int|
                        0 <= k < item.causes.len()
                        && 0 <= j < log.accepted.len()
                        && (#[trigger] log.accepted[j]).id == (#[trigger] item.causes[k])
                        && clocks[j].dom().contains(p)
                ),
            forall|p: int|
                p != item.id.producer && #[trigger] merged.dom().contains(p) ==> (
                    merged[p].producer == p
                    && (exists|k: int, j: int|
                        0 <= k < item.causes.len()
                        && 0 <= j < log.accepted.len()
                        && (#[trigger] log.accepted[j]).id == (#[trigger] item.causes[k])
                        && clocks[j].dom().contains(p)
                        && clocks[j][p] == merged[p])
                    && (forall|k: int, j: int|
                        0 <= k < item.causes.len()
                        && 0 <= j < log.accepted.len()
                        && (#[trigger] log.accepted[j]).id == (#[trigger] item.causes[k])
                        && clocks[j].dom().contains(p)
                        ==> clocks[j][p].seq <= merged[p].seq)
                ),
        ensures
            spec_clock_matches_causal_cone(
                spec_accept(log, item).accepted,
                log.accepted.len() as int,
                merged,
            ),
    {
        let next = spec_accept(log, item).accepted;
        let n = log.accepted.len() as int;
        assert(next[n] == item);

        assert forall|p: int| #[trigger] merged.dom().contains(p) implies (
            merged[p].producer == p && spec_in_causal_cone(next, merged[p], n)
        ) by {
            if p == item.id.producer {
                assert(merged[p] == item.id);
                assert(next[n].id == item.id);
                assert(spec_in_causal_cone(next, item.id, n));
            } else {
                let (k, j) = choose|k: int, j: int|
                    0 <= k < item.causes.len()
                    && 0 <= j < log.accepted.len()
                    && (#[trigger] log.accepted[j]).id == (#[trigger] item.causes[k])
                    && clocks[j].dom().contains(p)
                    && clocks[j][p] == merged[p];
                assert(spec_clock_matches_causal_cone(log.accepted, j, clocks[j]));
                assert(spec_in_causal_cone(log.accepted, merged[p], j));
                lemma_causal_cone_stable_on_push(log.accepted, item, merged[p], j);
                assert(next[j] == log.accepted[j]);
                assert(next[n].causes[k] == item.causes[k]);
                assert(spec_in_causal_cone(next, merged[p], n));
            }
        };

        assert forall|anc: SpecEventId|
            #[trigger] spec_in_causal_cone(next, anc, n)
            implies (merged.dom().contains(anc.producer) && anc.seq <= merged[anc.producer].seq) by {
            if anc == item.id {
                assert(merged.dom().contains(anc.producer));
                assert(merged[anc.producer] == item.id);
            } else {
                let (k, j) = choose|k: int, j: int|
                    0 <= k < next[n].causes.len()
                    && 0 <= j < n
                    && (#[trigger] next[j]).id == (#[trigger] next[n].causes[k])
                    && spec_in_causal_cone(next, anc, j);
                assert(next[j] == log.accepted[j]);
                assert(next[n].causes[k] == item.causes[k]);
                lemma_causal_cone_stable_on_push(log.accepted, item, anc, j);
                assert(spec_clock_matches_causal_cone(log.accepted, j, clocks[j]));
                assert(clocks[j].dom().contains(anc.producer));
                assert(anc.seq <= clocks[j][anc.producer].seq);
                if anc.producer == item.id.producer {
                    assert(anc.seq < item.id.seq);
                    assert(merged[anc.producer] == item.id);
                } else {
                    assert(merged.dom().contains(anc.producer));
                    assert(clocks[j][anc.producer].seq <= merged[anc.producer].seq);
                }
            }
        };
    }
}
