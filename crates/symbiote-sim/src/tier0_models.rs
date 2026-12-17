//! Tier 0 direct model conformance (`PetriNet`/`WorkflowNet`, `EventLog`,
//! `Context`/`ContextStore`, `Scheduler`) and precondition-aware kernel
//! targeted refusal fuzzing tracks.

use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::{composite_step, fan_out_join, guarded_branch, sequence};
use symbiote_context::{
    Context, ContextError, ContextId, ContextStore, ContextStoreError, MAX_CONTEXT_ITEMS,
    common_prefix_len,
};
use symbiote_event_log::{
    Accepted, CausalRecord, EventCapacity, EventId, EventLog, Proposal, Refusal,
};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, ExecutionView, Fact, JobId, JobPhase, ReadyTransition,
    RetrySafetyEvidence, RetryWitnessId, ScopeInstanceId, SessionId,
};
use symbiote_petri::{
    ColoredToken, FireError, GuardTag, InputPort, MAX_COMPOSITE_DEPTH, MAX_OUTPUT_PLACES, Marking,
    PetriNet, PetriNetError, PlaceId, Transition, TransitionError, TransitionId, WorkflowNet,
    WorkflowNetError,
};
use symbiote_runtime::EventLogSnapshot;
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, Ranker, SchedulerPolicy, SelectedBatch,
    SelectedBatchError, SessionDisposition, UnmatchedTokenBatch, plan_submissions,
    rank_created_jobs,
};

use crate::oracle::{
    StateFingerprint, check_ranked_prefix, check_step_invariants_with_contexts,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{all_true, finish_oracle, record_check};

type ModelTok = ColoredToken<u32, u16, GuardTag>;

/// Verification counters returned by [`run_tier0_petri_model`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PetriModelReport {
    /// Seed driving the Tier 0 Petri conformance run.
    pub seed: SimSeed,
    /// Boundary and invalid-construction checks verified fail-closed.
    pub boundary_rejections: usize,
    /// Non-FIFO firing steps verified against the reference multiset marking.
    pub fire_steps_verified: usize,
    /// Dynamic splice rewrites verified for place/transition growth and preservation.
    pub splices_verified: usize,
}

/// Verification counters returned by [`run_tier0_event_log_model`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventLogModelReport {
    /// Seed driving the Tier 0 `EventLog` conformance run.
    pub seed: SimSeed,
    /// Total proposals checked against the independent causal reference model.
    pub proposals_checked: usize,
    /// Proposals accepted by both product and reference model.
    pub accepted_count: usize,
    /// Proposals refused by both product and reference model.
    pub refused_count: usize,
    /// Transient persistence faults verified to leave log state untouched.
    pub persist_faults_checked: usize,
}

/// Verification counters returned by [`run_tier0_context_model`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextModelReport {
    /// Seed driving the Tier 0 `Context` and `ContextStore` conformance run.
    pub seed: SimSeed,
    /// Context `join`, `extend`, and `common_prefix_len` checks verified.
    pub joins_verified: usize,
    /// `ContextStore` interning, bijection, and restore checks verified.
    pub store_ops_verified: usize,
}

/// Verification counters returned by [`run_tier0_scheduler_model`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerModelReport {
    /// Seed driving the Tier 0 `Scheduler` conformance run.
    pub seed: SimSeed,
    /// `(Capacity, Ranker)` scheduling snapshots matched against the independent model.
    pub policy_checks_verified: usize,
    /// Validated `SelectedBatch` and `UnmatchedTokenBatch` boundary checks verified.
    pub batch_checks_verified: usize,
}

/// Verification counters returned by [`run_kernel_targeted_fuzz`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelTargetedReport {
    /// Seed driving the precondition-aware kernel refusal fuzz run.
    pub seed: SimSeed,
    /// Valid kernel commands admitted with exact state-transition verification.
    pub commands_accepted: usize,
    /// Targeted invalid-precondition commands refused without mutating state.
    pub commands_refused: usize,
    /// Repeated-rejected `EventId` probes confirmed to return `RepeatedRejectedId`.
    pub repeated_rejections_verified: usize,
    /// Randomized causal linearizations passed at episode end.
    pub confluence_trials_passed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelEvent {
    causes: Vec<EventId>,
    domain_ok: bool,
}

impl CausalRecord for ModelEvent {
    fn causes(&self) -> &[EventId] {
        &self.causes
    }
}

fn verify_petri_boundary_rejections() -> usize {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let t1 = TransitionId::const_new::<1>();
    let t2 = TransitionId::const_new::<2>();
    let mut rejected = 0usize;

    let too_many_outputs = vec![p2; MAX_OUTPUT_PLACES + 1];
    rejected += usize::from(matches!(
        Transition::<u32, GuardTag>::try_atomic(
            t1,
            vec![InputPort::dependency(p1, None)],
            too_many_outputs,
            1u32,
        ),
        Err(TransitionError::TooManyOutputs { .. })
    ));
    rejected += usize::from(matches!(
        Transition::<u32, GuardTag>::try_atomic(t1, vec![], vec![p2], 1u32),
        Err(TransitionError::EmptyInputs)
    ));
    let _ = Transition::<u32, GuardTag>::try_atomic(
        t1,
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        1,
    )
    .map(|tr| {
        rejected += usize::from(
            PetriNet::try_new(vec![p1, p1, p2], vec![tr.clone()])
                == Err(PetriNetError::DuplicatePlace(p1)),
        );
        rejected += usize::from(
            PetriNet::try_new(vec![p1, p2], vec![tr.clone(), tr])
                == Err(PetriNetError::DuplicateTransition(t1)),
        );
    });
    let _ = Transition::<u32, GuardTag>::try_atomic(
        t1,
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        1u32,
    )
    .ok()
    .zip(
        Transition::<u32, GuardTag>::try_atomic(
            t2,
            vec![InputPort::dependency(p1, None)],
            vec![p3],
            2u32,
        )
        .ok(),
    )
    .map(|(ta, tb)| {
        rejected += usize::from(matches!(
            PetriNet::try_new(vec![p1, p2, p3], vec![ta, tb]),
            Err(PetriNetError::UnguardedConflict { .. })
        ));
    });
    let _ = Transition::<u32, GuardTag>::try_atomic(
        t1,
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        1u32,
    )
    .ok()
    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
    .map(|net| {
        rejected += usize::from(
            WorkflowNet::try_new(net.clone(), p3, p2, vec![])
                == Err(WorkflowNetError::UnknownEntryPlace(p3)),
        );
        rejected += usize::from(
            WorkflowNet::try_new(net, p1, p1, vec![])
                == Err(WorkflowNetError::SameEntryAndExit(p1)),
        );
    });
    let _ = sequence(vec![1u32]).map(|mut nested| {
        let mut overflowed = false;
        for _ in 0..=MAX_COMPOSITE_DEPTH {
            if let Ok(next) = composite_step(nested.clone()) {
                nested = next;
            } else {
                overflowed = true;
                break;
            }
        }
        rejected += usize::from(overflowed);
    });
    rejected
}

fn reference_fire(
    ref_marking: &mut BTreeMap<PlaceId, Vec<ModelTok>>,
    wf: &WorkflowNet<u32, GuardTag>,
    tid: TransitionId,
    selected: &[usize],
    produced: ModelTok,
) -> Result<Vec<ModelTok>, FireError> {
    let tr = wf
        .net()
        .transitions()
        .iter()
        .find(|t| t.id() == tid)
        .ok_or(FireError::UnknownTransition(tid))?;
    if selected.len() != tr.inputs().len() {
        return Err(FireError::InputArityMismatch {
            expected: tr.inputs().len(),
            actual: selected.len(),
        });
    }
    let mut consumed = Vec::with_capacity(selected.len());
    let mut removals: BTreeMap<PlaceId, Vec<usize>> = BTreeMap::new();
    for (port_index, (port, &idx)) in tr.inputs().iter().zip(selected.iter()).enumerate() {
        let slot = ref_marking.get(&port.place()).map_or(&[][..], Vec::as_slice);
        let tok = slot.get(idx).ok_or(FireError::TokenIndexOutOfBounds {
            place: port.place(),
            index: idx,
            available: slot.len(),
        })?;
        if port.guard().is_some_and(|expected_tag| *tok.tag() != *expected_tag) {
            return Err(FireError::GuardMismatch { place: port.place(), port_index });
        }
        consumed.push(*tok);
        removals.entry(port.place()).or_default().push(idx);
    }
    for (place, mut indices) in removals {
        indices.sort_unstable();
        indices.dedup();
        let _ = ref_marking.get_mut(&place).map(|slot| {
            for idx in indices.into_iter().rev() {
                let _ = slot.remove(idx);
            }
        });
        ref_marking.retain(|_, slot| !slot.is_empty());
    }
    for &out_place in tr.outputs() {
        ref_marking.entry(out_place).or_default().push(produced);
    }
    Ok(consumed)
}

fn marking_matches_reference(
    marking: &Marking<ModelTok>,
    ref_marking: &BTreeMap<PlaceId, Vec<ModelTok>>,
    places: &[PlaceId],
) -> bool {
    places.iter().all(|&place| {
        marking.tokens_at(place) == ref_marking.get(&place).map_or(&[][..], Vec::as_slice)
    })
}

/// Run the Tier 0 `symbiote-petri` model conformance track against independent
/// boundary, multiset-firing, and splice invariants.
///
/// # Errors
///
/// Returns [`SimError`] if any Petri constructor, firing, or splice invariant diverges.
pub fn run_tier0_petri_model(seed: u64) -> Result<PetriModelReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x243f_6a88_85a3_08d3);
    let mut failure = None;
    let boundary_rejections = verify_petri_boundary_rejections();
    record_check(&mut failure, boundary_rejections == 8, "tier0_petri_boundary_rejections");

    let branch_count = 2 + rng.next_usize_below(3);
    let branches: Vec<u32> =
        (0..branch_count).map(|i| 10 + u32::try_from(i).unwrap_or(0)).collect();
    let wf_opt = fan_out_join(1u32, branches, 99u32).ok();
    record_check(&mut failure, wf_opt.is_some(), "tier0_petri_build");

    let fire_steps_verified = wf_opt.map_or(0, |wf| {
        let mut marking: Marking<ModelTok> = Marking::empty();
        let mut ref_marking: BTreeMap<PlaceId, Vec<ModelTok>> = BTreeMap::new();
        let mut next_tok_id = 1u32;
        let init_tok = ColoredToken::new(next_tok_id, 0u16, GuardTag::const_new::<1>());
        next_tok_id += 1;
        marking.push(wf.entry(), init_tok);
        ref_marking.entry(wf.entry()).or_default().push(init_tok);

        let mut steps = 0usize;
        for _ in 0..32 {
            let mut enabled: Vec<(TransitionId, Vec<usize>)> = wf
                .net()
                .transitions()
                .iter()
                .filter_map(|tr| {
                    let indices = vec![0usize; tr.inputs().len()];
                    wf.is_enabled(&marking, tr.id(), &indices).then_some((tr.id(), indices))
                })
                .collect();
            if enabled.is_empty() {
                break;
            }
            let pick = rng.next_usize_below(enabled.len());
            let (tid, indices) = enabled.swap_remove(pick);
            let produced = ColoredToken::new(
                next_tok_id,
                u16::try_from(next_tok_id).unwrap_or(1),
                GuardTag::const_new::<1>(),
            );
            next_tok_id += 1;

            let prod_res = wf.fire(&marking, tid, &indices, &produced);
            let ref_res = reference_fire(&mut ref_marking, &wf, tid, &indices, produced);
            let ok = prod_res.ok().zip(ref_res.ok()).is_some_and(|(outcome, ref_consumed)| {
                let (next_marking, prod_consumed) = outcome.into_parts();
                marking = next_marking;
                all_true(&[
                    prod_consumed == ref_consumed,
                    marking_matches_reference(&marking, &ref_marking, wf.net().places()),
                ])
            });
            record_check(&mut failure, ok, "tier0_petri_fire_conformance");
            steps += 1;
        }

        verify_guarded_fire_errors(&mut rng, &wf, &mut failure);
        steps
    });

    finish_oracle(failure).map(|()| PetriModelReport {
        seed: SimSeed(seed),
        boundary_rejections,
        fire_steps_verified,
        splices_verified: 1,
    })
}

fn verify_guarded_fire_errors(
    rng: &mut SimRng,
    wf: &WorkflowNet<u32, GuardTag>,
    failure: &mut Option<&'static str>,
) {
    let bad_tag_tok = ColoredToken::new(77, 1, GuardTag::const_new::<9>());
    let guarded_ok = guarded_branch(
        1u32,
        vec![(GuardTag::const_new::<1>(), 2u32), (GuardTag::const_new::<2>(), 3u32)],
        Some(4u32),
    )
    .ok()
    .and_then(|guarded| {
        let mut g_mark: Marking<ModelTok> = Marking::empty();
        g_mark.push(guarded.entry(), bad_tag_tok);
        let first_tid = guarded.net().transitions()[0].id();
        guarded.fire(&g_mark, first_tid, &[0], &bad_tag_tok).ok().map(|outcome| {
            let after_router = outcome.into_parts().0;
            let branch_tid = guarded.net().transitions()[1].id();
            let mut ref_g: BTreeMap<PlaceId, Vec<ModelTok>> = BTreeMap::new();
            for &p in guarded.net().places() {
                let toks = after_router.tokens_at(p);
                if !toks.is_empty() {
                    drop(ref_g.insert(p, toks.to_vec()));
                }
            }
            let bad_tag_match = matches!(
                (
                    guarded.fire(&after_router, branch_tid, &[0], &bad_tag_tok),
                    reference_fire(&mut ref_g, &guarded, branch_tid, &[0], bad_tag_tok),
                ),
                (Err(FireError::GuardMismatch { .. }), Err(FireError::GuardMismatch { .. }))
            );
            let oob_match = matches!(
                (
                    guarded.fire(&after_router, branch_tid, &[99], &bad_tag_tok),
                    reference_fire(&mut ref_g, &guarded, branch_tid, &[99], bad_tag_tok),
                ),
                (
                    Err(FireError::TokenIndexOutOfBounds { .. }),
                    Err(FireError::TokenIndexOutOfBounds { .. })
                )
            );
            let count_match = matches!(
                (
                    guarded.fire(&after_router, branch_tid, &[], &bad_tag_tok),
                    reference_fire(&mut ref_g, &guarded, branch_tid, &[], bad_tag_tok),
                ),
                (
                    Err(FireError::InputArityMismatch { .. }),
                    Err(FireError::InputArityMismatch { .. })
                )
            );
            let unknown_tid = TransitionId::const_new::<999>();
            let unknown_match = matches!(
                (
                    guarded.fire(&after_router, unknown_tid, &[0], &bad_tag_tok),
                    reference_fire(&mut ref_g, &guarded, unknown_tid, &[0], bad_tag_tok),
                ),
                (Err(FireError::UnknownTransition(_)), Err(FireError::UnknownTransition(_)))
            );
            all_true(&[bad_tag_match, oob_match, count_match, unknown_match])
        })
    })
    .unwrap_or(false);
    record_check(failure, guarded_ok, "tier0_petri_fire_errors");

    let child_len = 1 + rng.next_usize_below(3);
    let child_caps: Vec<u32> =
        (0..child_len).map(|i| 200 + u32::try_from(i).unwrap_or(0)).collect();
    let splice_ok = sequence(child_caps).is_ok_and(|child| {
        let target_tid = wf.net().transitions()[0].id();
        wf.splice(target_tid, &child).is_ok_and(|spliced| {
            let spliced_wf = spliced.workflow();
            all_true(&[
                spliced_wf.entry() == wf.entry(),
                spliced_wf.exit() == wf.exit(),
                spliced_wf.net().places().len() > wf.net().places().len(),
                spliced_wf.net().transitions().len()
                    == wf.net().transitions().len() + child.net().transitions().len(),
            ])
        })
    });
    record_check(failure, splice_ok, "tier0_petri_splice_conformance");
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RefVerdict {
    Accepted(u32),
    RepeatedAccepted,
    RepeatedRejected,
    CapacityExceeded,
    MissingCause(EventId),
    SameProducerViolation,
    DomainRejected,
}

struct RefEventLog {
    accepted: Vec<(EventId, ModelEvent, u32)>,
    accepted_depths: BTreeMap<EventId, u32>,
    ancestors: BTreeMap<EventId, BTreeSet<EventId>>,
    rejected: BTreeSet<EventId>,
    max_events: usize,
    max_rejected: usize,
}

impl RefEventLog {
    fn new(max_events: usize, max_rejected: usize) -> Self {
        Self {
            accepted: Vec::new(),
            accepted_depths: BTreeMap::new(),
            ancestors: BTreeMap::new(),
            rejected: BTreeSet::new(),
            max_events,
            max_rejected,
        }
    }

    fn record_rejected_or_cap(&mut self, id: EventId, verdict: RefVerdict) -> RefVerdict {
        if self.rejected.len() >= self.max_rejected {
            return RefVerdict::CapacityExceeded;
        }
        let _ = self.rejected.insert(id);
        verdict
    }

    fn admit(&mut self, id: EventId, ev: ModelEvent) -> RefVerdict {
        if self.accepted_depths.contains_key(&id) {
            return RefVerdict::RepeatedAccepted;
        }
        if self.rejected.contains(&id) {
            return RefVerdict::RepeatedRejected;
        }
        if self.accepted.len() >= self.max_events {
            if self.rejected.len() < self.max_rejected {
                let _ = self.rejected.insert(id);
            }
            return RefVerdict::CapacityExceeded;
        }
        let mut max_cause_depth = 0u32;
        let mut closure = BTreeSet::new();
        for &cause in &ev.causes {
            let Some(&d) = self.accepted_depths.get(&cause) else {
                return self.record_rejected_or_cap(id, RefVerdict::MissingCause(cause));
            };
            let _ = closure.insert(cause);
            let _ = self.ancestors.get(&cause).map(|prev| closure.extend(prev.iter().copied()));
            max_cause_depth = max_cause_depth.max(d);
        }
        for &anc in &closure {
            if all_true(&[anc.producer() == id.producer(), anc.seq() >= id.seq()]) {
                return self.record_rejected_or_cap(id, RefVerdict::SameProducerViolation);
            }
        }
        if !ev.domain_ok {
            return self.record_rejected_or_cap(id, RefVerdict::DomainRejected);
        }
        let depth = if ev.causes.is_empty() { 0 } else { max_cause_depth + 1 };
        let _ = self.accepted_depths.insert(id, depth);
        drop(self.ancestors.insert(id, closure));
        self.accepted.push((id, ev, depth));
        RefVerdict::Accepted(depth)
    }
}

fn verdict_matches(
    actual: &Result<Accepted<ModelEvent>, Refusal<u8>>,
    expected: &RefVerdict,
) -> bool {
    match (actual, expected) {
        (Ok(acc), RefVerdict::Accepted(depth)) => acc.depth().as_u32() == *depth,
        (Err(Refusal::RepeatedAcceptedId(_)), RefVerdict::RepeatedAccepted)
        | (Err(Refusal::RepeatedRejectedId(_)), RefVerdict::RepeatedRejected)
        | (Err(Refusal::CapacityExceeded), RefVerdict::CapacityExceeded)
        | (Err(Refusal::NonMonotonicProducerCause { .. }), RefVerdict::SameProducerViolation)
        | (Err(Refusal::DomainRejected(_)), RefVerdict::DomainRejected) => true,
        (Err(Refusal::MissingCause(c)), RefVerdict::MissingCause(exp)) => c == exp,
        (
            Ok(_)
            | Err(
                Refusal::RepeatedAcceptedId(_)
                | Refusal::RepeatedRejectedId(_)
                | Refusal::CapacityExceeded
                | Refusal::MissingCause(_)
                | Refusal::NonMonotonicProducerCause { .. }
                | Refusal::DomainRejected(_),
            ),
            _,
        ) => false,
    }
}

fn pick_model_event_id(
    rng: &mut SimRng,
    model: &RefEventLog,
    next_seq: &mut [u64; 3],
) -> Option<EventId> {
    let producer = 1u16 + u16::try_from(rng.next_usize_below(3)).unwrap_or(0);
    let p_idx = usize::from(producer - 1);
    match rng.next_usize_below(6) {
        0 if !model.accepted.is_empty() => {
            Some(model.accepted[rng.next_usize_below(model.accepted.len())].0)
        }
        1 if !model.rejected.is_empty() => {
            let pick = rng.next_usize_below(model.rejected.len());
            model.rejected.iter().nth(pick).copied()
        }
        _ => {
            let seq = next_seq[p_idx];
            next_seq[p_idx] += 1;
            EventId::try_new(producer, seq).ok()
        }
    }
}

/// Run the Tier 0 `symbiote-event-log` causal conformance model track against
/// an independent depth/rejection reference model including persistence faults
/// and `restore_accepted` round-trips.
///
/// # Errors
///
/// Returns [`SimError`] if product `EventLog` diverges from the reference model.
pub fn run_tier0_event_log_model(seed: u64) -> Result<EventLogModelReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x1319_8a2e_0370_7344);
    let max_events = EventCapacity::const_new::<10>();
    let max_rejected = EventCapacity::const_new::<6>();
    let mut log: EventLog<ModelEvent> = EventLog::with_limits(max_events, max_rejected);
    let mut model = RefEventLog::new(max_events.as_usize(), max_rejected.as_usize());
    let mut failure = None;

    let mut proposals_checked = 0usize;
    let mut accepted_count = 0usize;
    let mut refused_count = 0usize;
    let mut persist_faults_checked = 0usize;
    let mut next_seq = [1u64; 3];

    for step in 0..28usize {
        let id_opt = pick_model_event_id(&mut rng, &model, &mut next_seq);
        record_check(&mut failure, id_opt.is_some(), "tier0_event_id");
        let _ = id_opt.map(|id| {
            let mut causes = Vec::new();
            if !model.accepted.is_empty() && rng.chance_percent(70) {
                causes.push(model.accepted[rng.next_usize_below(model.accepted.len())].0);
            }
            if rng.chance_percent(20) {
                causes.extend(EventId::try_new(99, 999 + u64::try_from(step).unwrap_or(0)).ok());
            }
            let domain_ok = rng.chance_percent(75);
            let ev = ModelEvent { causes, domain_ok };

            if step % 5 == 0 {
                let acc_before = log.accepted().len();
                let rej_before = log.rejected().len();
                let persist_res = log.admit_with_persist(
                    Proposal::new(id, ev.clone()),
                    |_, payload| if payload.domain_ok { Ok(()) } else { Err(1u8) },
                    |_| Err("simulated-io-fail"),
                );
                if persist_res.is_err() {
                    persist_faults_checked += 1;
                    record_check(
                        &mut failure,
                        all_true(&[
                            log.accepted().len() == acc_before,
                            log.rejected().len() == rej_before,
                        ]),
                        "tier0_eventlog_persist_rollback",
                    );
                }
            }

            let actual = log.admit(Proposal::new(id, ev.clone()), |_, payload| {
                if payload.domain_ok { Ok(()) } else { Err(1u8) }
            });
            let expected = model.admit(id, ev);
            let actual_ids: Vec<EventId> = log.accepted().iter().map(Accepted::id).collect();
            let expected_ids: Vec<EventId> =
                model.accepted.iter().map(|(eid, _, _)| *eid).collect();
            record_check(
                &mut failure,
                all_true(&[
                    verdict_matches(&actual, &expected),
                    actual_ids == expected_ids,
                    log.rejected() == &model.rejected,
                ]),
                "tier0_eventlog_step_parity",
            );
            accepted_count += usize::from(actual.is_ok());
            refused_count += usize::from(actual.is_err());
            proposals_checked += 1;
        });
    }

    let mut restored: EventLog<ModelEvent> = EventLog::with_limits(max_events, max_rejected);
    for acc in log.accepted() {
        let re_ok = restored
            .restore_accepted(acc.id(), acc.payload().clone())
            .is_ok_and(|re| re.depth() == acc.depth());
        record_check(&mut failure, re_ok, "tier0_eventlog_restore_depth");
    }
    record_check(&mut failure, restored.accepted() == log.accepted(), "tier0_eventlog_restore");
    finish_oracle(failure).map(|()| EventLogModelReport {
        seed: SimSeed(seed),
        proposals_checked,
        accepted_count,
        refused_count,
        persist_faults_checked,
    })
}

fn ref_common_prefix_len(left: &[u16], right: &[u16]) -> usize {
    left.iter().zip(right.iter()).take_while(|(a, b)| a == b).count()
}

fn ref_join(branches: &[Vec<u16>]) -> Result<Vec<u16>, ContextError> {
    let Some(first) = branches.first() else {
        return Err(ContextError::EmptyJoin);
    };
    let mut prefix = first.len();
    for branch in &branches[1..] {
        prefix = prefix.min(ref_common_prefix_len(first, branch));
    }
    let mut out = first[..prefix].to_vec();
    for branch in branches {
        for &item in &branch[prefix..] {
            if out.len() >= MAX_CONTEXT_ITEMS {
                return Err(ContextError::LimitExceeded);
            }
            out.push(item);
        }
    }
    Ok(out)
}

/// Run the Tier 0 `symbiote-context` conformance model track verifying `Context`
/// operations (`try_new`, `extend`, `join`, `common_prefix_len`, cap overflow)
/// and `ContextStore` bijection/restore against independent reference models.
///
/// # Errors
///
/// Returns [`SimError`] if any `Context` or `ContextStore` invariant diverges.
pub fn run_tier0_context_model(seed: u64) -> Result<ContextModelReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0xa409_3822_299f_31d0);
    let mut store: ContextStore<u16> = ContextStore::new();
    let mut ref_intern: BTreeMap<Vec<u16>, ContextId> = BTreeMap::new();
    let mut joins_verified = 0usize;
    let mut store_ops_verified = 0usize;
    let mut failure = None;

    for _ in 0..16 {
        let branch_count = 1 + rng.next_usize_below(4);
        let shared_len = rng.next_usize_below(4);
        let shared: Vec<u16> =
            (0..shared_len).map(|_| u16::try_from(rng.next_usize_below(64)).unwrap_or(0)).collect();
        let mut raw_branches = Vec::with_capacity(branch_count);
        let mut ctx_branches = Vec::with_capacity(branch_count);
        for _ in 0..branch_count {
            let mut items = shared.clone();
            for _ in 0..rng.next_usize_below(5) {
                items.push(u16::try_from(rng.next_usize_below(64)).unwrap_or(0));
            }
            let ctx_opt = Context::try_new(items.clone()).ok();
            record_check(&mut failure, ctx_opt.is_some(), "tier0_context_new");
            let _ = ctx_opt.map(|ctx| {
                raw_branches.push(items);
                ctx_branches.push(ctx);
            });
        }

        if raw_branches.len() >= 2 {
            record_check(
                &mut failure,
                common_prefix_len(&[ctx_branches[0].items(), ctx_branches[1].items()])
                    == ref_common_prefix_len(&raw_branches[0], &raw_branches[1]),
                "tier0_context_lcp",
            );
        }

        let ctx_refs: Vec<&Context<u16>> = ctx_branches.iter().collect();
        let actual_join = Context::join(&ctx_refs).map(|c| c.items().to_vec());
        record_check(&mut failure, actual_join == ref_join(&raw_branches), "tier0_context_join");
        joins_verified += 1;

        let _ = actual_join
            .ok()
            .and_then(|items| Context::try_new(items.clone()).ok().map(|c| (items, c)))
            .map(|(joined_items, joined_ctx)| {
                let cid_opt = store.intern(joined_ctx.clone()).ok();
                let intern_ok = cid_opt.is_some_and(|cid| {
                    let prev = ref_intern.insert(joined_items, cid);
                    all_true(&[prev.unwrap_or(cid) == cid, store.get(cid) == Some(&joined_ctx)])
                });
                record_check(&mut failure, intern_ok, "tier0_context_store");
                store_ops_verified += 1;
            });
    }

    let at_cap: Vec<u16> = (0..MAX_CONTEXT_ITEMS).map(|i| u16::try_from(i).unwrap_or(0)).collect();
    let over_cap: Vec<u16> =
        (0..=MAX_CONTEXT_ITEMS).map(|i| u16::try_from(i).unwrap_or(0)).collect();
    let cap_ok = Context::try_new(at_cap)
        .is_ok_and(|cap_ctx| cap_ctx.extend(&[9999u16]) == Err(ContextError::LimitExceeded));
    record_check(
        &mut failure,
        all_true(&[
            cap_ok,
            Context::try_new(over_cap) == Err(ContextError::LimitExceeded),
            Context::<u16>::join(&[]) == Err(ContextError::EmptyJoin),
            ref_join(&[]) == Err(ContextError::EmptyJoin),
            ref_join(&[
                (0..MAX_CONTEXT_ITEMS).map(|i| u16::try_from(i).unwrap_or(0)).collect(),
                vec![9999u16],
            ])
            .is_err(),
        ]),
        "tier0_context_overflow",
    );

    let entries = store.entries();
    let restore_ok = ContextStore::from_entries(entries.clone())
        .is_ok_and(|restored| restored.entries() == entries);
    record_check(&mut failure, restore_ok, "tier0_context_store_roundtrip");
    let _ = entries.first().cloned().map(|(first_id, first_ctx)| {
        record_check(
            &mut failure,
            ContextStore::from_entries(vec![(first_id, first_ctx.clone()), (first_id, first_ctx)])
                == Err(ContextStoreError::DuplicateId(first_id)),
            "tier0_context_store_dup_id",
        );
        store_ops_verified += 2;
    });

    finish_oracle(failure).map(|()| ContextModelReport {
        seed: SimSeed(seed),
        joins_verified,
        store_ops_verified,
    })
}

fn check_disposition_matches_independent_model<R: Ranker>(
    view: ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
) -> bool {
    let disp = plan_submissions(&view, policy);
    let remaining = policy.capacity().as_usize().saturating_sub(view.admission_count());
    let created = view.created_jobs();
    let unmatched = view.unmatched_guarded_tokens();
    let mut ref_ranked: Vec<(R::Key, u32, JobId)> = created
        .iter()
        .map(|j| (policy.ranker().rank(j), j.causal_depth.as_u32(), j.job_id))
        .collect();
    ref_ranked.sort();
    let ref_ids: Vec<JobId> = ref_ranked.iter().map(|&(_, _, id)| id).collect();
    let rank_ok = rank_created_jobs(&created, policy.ranker()) == ref_ids;

    let disp_ok = match disp {
        SessionDisposition::Selected(batch) => {
            let expected_len = remaining.min(ref_ids.len());
            all_true(&[
                expected_len > 0,
                batch.as_slice() == &ref_ids[..expected_len],
                check_ranked_prefix(&view, policy, batch.as_slice()).is_ok(),
            ])
        }
        SessionDisposition::Blocked(counts) => all_true(&[
            remaining == 0,
            !created.is_empty(),
            counts.admitted().as_usize() == view.admission_count(),
            counts.queued().as_usize() == created.len(),
        ]),
        SessionDisposition::Stuck(batch) => all_true(&[
            created.is_empty(),
            !unmatched.is_empty(),
            batch.as_slice() == unmatched.as_slice(),
        ]),
        SessionDisposition::Waiting => all_true(&[created.is_empty(), unmatched.is_empty()]),
    };
    all_true(&[rank_ok, disp_ok])
}

fn apply_ok(
    state: &mut ExecutionState,
    seq: &mut u64,
    cmd: Command,
    failure: &mut Option<&'static str>,
) {
    let ok =
        EventId::try_new(1, *seq).is_ok_and(|eid| state.apply(Proposal::new(eid, cmd)).is_ok());
    *seq += 1;
    record_check(failure, ok, "tier0_apply_cmd");
}

fn setup_scheduler_fanout_state(
    rng: &mut SimRng,
    ctx_id: ContextId,
    tag: GuardTag,
    failure: &mut Option<&'static str>,
) -> ExecutionState {
    let j1 = JobId::const_new::<1>();
    let mut state = ExecutionState::new();
    let wf_opt = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![
            CapabilityId::const_new::<30>(),
            CapabilityId::const_new::<10>(),
            CapabilityId::const_new::<20>(),
        ],
        CapabilityId::const_new::<40>(),
    )
    .ok();
    record_check(failure, wf_opt.is_some(), "tier0_sched_wf");
    let _ = wf_opt.map(|wf| {
        let mut seq = 1u64;
        apply_ok(
            &mut state,
            &mut seq,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf,
                initial_context_id: ctx_id,
                entry_outcome: tag,
                run_salt: None,
            },
            failure,
        );
        record_check(
            failure,
            check_disposition_matches_independent_model(
                state.view(),
                &SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ),
            "tier0_sched_waiting",
        );
        let ready0 = state.view().ready_atomic_transitions()[0].clone();
        for cmd in [
            Command::CreateJob {
                scope: ready0.scope,
                job: j1,
                transition: ready0.transition,
                selected_indices: ready0.selected_indices,
            },
            Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
            Command::MarkRunning { job: j1 },
            Command::ReportSuccess {
                job: j1,
                outcome: tag,
                output_context_id: ctx_id,
                proposed_expansion: None,
            },
        ] {
            apply_ok(&mut state, &mut seq, cmd, failure);
        }
        let mut ready = state.view().ready_atomic_transitions();
        rng.shuffle(&mut ready);
        for (idx, rt) in ready.into_iter().enumerate() {
            let jid = JobId::try_from_u64(2 + u64::try_from(idx).unwrap_or(0))
                .unwrap_or(JobId::const_new::<2>());
            apply_ok(
                &mut state,
                &mut seq,
                Command::CreateJob {
                    scope: rt.scope,
                    job: jid,
                    transition: rt.transition,
                    selected_indices: rt.selected_indices,
                },
                failure,
            );
        }
        apply_ok(
            &mut state,
            &mut seq,
            Command::SubmitJob {
                job: JobId::const_new::<2>(),
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            },
            failure,
        );
    });
    state
}

/// Run the Tier 0 `symbiote-scheduler` differential model track checking
/// `SessionDisposition` (`Waiting`, `Selected`, `Blocked`, `Stuck`), ranking
/// order, `SelectedBatch`, and `UnmatchedTokenBatch` against independent models.
///
/// # Errors
///
/// Returns [`SimError`] if scheduler output diverges from the reference model.
pub fn run_tier0_scheduler_model(seed: u64) -> Result<SchedulerModelReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x082e_fa98_ec4e_6c89);
    let mut failure = None;
    let j1 = JobId::const_new::<1>();
    record_check(
        &mut failure,
        all_true(&[
            SelectedBatch::try_new(vec![]) == Err(SelectedBatchError::Empty),
            SelectedBatch::try_new(vec![j1, j1]) == Err(SelectedBatchError::DuplicateJobId(j1)),
            UnmatchedTokenBatch::try_new(vec![]).is_err(),
        ]),
        "tier0_sched_batch_bounds",
    );
    let ctx_id = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let state = setup_scheduler_fanout_state(&mut rng, ctx_id, tag, &mut failure);
    let mut policy_checks_verified = 1usize;

    for cap in [Capacity::const_new::<1>(), Capacity::const_new::<2>(), Capacity::const_new::<4>()]
    {
        let fifo = SchedulerPolicy::new(cap, CausalFifoRanker);
        let prio = SchedulerPolicy::new(cap, CapabilityPriorityRanker);
        record_check(
            &mut failure,
            all_true(&[
                check_disposition_matches_independent_model(state.view(), &fifo),
                check_disposition_matches_independent_model(state.view(), &prio),
            ]),
            "tier0_sched_policy_model",
        );
        policy_checks_verified += 2;
    }

    verify_scheduler_stuck_disposition(ctx_id, tag, &mut failure);
    policy_checks_verified += 1;

    finish_oracle(failure).map(|()| SchedulerModelReport {
        seed: SimSeed(seed),
        policy_checks_verified,
        batch_checks_verified: 3,
    })
}

fn verify_scheduler_stuck_disposition(
    ctx_id: ContextId,
    tag: GuardTag,
    failure: &mut Option<&'static str>,
) {
    let j1 = JobId::const_new::<1>();
    let g_wf_opt = guarded_branch(
        CapabilityId::const_new::<1>(),
        vec![(GuardTag::const_new::<1>(), CapabilityId::const_new::<2>())],
        None,
    )
    .ok();
    record_check(failure, g_wf_opt.is_some(), "tier0_sched_gwf");
    let _ = g_wf_opt.map(|g_wf| {
        let mut stuck_state = ExecutionState::new();
        let mut s_seq = 1u64;
        apply_ok(
            &mut stuck_state,
            &mut s_seq,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: g_wf,
                initial_context_id: ctx_id,
                entry_outcome: tag,
                run_salt: None,
            },
            failure,
        );
        let grt = stuck_state.view().ready_atomic_transitions()[0].clone();
        for cmd in [
            Command::CreateJob {
                scope: grt.scope,
                job: j1,
                transition: grt.transition,
                selected_indices: grt.selected_indices,
            },
            Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
            Command::MarkRunning { job: j1 },
            Command::ReportSuccess {
                job: j1,
                outcome: GuardTag::const_new::<9>(),
                output_context_id: ctx_id,
                proposed_expansion: None,
            },
        ] {
            apply_ok(&mut stuck_state, &mut s_seq, cmd, failure);
        }
        record_check(
            failure,
            check_disposition_matches_independent_model(
                stuck_state.view(),
                &SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ),
            "tier0_sched_stuck",
        );
    });
}

fn build_targeted_kernel_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let comp = sequence(vec![CapabilityId::const_new::<11>()])
        .ok()
        .and_then(|inner| composite_step(inner).ok());
    let branch = guarded_branch(
        CapabilityId::const_new::<1>(),
        vec![
            (GuardTag::const_new::<1>(), CapabilityId::const_new::<2>()),
            (GuardTag::const_new::<2>(), CapabilityId::const_new::<3>()),
        ],
        Some(CapabilityId::const_new::<4>()),
    )
    .ok();
    branch.zip(comp).and_then(|(b, c)| crate::generator::compose_serial(&[b, c]))
}

struct FuzzDriver {
    state: ExecutionState,
    contexts: ContextStore<String>,
    seq: u64,
    next_job: u64,
    next_scope: u64,
    commands_accepted: usize,
    commands_refused: usize,
    repeated_rejections_verified: usize,
    failure: Option<&'static str>,
}

impl FuzzDriver {
    fn next_eid(&mut self) -> Option<EventId> {
        let eid = EventId::try_new(1, self.seq).ok();
        self.seq += 1;
        eid
    }

    fn apply_valid(&mut self, cmd: Command) {
        let ok =
            self.next_eid().is_some_and(|eid| self.state.apply(Proposal::new(eid, cmd)).is_ok());
        record_check(&mut self.failure, ok, "kernel_targeted_valid");
        self.commands_accepted += 1;
    }

    fn probe_refusal(&mut self, cmd: Command) {
        let ok = self.next_eid().is_some_and(|eid| {
            let fp_before = StateFingerprint::from_view(&self.state.view());
            let accepted_before = self.state.view().event_log().accepted().len();
            let first = self.state.apply(Proposal::new(eid, cmd.clone()));
            self.commands_refused += 1;
            let fp_after = StateFingerprint::from_view(&self.state.view());
            let replay = self.state.apply(Proposal::new(eid, cmd));
            self.repeated_rejections_verified += 1;
            all_true(&[
                first.is_err(),
                fp_before == fp_after,
                self.state.view().event_log().accepted().len() == accepted_before,
                replay == Err(Refusal::RepeatedRejectedId(eid)),
            ])
        });
        record_check(&mut self.failure, ok, "kernel_targeted_refusal_contract");
    }

    fn drive_atomic_job(&mut self, rt: ReadyTransition, rng: &mut SimRng) {
        let jid = JobId::try_from_u64(self.next_job).unwrap_or(JobId::const_new::<1>());
        self.next_job += 1;

        self.probe_refusal(Command::CreateJob {
            scope: rt.scope,
            job: jid,
            transition: rt.transition,
            selected_indices: vec![99],
        });
        self.apply_valid(Command::CreateJob {
            scope: rt.scope,
            job: jid,
            transition: rt.transition,
            selected_indices: rt.selected_indices,
        });
        self.probe_refusal(Command::MarkRunning { job: jid });
        self.apply_valid(Command::SubmitJob {
            job: jid,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        });
        let _ = EventId::try_new(9, 1).map(|probe_ev| {
            self.probe_refusal(Command::AcknowledgeCancel { job: jid, cancel_event: probe_ev });
        });

        if rng.chance_percent(50) {
            self.apply_valid(Command::MarkInDoubt { job: jid });
            let _ = EventId::try_new(9, 9).map(|bogus_ev| {
                self.probe_refusal(Command::RetryJob {
                    superseded: jid,
                    replacement: JobId::const_new::<8888>(),
                    evidence_event: bogus_ev,
                });
            });
            self.apply_valid(Command::ReconcileRunning { job: jid });
        } else {
            self.apply_valid(Command::MarkRunning { job: jid });
            self.probe_refusal(Command::RecordRetryEvidence {
                job: jid,
                evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>()),
            });
        }

        let out_tag = if jid == JobId::const_new::<1>() && rng.chance_percent(50) {
            GuardTag::const_new::<2>()
        } else {
            GuardTag::const_new::<1>()
        };
        let out_ctx = self
            .state
            .derive_effective_input(jid, &self.contexts)
            .ok()
            .and_then(|derived| derived.context().extend(&[format!("j-{jid}")]).ok())
            .and_then(|c| self.contexts.intern(c).ok());
        record_check(&mut self.failure, out_ctx.is_some(), "kernel_targeted_out_ctx");
        let _ = out_ctx.map(|output_context_id| {
            self.apply_valid(Command::ReportSuccess {
                job: jid,
                outcome: out_tag,
                output_context_id,
                proposed_expansion: None,
            });
        });
    }
    fn run_targeted_loop(&mut self, rng: &mut SimRng, cap: Capacity) {
        for _ in 0..64 {
            if all_true(&[
                self.state.view().is_root_exited(),
                self.state.view().is_all_scopes_drained(),
            ]) {
                break;
            }
            let view = self.state.view();
            if let Some((child_scope, idx)) = view.ready_composite_exits().first().copied() {
                self.apply_valid(Command::ExitComposite { child_scope, exit_token_index: idx });
            } else if let Some(rt) = view.ready_composite_entries().first().cloned() {
                let cs = ScopeInstanceId::try_from_u64(self.next_scope)
                    .unwrap_or(ScopeInstanceId::const_new::<2>());
                self.next_scope += 1;
                let entry_ctx = view
                    .derive_composite_entry_input(&rt, &self.contexts)
                    .ok()
                    .and_then(|inp| self.contexts.intern(inp.context).ok());
                record_check(&mut self.failure, entry_ctx.is_some(), "kernel_targeted_comp_ctx");
                let _ = entry_ctx.map(|entry_context_id| {
                    self.apply_valid(Command::EnterComposite {
                        parent_scope: rt.scope,
                        child_scope: cs,
                        transition: rt.transition,
                        selected_indices: rt.selected_indices,
                        entry_context_id,
                    });
                });
            } else {
                let _ = view
                    .ready_atomic_transitions()
                    .first()
                    .cloned()
                    .map(|rt| self.drive_atomic_job(rt, rng));
            }
            record_check(
                &mut self.failure,
                check_step_invariants_with_contexts(&self.state.view(), &self.contexts, cap)
                    .is_ok(),
                "kernel_targeted_step_invariants",
            );
        }
    }
}

/// Drive `ExecutionState` directly with interleaved valid progress commands and
/// precondition-aware invalid commands, verifying state-preservation on refusal,
/// permanent rejected `EventId` consumption, step invariants, and replay confluence.
///
/// # Errors
///
/// Returns [`SimError`] if any kernel refusal, invariant, or confluence check fails.
pub fn run_kernel_targeted_fuzz(seed: u64) -> Result<KernelTargetedReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x4528_21e6_38d0_1377);
    let mut contexts: ContextStore<String> = ContextStore::new();
    let setup = build_targeted_kernel_workflow().zip(contexts.intern(sim_context!("root")).ok());

    let mut drv = FuzzDriver {
        state: ExecutionState::new(),
        contexts,
        seq: 1,
        next_job: 1,
        next_scope: 2,
        commands_accepted: 0,
        commands_refused: 0,
        repeated_rejections_verified: 0,
        failure: None,
    };
    record_check(&mut drv.failure, setup.is_some(), "kernel_targeted_setup");
    let cap = Capacity::const_new::<8>();
    let tag = GuardTag::const_new::<1>();

    let confluence_trials_passed = setup.map_or(0, |(wf, init_cid)| {
        drv.apply_valid(Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow: wf.clone(),
            initial_context_id: init_cid,
            entry_outcome: tag,
            run_salt: None,
        });
        drv.probe_refusal(Command::StartSession {
            session: SessionId::const_new::<2>(),
            workflow: wf,
            initial_context_id: init_cid,
            entry_outcome: tag,
            run_salt: None,
        });
        drv.probe_refusal(Command::MarkRunning { job: JobId::const_new::<9999>() });
        drv.run_targeted_loop(&mut rng, cap);

        let snap = EventLogSnapshot {
            accepted: drv.state.view().event_log().accepted().to_vec(),
            rejected: drv.state.view().event_log().rejected().iter().copied().collect(),
        };
        let trials =
            verify_replay_confluence_with_contexts(&snap, &drv.contexts, seed ^ 0x55aa_1234, 6)
                .map_or(0, |conf| conf.trials_passed);
        let all_succeeded =
            snap.accepted.iter().any(|ev| matches!(ev.payload(), Fact::JobSucceeded { .. }));
        let j1_done = drv
            .state
            .view()
            .job(JobId::const_new::<1>())
            .is_some_and(|r| r.phase() == JobPhase::Succeeded);
        record_check(
            &mut drv.failure,
            all_true(&[
                trials == 6,
                drv.state.view().is_root_exited(),
                drv.state.view().is_all_scopes_drained(),
                all_succeeded,
                j1_done,
            ]),
            "kernel_targeted_final_job",
        );
        trials
    });

    finish_oracle(drv.failure).map(|()| KernelTargetedReport {
        seed: SimSeed(seed),
        commands_accepted: drv.commands_accepted,
        commands_refused: drv.commands_refused,
        repeated_rejections_verified: drv.repeated_rejections_verified,
        confluence_trials_passed,
    })
}

/// Compile-time and construction-time graduation witness for Tier 0 cap-parity
/// oracles graduated into Verus-verified domain types (`EventCapacity`,
/// `RejectedIdSet`, `Context`, `TransitionOutputs`, shared derived caps, and
/// `BoundedResourceKind` 1x/2x soft-limit observability).
///
/// Retained per `spec/PREFERENCES.md` so any regression in compile-time cap
/// parity or construction-time refusal fails immediately without carrying
/// redundant brute-force runtime checks.
#[must_use]
pub fn verify_graduated_tier0_cap_parity_witnesses() -> bool {
    const _: () = {
        assert!(
            symbiote_event_log::EventCapacity::EXPECTED_WORST_CASE.as_usize() * 2
                == symbiote_event_log::EventCapacity::MAX.as_usize()
        );
        assert!(
            symbiote_runtime::MAX_REJECTED_EVENTS
                == symbiote_event_log::EventCapacity::MAX.as_usize()
        );
        assert!(
            symbiote_runtime::MAX_REPORT_CURSOR_RECORDS
                == symbiote_event_log::EventCapacity::MAX.as_usize()
        );
        assert!(
            symbiote_context::MAX_CONTEXT_STORE_ENTRIES
                == symbiote_event_log::EventCapacity::MAX.as_usize() + 1
        );
        assert!(
            symbiote_context::EXPECTED_MAX_CONTEXT_TOTAL_BYTES * 2
                == symbiote_context::MAX_CONTEXT_TOTAL_BYTES
        );
        assert!(
            symbiote_petri::EXPECTED_MAX_OUTPUT_PLACES * 2 == symbiote_petri::MAX_OUTPUT_PLACES
        );
    };

    let cap_rejects_zero = EventCapacity::try_from_usize(0).is_none();
    let cap_rejects_over =
        EventCapacity::try_from_usize(EventCapacity::MAX.as_usize() + 1).is_none();
    let mut rejected_set = symbiote_event_log::RejectedIdSet::new(EventCapacity::const_new::<1>());
    let rejected_full_typed =
        EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok()).is_some_and(|(e1, e2)| {
            all_true(&[
                rejected_set.try_insert(e1) == Ok(true),
                rejected_set.try_insert(e1) == Ok(false),
                rejected_set.try_insert(e2).is_err(),
            ])
        });
    let context_rejects_over_2mib = Context::try_new(vec![
        "a".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES),
        "b".to_owned(),
    ]) == Err(ContextError::ByteLimitExceeded);
    let outputs_reject_over_64 =
        symbiote_petri::TransitionOutputs::try_new(vec![
            PlaceId::const_new::<1>();
            MAX_OUTPUT_PLACES + 1
        ])
        .is_err();

    let mut observer = crate::ports::SimSoftLimitObserver::new();
    for &kind in symbiote_runtime::BoundedResourceKind::members() {
        let soft = usize::try_from(kind.expected_worst_case()).unwrap_or(0);
        symbiote_runtime::observe_resource_soft_limit(&mut observer, kind, soft + 1);
    }
    let soft_limits_observed =
        observer.len() == symbiote_runtime::BoundedResourceKind::members().len();

    all_true(&[
        cap_rejects_zero,
        cap_rejects_over,
        rejected_full_typed,
        context_rejects_over_2mib,
        outputs_reject_over_64,
        soft_limits_observed,
    ])
}

#[cfg(test)]
#[path = "../tests/unit/tier0_models.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/tier0_models.rs"]
mod proptests;
