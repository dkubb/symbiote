//! Boundary and adversarial DST scenarios hammering Symbiote's hard domain ceilings,
//! concurrent `SpliceRejected`/`SpliceAdmitted` races, `WorkflowNet` feedback cycles,
//! deep retry/causal chains, all-phase cancel attempts, and `MAX_CONTEXT_ITEMS` joins.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_context::{Context, ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, CompositeEntryRejectionReason, ExecutionView, Fact, FailureKind, JobId, JobPhase,
    KernelError, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, ScopeDrainState,
    ScopeInstanceId, ScopeOutputState, ScopeRollup, SessionId, SpliceRejectionReason,
};
use symbiote_petri::{
    GuardTag, InputPort, MAX_PLACES, MAX_TRANSITIONS, PetriNet, PlaceId, Transition, TransitionId,
    WorkflowNet,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, EventLogStore, ExpansionProposal, RuntimeError,
    StoreError, TickKind, TickOutcome, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{
    OracleError, check_step_invariants, check_store_parity, verify_replay_confluence,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Capability identifiers for [`BoundarySpliceRaceScenario`].
pub const CAP_BND_SPLICE_START: CapabilityId = CapabilityId::const_new::<501>();
/// First racing splice proposer near `MAX_PLACES` / `MAX_TRANSITIONS`.
pub const CAP_BND_SPLICE_RACE_A: CapabilityId = CapabilityId::const_new::<502>();
/// Second racing splice proposer near `MAX_PLACES` / `MAX_TRANSITIONS`.
pub const CAP_BND_SPLICE_RACE_B: CapabilityId = CapabilityId::const_new::<503>();
/// Delay step before the smaller post-rejection splice proposer on the main path.
pub const CAP_BND_SPLICE_WAIT_1: CapabilityId = CapabilityId::const_new::<504>();
/// Second delay step before the smaller post-rejection splice proposer on the main path.
pub const CAP_BND_SPLICE_WAIT_2: CapabilityId = CapabilityId::const_new::<505>();
/// Smaller main-path splice proposer that succeeds after an overflow rejection.
pub const CAP_BND_SPLICE_SMALL_C: CapabilityId = CapabilityId::const_new::<506>();
/// Unused guarded padding transition capability.
pub const CAP_BND_SPLICE_PAD: CapabilityId = CapabilityId::const_new::<507>();
/// Capability inside the racing A/B splice children.
pub const CAP_BND_SPLICE_BIG_STEP: CapabilityId = CapabilityId::const_new::<508>();
/// Capability inside the smaller post-rejection C splice child.
pub const CAP_BND_SPLICE_SMALL_STEP: CapabilityId = CapabilityId::const_new::<509>();

/// Capability identifiers for [`BoundaryLoopAndRetryChaosScenario`].
pub const CAP_BND_LOOP_INIT: CapabilityId = CapabilityId::const_new::<510>();
/// Main step inside the looped child composite.
pub const CAP_BND_LOOP_CHILD_MAIN: CapabilityId = CapabilityId::const_new::<511>();
/// `Terminal` side-branch inside the looped child composite that proposes a dynamic `Splice`.
pub const CAP_BND_LOOP_CHILD_SIDE: CapabilityId = CapabilityId::const_new::<512>();
/// Capability inside the looped child composite's dynamic `Splice`.
pub const CAP_BND_LOOP_CHILD_SPLICE: CapabilityId = CapabilityId::const_new::<513>();
/// Guarded feedback-arc transition routing another iteration back to the loop place.
pub const CAP_BND_LOOP_AGAIN: CapabilityId = CapabilityId::const_new::<514>();
/// Guarded exit transition exiting the loop into the deep causal chain.
pub const CAP_BND_LOOP_DONE: CapabilityId = CapabilityId::const_new::<515>();
/// Sequential deep-`CausalDepth` chain transition capability.
pub const CAP_BND_LOOP_CHAIN: CapabilityId = CapabilityId::const_new::<516>();
/// Isolated `Terminal` side-branch used for `CancelObserved -> TimedOut` testing.
pub const CAP_BND_LOOP_CANCEL_VICTIM: CapabilityId = CapabilityId::const_new::<517>();

/// Guard tag routing back to the loop header place.
pub const TAG_BND_LOOP_AGAIN: GuardTag = GuardTag::const_new::<10>();
/// Guard tag exiting the loop into the deep causal chain.
pub const TAG_BND_LOOP_DONE: GuardTag = GuardTag::const_new::<11>();

/// Capability identifiers for [`BoundaryContextJoinScenario`].
pub const CAP_BND_CTX_SPLIT: CapabilityId = CapabilityId::const_new::<520>();
/// Branch A producing 127 items for the exact-256 `Composite` join.
pub const CAP_BND_CTX_FILL_A: CapabilityId = CapabilityId::const_new::<521>();
/// Branch B producing 128 items for the exact-256 `Composite` join.
pub const CAP_BND_CTX_FILL_B: CapabilityId = CapabilityId::const_new::<522>();
/// Main step inside the exact-256 `Composite` join (zero delta, stays at 256).
pub const CAP_BND_CTX_COMP_MAIN: CapabilityId = CapabilityId::const_new::<523>();
/// Side step inside the exact-256 `Composite` join attempting `+1` (`257 > 256` -> `ValidationRejected`).
pub const CAP_BND_CTX_COMP_OVERFLOW_SIDE: CapabilityId = CapabilityId::const_new::<524>();
/// Branch C producing 127 items for the exact-256 atomic join.
pub const CAP_BND_CTX_FILL_C: CapabilityId = CapabilityId::const_new::<525>();
/// Branch D producing 128 items for the exact-256 atomic join.
pub const CAP_BND_CTX_FILL_D: CapabilityId = CapabilityId::const_new::<526>();
/// Atomic multi-input join operating at exact `MAX_CONTEXT_ITEMS = 256`.
pub const CAP_BND_CTX_ATOM_JOIN: CapabilityId = CapabilityId::const_new::<527>();
/// Root main finish transition for [`BoundaryCompositeOverflowScenario`] (proposes root splice).
pub const CAP_BND_OVF_ROOT_FINISH: CapabilityId = CapabilityId::const_new::<528>();
/// Capability inside the root splice in [`BoundaryCompositeOverflowScenario`].
pub const CAP_BND_OVF_ROOT_SPLICE: CapabilityId = CapabilityId::const_new::<529>();
/// Nested child fork transition in [`BoundaryCompositeOverflowScenario`].
pub const CAP_BND_OVF_L1_FORK: CapabilityId = CapabilityId::const_new::<530>();
/// Nested child side splicer transition racing with `CompositeEntryRejected` in the same child scope.
pub const CAP_BND_OVF_L1_SPLICER: CapabilityId = CapabilityId::const_new::<531>();
/// Capability inside the nested child splice in [`BoundaryCompositeOverflowScenario`].
pub const CAP_BND_OVF_L1_SPLICE_CHECK: CapabilityId = CapabilityId::const_new::<532>();
/// Unused child capability inside rejected overflowing composite transitions.
pub const CAP_BND_OVF_REJECTED_CHILD: CapabilityId = CapabilityId::const_new::<533>();

/// Exact deterministic root `exit` `Context` items produced by [`BoundaryCompositeOverflowScenario`].
pub const EXPECTED_COMPOSITE_OVERFLOW_CONTEXT: [&str; 5] =
    ["goal", "root-split", "l1-fork", "root-finish", "root-splice"];

const MAX_CRASHES_PER_RUN: usize = 20;

/// Which hard structural `WorkflowNet` ceiling [`BoundarySpliceRaceScenario`] targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpliceCeilingKind {
    /// Hammer concurrent `SpliceAdmitted` + `SpliceRejected(PlaceLimitExceeded)` near `MAX_PLACES`.
    MaxPlaces,
    /// Hammer concurrent `SpliceAdmitted` + `SpliceRejected(TransitionLimitExceeded)` near `MAX_TRANSITIONS`.
    MaxTransitions,
}

/// Deterministic summary produced by [`BoundarySpliceRaceScenario::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceRaceReport {
    /// Seed used for the run.
    pub seed: SimSeed,
    /// Ceiling kind targeted.
    pub ceiling: SpliceCeilingKind,
    /// Total ticks executed.
    pub ticks: usize,
    /// Total crashes recovered.
    pub crashes_recovered: usize,
    /// Total transient `EventLogStore` persistence faults recovered with intact store parity.
    pub store_faults_recovered: usize,
    /// Total `SpliceAdmitted` facts committed.
    pub splices_admitted: usize,
    /// Total `SpliceRejected` facts committed.
    pub splices_rejected: usize,
    /// Rejection reasons observed.
    pub rejection_reasons: Vec<SpliceRejectionReason>,
    /// Final root `WorkflowNet` place count at completion.
    pub final_place_count: usize,
    /// Final root `WorkflowNet` transition count at completion.
    pub final_transition_count: usize,
    /// Count of replay confluence trials passed.
    pub confluence_trials_passed: usize,
    /// Final context items at root `exit`.
    pub final_context_items: Vec<String>,
}

/// Scenario hammering concurrent `SpliceAdmitted` + `SpliceRejected` races near
/// `MAX_PLACES` and `MAX_TRANSITIONS`, followed by a smaller admissible splice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundarySpliceRaceScenario {
    capacity: Capacity,
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for BoundarySpliceRaceScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl BoundarySpliceRaceScenario {
    /// Construct a [`BoundarySpliceRaceScenario`] with capacity `4`, `8` confluence trials, and `4096` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { capacity: Capacity::const_new::<4>(), confluence_trials: 8, max_ticks: 4096 }
    }

    /// Override the number of replay confluence trials.
    #[inline]
    #[must_use]
    pub const fn with_confluence_trials(mut self, trials: usize) -> Self {
        self.confluence_trials = trials;
        self
    }

    /// Build the near-`MAX_PLACES` or near-`MAX_TRANSITIONS` workflow.
    #[must_use]
    pub fn build_workflow(
        ceiling: SpliceCeilingKind,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        match ceiling {
            SpliceCeilingKind::MaxPlaces => build_place_ceiling_workflow(),
            SpliceCeilingKind::MaxTransitions => build_transition_ceiling_workflow(),
        }
    }

    /// Run [`BoundarySpliceRaceScenario`] for `ceiling`, `seed`, and `profile`.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if execution, invariants, or causal replay confluence fail.
    pub fn run(
        &self,
        ceiling: SpliceCeilingKind,
        seed: SimSeed,
        profile: FaultProfile,
    ) -> Result<SpliceRaceReport, SimError> {
        let workflow =
            Self::build_workflow(ceiling).ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
        let catalog = InMemoryPatternCatalog::new();
        let worker = build_splice_race_worker(ceiling, seed, profile)?;
        let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();

        let mut coord = Coordinator::new(
            FaultyEventLogStore::new(
                SimSeed(seed.as_u64() ^ 0x61c8_8646_80b5_83eb),
                profile.store_fault_pct,
            ),
            catalog.clone(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(self.capacity, CausalFifoRanker),
            ContextStore::new(),
        );
        let mut counters = RunCounters::default();
        start_session_with_retries(
            &mut coord,
            SessionId::const_new::<1>(),
            workflow,
            initial_context,
            GuardTag::const_new::<1>(),
            self.capacity,
            &mut counters.store_faults,
        )?;

        let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0x3c6e_f372_fe94_f82b);

        while counters.ticks < self.max_ticks {
            let Some(outcome) = step_tick_with_store_parity(
                &mut coord,
                self.capacity,
                &mut counters.ticks,
                &mut counters.store_faults,
            )?
            else {
                continue;
            };

            match outcome {
                TickOutcome::Completed(exit_tokens) => {
                    return self.finalize_report(ceiling, seed, counters, &coord, &exit_tokens);
                }
                TickOutcome::Progressed(_) => {
                    drain_pending_sim_retries(
                        &mut coord,
                        self.capacity,
                        &mut counters.store_faults,
                    )?;
                    if coord.worker().has_pending_work()
                        && driver_rng.chance_percent(profile.reorder_pct.as_u8() / 2)
                    {
                        let _ = coord.worker_mut().step_delivery();
                    }
                }
                TickOutcome::ReportRefused { .. } => {}
                TickOutcome::Blocked(_) | TickOutcome::Idle => {
                    if !coord.worker().has_pending_work() {
                        return Err(SimError::SessionDidNotComplete(outcome.kind()));
                    }
                    let _ = coord.worker_mut().step_delivery();
                }
                TickOutcome::Stuck(_) => {
                    return Err(SimError::SessionDidNotComplete(TickKind::Stuck));
                }
            }

            if counters.crashes < MAX_CRASHES_PER_RUN
                && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
            {
                coord = crash_and_recover_coord(
                    coord,
                    catalog.clone(),
                    self.capacity,
                    self.confluence_trials > 0,
                    driver_rng.next_u64(),
                )?;
                counters.crashes += 1;
            }
        }

        Err(SimError::TickBudgetExceeded { limit: self.max_ticks })
    }

    fn finalize_report(
        &self,
        ceiling: SpliceCeilingKind,
        seed: SimSeed,
        counters: RunCounters,
        coord: &SimBoundaryCoord,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<SpliceRaceReport, SimError> {
        let snapshot = coord
            .store()
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
        let confluence = verify_replay_confluence(
            &snapshot,
            seed.as_u64() ^ 0xa54f_f53a_5f1d_36f1,
            self.confluence_trials,
        )
        .map_err(SimError::Oracle)?;
        let mut splices_admitted = 0usize;
        let mut splices_rejected = 0usize;
        let mut rejection_reasons = Vec::new();
        for accepted in &snapshot.accepted {
            match accepted.payload() {
                Fact::SpliceAdmitted { .. } => splices_admitted += 1,
                Fact::SpliceRejected { reason, .. } => {
                    splices_rejected += 1;
                    rejection_reasons.push(*reason);
                }
                _ => {}
            }
        }
        let final_wf = coord.view().scope_workflow(ROOT_SCOPE_ID);
        let final_place_count = final_wf.map_or(0, |wf| wf.net().places().len());
        let final_transition_count = final_wf.map_or(0, |wf| wf.net().transitions().len());
        if final_place_count > MAX_PLACES || final_transition_count > MAX_TRANSITIONS {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "splice_ceiling_bounds",
            }));
        }
        let final_context_items = exit_tokens
            .first()
            .and_then(|tok| coord.contexts().get(*tok.data()))
            .map_or_default(|ctx| ctx.items().to_vec());
        Ok(SpliceRaceReport {
            seed,
            ceiling,
            ticks: counters.ticks,
            crashes_recovered: counters.crashes,
            store_faults_recovered: counters.store_faults,
            splices_admitted,
            splices_rejected,
            rejection_reasons,
            final_place_count,
            final_transition_count,
            confluence_trials_passed: confluence.trials_passed,
            final_context_items,
        })
    }
}

/// Deterministic summary produced by [`BoundaryLoopAndRetryChaosScenario::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopRetryChaosReport {
    /// Seed used for the run.
    pub seed: SimSeed,
    /// Total ticks executed.
    pub ticks: usize,
    /// Total crashes recovered.
    pub crashes_recovered: usize,
    /// Total transient `EventLogStore` persistence faults recovered with intact store parity.
    pub store_faults_recovered: usize,
    /// Count of loop iterations executed (each opening a fresh composite `ScopeInstance`).
    pub loop_iterations: usize,
    /// Total `JobRetried` facts committed (including length-4 retry chains).
    pub retries_executed: usize,
    /// Maximum retry chain length observed on a single `(ScopeInstanceId, TransitionId)`.
    pub max_retry_chain_len: usize,
    /// Count of invalid-phase `request_cancel` attempts cleanly refused (`Created`/`InDoubt`/`CancelObserved`/duplicate).
    pub invalid_cancels_refused: usize,
    /// Whether `CancelObserved -> FailureKind::TimedOut -> LateNotificationRecorded` completed.
    pub cancel_observed_timeout_verified: bool,
    /// Maximum `CausalDepth` observed across all accepted `Fact`s.
    pub max_causal_depth: u32,
    /// Total dynamic `SpliceAdmitted` facts across looped child scopes.
    pub splices_admitted: usize,
    /// Count of replay confluence trials passed.
    pub confluence_trials_passed: usize,
    /// Final context items at root `exit`.
    pub final_context_items: Vec<String>,
    /// Final [`ScopeRollup`] entries.
    pub scope_rollup: Vec<ScopeRollup>,
}

/// Scenario hammering `WorkflowNet` feedback cycles (`GuardTag` loop), repeated composite
/// invocations with concurrent `Terminal` splices, deep `CausalDepth` chains, length-4 retry
/// chains, all-phase `CancelRequested` probes, and `CancelObserved -> TimedOut`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundaryLoopAndRetryChaosScenario {
    capacity: Capacity,
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for BoundaryLoopAndRetryChaosScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl BoundaryLoopAndRetryChaosScenario {
    /// Construct a [`BoundaryLoopAndRetryChaosScenario`] with capacity `4`, `8` confluence trials, and `6144` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { capacity: Capacity::const_new::<4>(), confluence_trials: 8, max_ticks: 6144 }
    }

    /// Override the number of replay confluence trials.
    #[inline]
    #[must_use]
    pub const fn with_confluence_trials(mut self, trials: usize) -> Self {
        self.confluence_trials = trials;
        self
    }

    /// Build the cyclic `WorkflowNet` with a guarded feedback arc, looped composite, deep tail chain, and cancel side-branch.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let loop_child = build_loop_child_workflow()?;

        // Places:
        // 1: entry, 2: loop_head, 3: decide, 4: side_cancel, 5: term_cancel,
        // 6..=21: deep causal chain (16 sequential steps to exit=21).
        let mut places = Vec::with_capacity(21);
        for raw in 1u16..=21 {
            places.push(PlaceId::try_new(raw).ok()?);
        }
        let p_entry = PlaceId::const_new::<1>();
        let p_loop = PlaceId::const_new::<2>();
        let p_decide = PlaceId::const_new::<3>();
        let p_side_cancel = PlaceId::const_new::<4>();
        let p_term_cancel = PlaceId::const_new::<5>();
        let p_chain_start = PlaceId::const_new::<6>();
        let p_exit = PlaceId::const_new::<21>();

        let mut transitions = Vec::with_capacity(21);
        transitions.push(
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p_entry, None)],
                vec![p_loop, p_side_cancel],
                CAP_BND_LOOP_INIT,
            )
            .ok()?,
        );
        transitions.push(
            Transition::try_composite(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p_loop, None)],
                vec![p_decide],
                loop_child,
            )
            .ok()?,
        );
        transitions.push(
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p_decide, Some(TAG_BND_LOOP_AGAIN))],
                vec![p_loop],
                CAP_BND_LOOP_AGAIN,
            )
            .ok()?,
        );
        transitions.push(
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p_decide, Some(TAG_BND_LOOP_DONE))],
                vec![p_chain_start],
                CAP_BND_LOOP_DONE,
            )
            .ok()?,
        );
        transitions.push(
            Transition::try_atomic(
                TransitionId::const_new::<5>(),
                vec![InputPort::dependency(p_side_cancel, None)],
                vec![p_term_cancel],
                CAP_BND_LOOP_CANCEL_VICTIM,
            )
            .ok()?,
        );
        for step in 0u16..15 {
            let pin = PlaceId::try_new(6 + step).ok()?;
            let pout = PlaceId::try_new(7 + step).ok()?;
            let tid = TransitionId::try_new(6 + step).ok()?;
            transitions.push(
                Transition::try_atomic(
                    tid,
                    vec![InputPort::dependency(pin, None)],
                    vec![pout],
                    CAP_BND_LOOP_CHAIN,
                )
                .ok()?,
            );
        }

        let net = PetriNet::try_new(places, transitions).ok()?;
        WorkflowNet::try_new(net, p_entry, p_exit, vec![p_term_cancel]).ok()
    }

    /// Execute [`BoundaryLoopAndRetryChaosScenario`] under `seed` and `profile`.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if execution, invariants, or causal replay confluence fail.
    pub fn run(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
    ) -> Result<LoopRetryChaosReport, SimError> {
        let workflow =
            Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
        let catalog = InMemoryPatternCatalog::new();
        let worker = AdversarialLoopWorker::new(seed, profile);
        let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();

        let mut coord = Coordinator::new(
            FaultyEventLogStore::new(
                SimSeed(seed.as_u64() ^ 0x7a4d_2c1f_e983_b601),
                profile.store_fault_pct,
            ),
            catalog.clone(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(self.capacity, CausalFifoRanker),
            ContextStore::new(),
        );
        let mut counters = RunCounters::default();
        start_session_with_retries(
            &mut coord,
            SessionId::const_new::<1>(),
            workflow,
            initial_context,
            GuardTag::const_new::<1>(),
            self.capacity,
            &mut counters.store_faults,
        )?;

        let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0x510e_527f_ade6_82d1);
        let mut probes = LoopCancelProbes::default();
        let capacity = self.capacity;

        while counters.ticks < self.max_ticks {
            let Some(outcome) = step_tick_with_store_parity(
                &mut coord,
                capacity,
                &mut counters.ticks,
                &mut counters.store_faults,
            )?
            else {
                continue;
            };

            match outcome {
                TickOutcome::Completed(exit_tokens) => {
                    return self.finalize_loop_report(
                        seed,
                        counters,
                        probes.invalid_cancels_refused,
                        &coord,
                        &exit_tokens,
                    );
                }
                TickOutcome::Progressed(accepted) => {
                    let fact = accepted.payload().clone();
                    probes.handle_fact(&mut coord, &fact, capacity, &mut counters.store_faults)?;
                    drain_pending_loop_retries(&mut coord, capacity, &mut counters.store_faults)?;
                    if coord.worker().has_pending_work()
                        && driver_rng.chance_percent(profile.reorder_pct.as_u8() / 2)
                    {
                        coord.worker_mut().step_delivery();
                    }
                }
                TickOutcome::ReportRefused { .. } => {}
                TickOutcome::Blocked(_) | TickOutcome::Idle => {
                    if !coord.worker().has_pending_work() {
                        return Err(SimError::SessionDidNotComplete(outcome.kind()));
                    }
                    coord.worker_mut().step_delivery();
                }
                TickOutcome::Stuck(_) => {
                    return Err(SimError::SessionDidNotComplete(TickKind::Stuck));
                }
            }

            if counters.crashes < MAX_CRASHES_PER_RUN
                && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
            {
                coord = crash_and_recover_coord(
                    coord,
                    catalog.clone(),
                    capacity,
                    self.confluence_trials > 0,
                    driver_rng.next_u64(),
                )?;
                counters.crashes += 1;
            }
        }

        Err(SimError::TickBudgetExceeded { limit: self.max_ticks })
    }

    fn finalize_loop_report(
        &self,
        seed: SimSeed,
        counters: RunCounters,
        invalid_cancels_refused: usize,
        coord: &LoopCoordinator,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<LoopRetryChaosReport, SimError> {
        let snapshot = coord
            .store()
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
        let confluence = verify_replay_confluence(
            &snapshot,
            seed.as_u64() ^ 0x9b05_688c_2b3e_6c1f,
            self.confluence_trials,
        )
        .map_err(SimError::Oracle)?;

        let mut loop_iterations = 0usize;
        let mut retries_executed = 0usize;
        let mut splices_admitted = 0usize;
        let mut max_causal_depth = 0u32;
        let mut retry_parent: BTreeMap<JobId, JobId> = BTreeMap::new();
        let mut timed_out_cancelled_jobs: BTreeSet<JobId> = BTreeSet::new();
        let mut late_notified_jobs: BTreeSet<JobId> = BTreeSet::new();
        let mut cancel_acked_jobs: BTreeSet<JobId> = BTreeSet::new();

        for accepted in &snapshot.accepted {
            let depth = accepted.depth().as_u32();
            if depth > max_causal_depth {
                max_causal_depth = depth;
            }
            match accepted.payload() {
                Fact::CompositeEntered { .. } => loop_iterations += 1,
                Fact::JobRetried { superseded, replacement, .. } => {
                    retries_executed += 1;
                    let _ = retry_parent.insert(*replacement, *superseded);
                }
                Fact::SpliceAdmitted { .. } => splices_admitted += 1,
                Fact::CancelAcknowledged { job, .. } => {
                    let _ = cancel_acked_jobs.insert(*job);
                }
                Fact::JobFailed { job, reason: FailureKind::TimedOut, .. }
                    if cancel_acked_jobs.contains(job) =>
                {
                    let _ = timed_out_cancelled_jobs.insert(*job);
                }
                Fact::LateNotificationRecorded { job, .. } => {
                    let _ = late_notified_jobs.insert(*job);
                }
                _ => {}
            }
        }

        let mut max_retry_chain_len = 0usize;
        for &job in retry_parent.keys() {
            let mut len = 0usize;
            let mut cursor = job;
            while let Some(&prev) = retry_parent.get(&cursor) {
                len += 1;
                cursor = prev;
            }
            if len > max_retry_chain_len {
                max_retry_chain_len = len;
            }
        }

        let cancel_observed_timeout_verified =
            timed_out_cancelled_jobs.iter().any(|job| late_notified_jobs.contains(job));

        let final_context_items = exit_tokens
            .first()
            .and_then(|tok| coord.contexts().get(*tok.data()))
            .map_or_default(|ctx| ctx.items().to_vec());

        let scope_rollup = coord.view().scope_rollup();
        if scope_rollup.len() != 5
            || !scope_rollup.iter().all(|s| {
                s.output_state == ScopeOutputState::Returned
                    && s.drain_state == ScopeDrainState::Drained
                    && s.open_jobs == 0
            })
        {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "loop_retry_rollup",
            }));
        }

        Ok(LoopRetryChaosReport {
            seed,
            ticks: counters.ticks,
            crashes_recovered: counters.crashes,
            store_faults_recovered: counters.store_faults,
            loop_iterations,
            retries_executed,
            max_retry_chain_len,
            invalid_cancels_refused,
            cancel_observed_timeout_verified,
            max_causal_depth,
            splices_admitted,
            confluence_trials_passed: confluence.trials_passed,
            final_context_items,
            scope_rollup,
        })
    }
}

/// Deterministic summary produced by [`BoundaryContextJoinScenario::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextJoinBoundaryReport {
    /// Seed used for the run.
    pub seed: SimSeed,
    /// Total ticks executed.
    pub ticks: usize,
    /// Total crashes recovered.
    pub crashes_recovered: usize,
    /// Total transient `EventLogStore` persistence faults recovered with intact store parity.
    pub store_faults_recovered: usize,
    /// Exact item count carried by the root `exit` `Context` (must equal `MAX_CONTEXT_ITEMS`).
    pub final_context_len: usize,
    /// Count of `JobFailed { reason: FailureKind::ValidationRejected }` facts observed on the 257-item side overflow.
    pub overflow_validation_rejections: usize,
    /// Count of replay confluence trials passed.
    pub confluence_trials_passed: usize,
}

/// Scenario hammering both `Composite` and atomic multi-input fan-in joins at exact
/// `MAX_CONTEXT_ITEMS = 256` alongside a 257-item `Terminal` side-branch overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundaryContextJoinScenario {
    capacity: Capacity,
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for BoundaryContextJoinScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl BoundaryContextJoinScenario {
    /// Construct a [`BoundaryContextJoinScenario`] with capacity `4`, `8` confluence trials, and `2048` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { capacity: Capacity::const_new::<4>(), confluence_trials: 8, max_ticks: 2048 }
    }

    /// Override the number of replay confluence trials.
    #[inline]
    #[must_use]
    pub const fn with_confluence_trials(mut self, trials: usize) -> Self {
        self.confluence_trials = trials;
        self
    }

    /// Build the exact-256 `Composite` + atomic fan-in join `WorkflowNet`.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let c_p1 = PlaceId::const_new::<1>();
        let c_p2 = PlaceId::const_new::<2>();
        let c_p3 = PlaceId::const_new::<3>();
        let c_p4 = PlaceId::const_new::<4>();
        let c_main = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(c_p1, None)],
            vec![c_p2, c_p3],
            CAP_BND_CTX_COMP_MAIN,
        )
        .ok()?;
        let c_overflow = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(c_p3, None)],
            vec![c_p4],
            CAP_BND_CTX_COMP_OVERFLOW_SIDE,
        )
        .ok()?;
        let child_net =
            PetriNet::try_new(vec![c_p1, c_p2, c_p3, c_p4], vec![c_main, c_overflow]).ok()?;
        let child_wf = WorkflowNet::try_new(child_net, c_p1, c_p2, vec![c_p4]).ok()?;

        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let p7 = PlaceId::const_new::<7>();
        let p8 = PlaceId::const_new::<8>();
        let p9 = PlaceId::const_new::<9>();
        let p10 = PlaceId::const_new::<10>();
        let p11 = PlaceId::const_new::<11>();

        let t_split = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3, p6, p7],
            CAP_BND_CTX_SPLIT,
        )
        .ok()?;
        let t_fill_a = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CAP_BND_CTX_FILL_A,
        )
        .ok()?;
        let t_fill_b = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p5],
            CAP_BND_CTX_FILL_B,
        )
        .ok()?;
        let t_comp_join = Transition::try_composite(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
            vec![p10],
            child_wf,
        )
        .ok()?;
        let t_fill_c = Transition::try_atomic(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p6, None)],
            vec![p8],
            CAP_BND_CTX_FILL_C,
        )
        .ok()?;
        let t_fill_d = Transition::try_atomic(
            TransitionId::const_new::<6>(),
            vec![InputPort::dependency(p7, None)],
            vec![p9],
            CAP_BND_CTX_FILL_D,
        )
        .ok()?;
        let t_atom_join = Transition::try_atomic(
            TransitionId::const_new::<7>(),
            vec![InputPort::dependency(p8, None), InputPort::dependency(p9, None)],
            vec![p11],
            CAP_BND_CTX_ATOM_JOIN,
        )
        .ok()?;

        let net = PetriNet::try_new(
            vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10, p11],
            vec![t_split, t_fill_a, t_fill_b, t_comp_join, t_fill_c, t_fill_d, t_atom_join],
        )
        .ok()?;
        WorkflowNet::try_new(net, p1, p10, vec![p11]).ok()
    }

    /// Execute [`BoundaryContextJoinScenario`] under `seed` and `profile`.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if execution, invariants, or causal replay confluence fail.
    pub fn run(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
    ) -> Result<ContextJoinBoundaryReport, SimError> {
        let workflow =
            Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
        let catalog = InMemoryPatternCatalog::new();
        let worker = build_context_join_worker(seed, profile);

        let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
        let mut coord = Coordinator::new(
            FaultyEventLogStore::new(
                SimSeed(seed.as_u64() ^ 0x5c4b_91a2_37de_f041),
                profile.store_fault_pct,
            ),
            catalog.clone(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(self.capacity, CausalFifoRanker),
            ContextStore::new(),
        );
        let mut ticks = 0usize;
        let mut crashes_recovered = 0usize;
        let mut store_faults_recovered = 0usize;
        start_session_with_retries(
            &mut coord,
            SessionId::const_new::<1>(),
            workflow,
            initial_context,
            GuardTag::const_new::<1>(),
            self.capacity,
            &mut store_faults_recovered,
        )?;

        let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0x1f83_d9ab_fb41_bd6b);

        while ticks < self.max_ticks {
            let Some(outcome) = step_tick_with_store_parity(
                &mut coord,
                self.capacity,
                &mut ticks,
                &mut store_faults_recovered,
            )?
            else {
                continue;
            };

            match outcome {
                TickOutcome::Completed(exit_tokens) => {
                    return self.finalize_report(
                        seed,
                        ticks,
                        crashes_recovered,
                        store_faults_recovered,
                        &coord,
                        &exit_tokens,
                    );
                }
                TickOutcome::Progressed(_) => {
                    drain_pending_sim_retries(
                        &mut coord,
                        self.capacity,
                        &mut store_faults_recovered,
                    )?;
                    if coord.worker().has_pending_work()
                        && driver_rng.chance_percent(profile.reorder_pct.as_u8() / 2)
                    {
                        let _ = coord.worker_mut().step_delivery();
                    }
                }
                TickOutcome::ReportRefused { .. } => {}
                TickOutcome::Blocked(_) | TickOutcome::Idle => {
                    if !coord.worker().has_pending_work() {
                        return Err(SimError::SessionDidNotComplete(outcome.kind()));
                    }
                    let _ = coord.worker_mut().step_delivery();
                }
                TickOutcome::Stuck(_) => {
                    return Err(SimError::SessionDidNotComplete(TickKind::Stuck));
                }
            }

            if crashes_recovered < MAX_CRASHES_PER_RUN
                && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
            {
                coord = crash_and_recover_coord(
                    coord,
                    catalog.clone(),
                    self.capacity,
                    self.confluence_trials > 0,
                    driver_rng.next_u64(),
                )?;
                crashes_recovered += 1;
            }
        }

        Err(SimError::TickBudgetExceeded { limit: self.max_ticks })
    }

    fn finalize_report(
        &self,
        seed: SimSeed,
        ticks: usize,
        crashes_recovered: usize,
        store_faults_recovered: usize,
        coord: &SimBoundaryCoord,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<ContextJoinBoundaryReport, SimError> {
        let snapshot = coord
            .store()
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
        let confluence = verify_replay_confluence(
            &snapshot,
            seed.as_u64() ^ 0x5be0_cd19_137e_2179,
            self.confluence_trials,
        )
        .map_err(SimError::Oracle)?;
        let overflow_validation_rejections = snapshot
            .accepted
            .iter()
            .filter(|acc| {
                matches!(
                    acc.payload(),
                    Fact::JobFailed { reason: FailureKind::ValidationRejected, .. }
                )
            })
            .count();
        let final_context_len = exit_tokens
            .first()
            .and_then(|tok| coord.contexts().get(*tok.data()))
            .map_or(0, Context::len);
        if final_context_len != MAX_CONTEXT_ITEMS {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "exact_max_context_items",
            }));
        }
        Ok(ContextJoinBoundaryReport {
            seed,
            ticks,
            crashes_recovered,
            store_faults_recovered,
            final_context_len,
            overflow_validation_rejections,
            confluence_trials_passed: confluence.trials_passed,
        })
    }
}

/// Deterministic summary produced by [`BoundaryCompositeOverflowScenario::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositeOverflowReport {
    /// Seed used for the run.
    pub seed: SimSeed,
    /// Total ticks executed.
    pub ticks: usize,
    /// Total crashes recovered.
    pub crashes_recovered: usize,
    /// Total transient `EventLogStore` persistence faults recovered with intact store parity.
    pub store_faults_recovered: usize,
    /// Total `Fact::CompositeEntryRejected` facts admitted across root and child scopes.
    pub composite_entry_rejections: usize,
    /// Count of `Fact::CompositeEntryRejected` facts admitted in a child scope after `CompositeExited`.
    pub post_exit_composite_entry_rejections: usize,
    /// Total atomic `JobFailed { reason: FailureKind::ValidationRejected }` facts from overflowing fan-in joins.
    pub atomic_join_overflow_rejections: usize,
    /// Total dynamic `SpliceAdmitted` facts committed in the same scopes as `CompositeEntryRejected`.
    pub splices_admitted: usize,
    /// Count of replay confluence trials passed.
    pub confluence_trials_passed: usize,
    /// Final context items at root `exit`.
    pub final_context_items: Vec<String>,
    /// Final hierarchical [`ScopeRollup`] entries.
    pub scope_rollup: Vec<ScopeRollup>,
}

/// Regression chaos scenario exercising `Fact::CompositeEntryRejected` at both root and
/// nested child-scope depths alongside same-scope `SpliceAdmitted` and atomic fan-in overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundaryCompositeOverflowScenario {
    capacity: Capacity,
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for BoundaryCompositeOverflowScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl BoundaryCompositeOverflowScenario {
    /// Construct a [`BoundaryCompositeOverflowScenario`] with capacity `4`, `8` confluence trials, and `2048` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { capacity: Capacity::const_new::<4>(), confluence_trials: 8, max_ticks: 2048 }
    }

    /// Override the number of replay confluence trials.
    #[inline]
    #[must_use]
    pub const fn with_confluence_trials(mut self, trials: usize) -> Self {
        self.confluence_trials = trials;
        self
    }

    /// Build the 2-level workflow with overflowing composite joins at both root and child depths.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let l1_wf = build_overflow_l1_workflow()?;
        let rejected_child = sequence(vec![CAP_BND_OVF_REJECTED_CHILD]).ok()?;

        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let p7 = PlaceId::const_new::<7>();
        let p8 = PlaceId::const_new::<8>();
        let p9 = PlaceId::const_new::<9>();

        let transitions = vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3, p6],
                CAP_BND_CTX_SPLIT,
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CAP_BND_CTX_FILL_A,
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                CAP_BND_CTX_FILL_B,
            )
            .ok()?,
            Transition::try_composite(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                vec![p9],
                rejected_child,
            )
            .ok()?,
            Transition::try_composite(
                TransitionId::const_new::<5>(),
                vec![InputPort::dependency(p6, None)],
                vec![p7],
                l1_wf,
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<6>(),
                vec![InputPort::dependency(p7, None)],
                vec![p8],
                CAP_BND_OVF_ROOT_FINISH,
            )
            .ok()?,
        ];

        let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6, p7, p8, p9], transitions).ok()?;
        WorkflowNet::try_new(net, p1, p8, vec![p9]).ok()
    }

    /// Execute [`BoundaryCompositeOverflowScenario`] under `seed` and `profile`.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if execution, invariants, or 15-field causal replay confluence fail.
    pub fn run(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
    ) -> Result<CompositeOverflowReport, SimError> {
        let workflow =
            Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
        let catalog = InMemoryPatternCatalog::new();
        let worker = build_composite_overflow_worker(seed, profile)?;
        let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();

        let mut coord = Coordinator::new(
            FaultyEventLogStore::new(
                SimSeed(seed.as_u64() ^ 0x3b8c_51e4_a90d_7f25),
                profile.store_fault_pct,
            ),
            catalog.clone(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(self.capacity, CausalFifoRanker),
            ContextStore::new(),
        );
        let mut ticks = 0usize;
        let mut crashes_recovered = 0usize;
        let mut store_faults_recovered = 0usize;
        start_session_with_retries(
            &mut coord,
            SessionId::const_new::<1>(),
            workflow,
            initial_context,
            GuardTag::const_new::<1>(),
            self.capacity,
            &mut store_faults_recovered,
        )?;

        let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0x243f_6a88_85a3_08d3);

        while ticks < self.max_ticks {
            let Some(outcome) = step_tick_with_store_parity(
                &mut coord,
                self.capacity,
                &mut ticks,
                &mut store_faults_recovered,
            )?
            else {
                continue;
            };

            match outcome {
                TickOutcome::Completed(exit_tokens) => {
                    return self.finalize_report(
                        seed,
                        ticks,
                        crashes_recovered,
                        store_faults_recovered,
                        &coord,
                        &exit_tokens,
                    );
                }
                TickOutcome::Progressed(_) => {
                    drain_pending_sim_retries(
                        &mut coord,
                        self.capacity,
                        &mut store_faults_recovered,
                    )?;
                    if coord.worker().has_pending_work()
                        && driver_rng.chance_percent(profile.reorder_pct.as_u8() / 2)
                    {
                        let _ = coord.worker_mut().step_delivery();
                    }
                }
                TickOutcome::ReportRefused { .. } => {}
                TickOutcome::Blocked(_) | TickOutcome::Idle => {
                    if !coord.worker().has_pending_work() {
                        return Err(SimError::SessionDidNotComplete(outcome.kind()));
                    }
                    let _ = coord.worker_mut().step_delivery();
                }
                TickOutcome::Stuck(_) => {
                    return Err(SimError::SessionDidNotComplete(TickKind::Stuck));
                }
            }

            if crashes_recovered < MAX_CRASHES_PER_RUN
                && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
            {
                coord = crash_and_recover_coord(
                    coord,
                    catalog.clone(),
                    self.capacity,
                    self.confluence_trials > 0,
                    driver_rng.next_u64(),
                )?;
                crashes_recovered += 1;
            }
        }

        Err(SimError::TickBudgetExceeded { limit: self.max_ticks })
    }

    fn finalize_report(
        &self,
        seed: SimSeed,
        ticks: usize,
        crashes_recovered: usize,
        store_faults_recovered: usize,
        coord: &SimBoundaryCoord,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<CompositeOverflowReport, SimError> {
        let snapshot = coord
            .store()
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
        let confluence = verify_replay_confluence(
            &snapshot,
            seed.as_u64() ^ 0x1319_8a2e_0370_7344,
            self.confluence_trials,
        )
        .map_err(SimError::Oracle)?;

        let mut exited_scopes: BTreeSet<ScopeInstanceId> = BTreeSet::new();
        let mut composite_entry_rejections = 0usize;
        let mut post_exit_composite_entry_rejections = 0usize;
        let mut atomic_join_overflow_rejections = 0usize;
        let mut splices_admitted = 0usize;

        for accepted in &snapshot.accepted {
            match accepted.payload() {
                Fact::CompositeExited { child_scope, .. } => {
                    let _ = exited_scopes.insert(*child_scope);
                }
                Fact::CompositeEntryRejected {
                    parent_scope,
                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                    ..
                } => {
                    composite_entry_rejections += 1;
                    if exited_scopes.contains(parent_scope) {
                        post_exit_composite_entry_rejections += 1;
                    }
                }
                Fact::JobFailed { reason: FailureKind::ValidationRejected, .. } => {
                    atomic_join_overflow_rejections += 1;
                }
                Fact::SpliceAdmitted { .. } => splices_admitted += 1,
                _ => {}
            }
        }

        let scope_rollup = coord.view().scope_rollup();
        if scope_rollup.len() != 2
            || scope_rollup[0].scope_id != ROOT_SCOPE_ID
            || !scope_rollup.iter().all(|s| {
                s.output_state == ScopeOutputState::Returned
                    && s.drain_state == ScopeDrainState::Drained
                    && s.open_jobs == 0
            })
        {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "composite_overflow_rollup",
            }));
        }

        let final_context_items = exit_tokens
            .first()
            .and_then(|tok| coord.contexts().get(*tok.data()))
            .map_or_default(|ctx| ctx.items().to_vec());

        Ok(CompositeOverflowReport {
            seed,
            ticks,
            crashes_recovered,
            store_faults_recovered,
            composite_entry_rejections,
            post_exit_composite_entry_rejections,
            atomic_join_overflow_rejections,
            splices_admitted,
            confluence_trials_passed: confluence.trials_passed,
            final_context_items,
            scope_rollup,
        })
    }
}

/// Run [`BoundaryCompositeOverflowScenario`] for a single seed and profile.
///
/// # Errors
///
/// Returns [`SimError`] if execution, invariants, or replay confluence fail.
pub fn run_boundary_composite_overflow_scenario(
    seed: u64,
    profile: FaultProfile,
) -> Result<CompositeOverflowReport, SimError> {
    BoundaryCompositeOverflowScenario::new().run(SimSeed(seed), profile)
}

/// Run [`BoundarySpliceRaceScenario`] for a single ceiling, seed, and profile.
///
/// # Errors
///
/// Returns [`SimError`] if execution, invariants, or replay confluence fail.
pub fn run_boundary_splice_race_scenario(
    ceiling: SpliceCeilingKind,
    seed: u64,
    profile: FaultProfile,
) -> Result<SpliceRaceReport, SimError> {
    BoundarySpliceRaceScenario::new().run(ceiling, SimSeed(seed), profile)
}

/// Run [`BoundaryLoopAndRetryChaosScenario`] for a single seed and profile.
///
/// # Errors
///
/// Returns [`SimError`] if execution, invariants, or replay confluence fail.
pub fn run_boundary_loop_retry_scenario(
    seed: u64,
    profile: FaultProfile,
) -> Result<LoopRetryChaosReport, SimError> {
    BoundaryLoopAndRetryChaosScenario::new().run(SimSeed(seed), profile)
}

/// Run [`BoundaryContextJoinScenario`] for a single seed and profile.
///
/// # Errors
///
/// Returns [`SimError`] if execution, invariants, or replay confluence fail.
pub fn run_boundary_context_join_scenario(
    seed: u64,
    profile: FaultProfile,
) -> Result<ContextJoinBoundaryReport, SimError> {
    BoundaryContextJoinScenario::new().run(SimSeed(seed), profile)
}

type GenericBoundaryCoord<W> = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    W,
    DeterministicEnv,
    CausalFifoRanker,
>;

type SimBoundaryCoord = GenericBoundaryCoord<SimWorker>;

type LoopCoordinator = GenericBoundaryCoord<AdversarialLoopWorker>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CancelProbeKind {
    Created,
    InDoubt,
    CancelObserved,
    Duplicate,
}

#[derive(Default)]
struct LoopCancelProbes {
    invalid_cancels_refused: usize,
    probed: BTreeSet<CancelProbeKind>,
    cancel_victim_requested: BTreeSet<JobId>,
    direct_evidence_probed: bool,
}

impl LoopCancelProbes {
    fn handle_fact(
        &mut self,
        coord: &mut LoopCoordinator,
        fact: &Fact,
        capacity: Capacity,
        store_faults_recovered: &mut usize,
    ) -> Result<(), SimError> {
        match fact {
            Fact::JobCreated { job, .. } if self.probed.insert(CancelProbeKind::Created) => {
                assert_cancel_refused(
                    coord,
                    *job,
                    capacity,
                    &mut self.invalid_cancels_refused,
                    store_faults_recovered,
                )?;
            }
            Fact::JobInDoubt { job, .. } if self.probed.insert(CancelProbeKind::InDoubt) => {
                assert_cancel_refused(
                    coord,
                    *job,
                    capacity,
                    &mut self.invalid_cancels_refused,
                    store_faults_recovered,
                )?;
                // Owned InDoubt jobs must refuse direct retry evidence with WorkerStillOwnsJob.
                if coord.worker().job_ownership(*job).is_owned() {
                    let probe = coord.record_retry_evidence(
                        *job,
                        RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<7001>()),
                    );
                    if probe != Err(RuntimeError::WorkerStillOwnsJob(*job)) {
                        return Err(SimError::Oracle(OracleError::StateMismatch {
                            field: "owned_in_doubt_forbids_retry_evidence",
                        }));
                    }
                }
                check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
                check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
            }
            Fact::RetryEvidenceRecorded { job, .. }
                if !self.direct_evidence_probed
                    && !coord.worker().job_ownership(*job).is_owned()
                    && coord.view().job(*job).is_some_and(|rec| rec.phase == JobPhase::InDoubt) =>
            {
                self.direct_evidence_probed = true;
                // Exercise Coordinator::record_retry_evidence directly under store faults once unowned.
                drop(retry_store_write(
                    coord,
                    |c| {
                        c.record_retry_evidence(
                            *job,
                            RetrySafetyEvidence::explicit_policy(
                                RetryWitnessId::const_new::<7001>(),
                            ),
                        )
                    },
                    |c| {
                        check_step_invariants(&c.view(), capacity)?;
                        check_store_parity(&c.view(), c.store())
                    },
                    store_faults_recovered,
                )?);
                check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
                check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
            }
            Fact::JobRunning { job, .. } => {
                let is_victim = coord
                    .view()
                    .job(*job)
                    .is_some_and(|rec| rec.capability == CAP_BND_LOOP_CANCEL_VICTIM);
                if is_victim && self.cancel_victim_requested.insert(*job) {
                    drop(retry_store_write(
                        coord,
                        |c| c.request_cancel(*job),
                        |c| {
                            check_step_invariants(&c.view(), capacity)?;
                            check_store_parity(&c.view(), c.store())
                        },
                        store_faults_recovered,
                    )?);
                    check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
                    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
                    if self.probed.insert(CancelProbeKind::Duplicate) {
                        assert_cancel_refused(
                            coord,
                            *job,
                            capacity,
                            &mut self.invalid_cancels_refused,
                            store_faults_recovered,
                        )?;
                    }
                }
            }
            Fact::CancelAcknowledged { job, .. }
                if self.probed.insert(CancelProbeKind::CancelObserved) =>
            {
                assert_cancel_refused(
                    coord,
                    *job,
                    capacity,
                    &mut self.invalid_cancels_refused,
                    store_faults_recovered,
                )?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RunCounters {
    ticks: usize,
    crashes: usize,
    store_faults: usize,
}

fn drain_pending_loop_retries(
    coord: &mut LoopCoordinator,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    while let Some((superseded, evidence_event)) = find_pending_retry(coord.view()) {
        drop(retry_store_write(
            coord,
            |c| c.retry_job(superseded, evidence_event),
            |c| {
                check_step_invariants(&c.view(), capacity)?;
                check_store_parity(&c.view(), c.store())
            },
            store_faults_recovered,
        )?);
        coord.worker_mut().notify_job_retried(superseded);
        check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
        check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
    }
    Ok(())
}

fn drain_pending_sim_retries(
    coord: &mut SimBoundaryCoord,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    while let Some((superseded, evidence_event)) = find_pending_retry(coord.view()) {
        drop(retry_store_write(
            coord,
            |c| c.retry_job(superseded, evidence_event),
            |c| {
                check_step_invariants(&c.view(), capacity)?;
                check_store_parity(&c.view(), c.store())
            },
            store_faults_recovered,
        )?);
        coord.worker_mut().notify_job_retried(superseded);
        check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
        check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
    }
    Ok(())
}

fn crash_and_recover_coord<W: WorkerPort<String> + Clone>(
    coord: GenericBoundaryCoord<W>,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: Capacity,
    check_confluence: bool,
    confluence_seed: u64,
) -> Result<GenericBoundaryCoord<W>, SimError> {
    let durable_store = coord.store().clone();
    let durable_contexts = coord.contexts().clone();
    let surviving_worker = coord.worker().clone();
    drop(coord);
    if check_confluence {
        let snapshot = durable_store
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
        drop(verify_replay_confluence(&snapshot, confluence_seed, 2).map_err(SimError::Oracle)?);
    }
    let recovered = Coordinator::recover(
        durable_store,
        catalog,
        surviving_worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        durable_contexts,
    )
    .map_err(SimError::Runtime)?;
    check_step_invariants(&recovered.view(), capacity).map_err(SimError::Oracle)?;
    check_store_parity(&recovered.view(), recovered.store()).map_err(SimError::Oracle)?;
    Ok(recovered)
}

fn build_overflow_l1_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let rejected_child = sequence(vec![CAP_BND_OVF_REJECTED_CHILD]).ok()?;
    let mut places = Vec::with_capacity(14);
    for raw in 1u16..=14 {
        places.push(PlaceId::try_new(raw).ok()?);
    }
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();
    let p9 = PlaceId::const_new::<9>();
    let p10 = PlaceId::const_new::<10>();
    let p11 = PlaceId::const_new::<11>();
    let p12 = PlaceId::const_new::<12>();
    let p13 = PlaceId::const_new::<13>();
    let p14 = PlaceId::const_new::<14>();

    // L1 fork writes directly to exit (p2) alongside:
    // - overflowing multi-input Composite join (p3/p4 -> p5/p6 -> T4 -> p7 Terminal),
    // - same-scope dynamic Splice branch (p8 -> T5 -> p9 Terminal),
    // - overflowing multi-input Atomic join (p10/p11 -> p12/p13 -> T8 -> p14 Terminal).
    let transitions = vec![
        Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3, p4, p8, p10, p11],
            CAP_BND_OVF_L1_FORK,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p3, None)],
            vec![p5],
            CAP_BND_CTX_FILL_A,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p4, None)],
            vec![p6],
            CAP_BND_CTX_FILL_B,
        )
        .ok()?,
        Transition::try_composite(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p5, None), InputPort::dependency(p6, None)],
            vec![p7],
            rejected_child,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p8, None)],
            vec![p9],
            CAP_BND_OVF_L1_SPLICER,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<6>(),
            vec![InputPort::dependency(p10, None)],
            vec![p12],
            CAP_BND_CTX_FILL_C,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<7>(),
            vec![InputPort::dependency(p11, None)],
            vec![p13],
            CAP_BND_CTX_FILL_D,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<8>(),
            vec![InputPort::dependency(p12, None), InputPort::dependency(p13, None)],
            vec![p14],
            CAP_BND_CTX_ATOM_JOIN,
        )
        .ok()?,
    ];

    let net = PetriNet::try_new(places, transitions).ok()?;
    WorkflowNet::try_new(net, p1, p2, vec![p7, p9, p14]).ok()
}

fn build_composite_overflow_worker(
    seed: SimSeed,
    profile: FaultProfile,
) -> Result<SimWorker, SimError> {
    let root_splice = sequence(vec![CAP_BND_OVF_ROOT_SPLICE])
        .map_err(|_| SimError::SessionDidNotComplete(TickKind::Idle))?;
    let l1_splice = sequence(vec![CAP_BND_OVF_L1_SPLICE_CHECK])
        .map_err(|_| SimError::SessionDidNotComplete(TickKind::Idle))?;

    let items_a: Vec<String> = (0..130).map(|i| format!("oa{i}")).collect();
    let items_b: Vec<String> = (0..130).map(|i| format!("ob{i}")).collect();
    let items_c: Vec<String> = (0..130).map(|i| format!("oc{i}")).collect();
    let items_d: Vec<String> = (0..130).map(|i| format!("od{i}")).collect();

    let mut worker = SimWorker::new(seed, profile);
    let _ = worker
        .register_capability(CAP_BND_CTX_SPLIT, CapabilityBehavior::ok("root-split"))
        .register_capability(
            CAP_BND_CTX_FILL_A,
            CapabilityBehavior { context_delta: items_a, ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_FILL_B,
            CapabilityBehavior { context_delta: items_b, ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_FILL_C,
            CapabilityBehavior { context_delta: items_c, ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_FILL_D,
            CapabilityBehavior { context_delta: items_d, ..CapabilityBehavior::ok("") },
        )
        .register_capability(CAP_BND_CTX_ATOM_JOIN, CapabilityBehavior::ok("atom-join"))
        .register_capability(CAP_BND_OVF_L1_FORK, CapabilityBehavior::ok("l1-fork"))
        .register_capability(
            CAP_BND_OVF_L1_SPLICER,
            CapabilityBehavior::ok("l1-splicer")
                .with_expansion(ExpansionProposal::Inline(l1_splice), true),
        )
        .register_capability(CAP_BND_OVF_L1_SPLICE_CHECK, CapabilityBehavior::ok("l1-splice"))
        .register_capability(
            CAP_BND_OVF_ROOT_FINISH,
            CapabilityBehavior::ok("root-finish")
                .with_expansion(ExpansionProposal::Inline(root_splice), true),
        )
        .register_capability(CAP_BND_OVF_ROOT_SPLICE, CapabilityBehavior::ok("root-splice"));
    Ok(worker)
}

fn build_context_join_worker(seed: SimSeed, profile: FaultProfile) -> SimWorker {
    let mut worker = SimWorker::new(seed, profile);
    let items_a: Vec<String> = (0..127).map(|i| format!("a{i}")).collect();
    let items_b: Vec<String> = (0..128).map(|i| format!("b{i}")).collect();
    let items_c: Vec<String> = (0..127).map(|i| format!("c{i}")).collect();
    let items_d: Vec<String> = (0..128).map(|i| format!("d{i}")).collect();

    let _ = worker
        .register_capability(
            CAP_BND_CTX_SPLIT,
            CapabilityBehavior { context_delta: Vec::new(), ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_FILL_A,
            CapabilityBehavior { context_delta: items_a, ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_FILL_B,
            CapabilityBehavior { context_delta: items_b, ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_COMP_MAIN,
            CapabilityBehavior { context_delta: Vec::new(), ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_COMP_OVERFLOW_SIDE,
            CapabilityBehavior::ok("overflow-257").isolated(),
        )
        .register_capability(
            CAP_BND_CTX_FILL_C,
            CapabilityBehavior { context_delta: items_c, ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_FILL_D,
            CapabilityBehavior { context_delta: items_d, ..CapabilityBehavior::ok("") },
        )
        .register_capability(
            CAP_BND_CTX_ATOM_JOIN,
            CapabilityBehavior { context_delta: Vec::new(), ..CapabilityBehavior::ok("") },
        );
    worker
}

fn assert_cancel_refused(
    coord: &mut LoopCoordinator,
    job: JobId,
    capacity: Capacity,
    counter: &mut usize,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    loop {
        match coord.request_cancel(job) {
            Err(RuntimeError::Store(StoreError::Backend(_))) => {
                *store_faults_recovered += 1;
                check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
                check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
            }
            Err(RuntimeError::Refused { refusal, .. }) => {
                if !matches!(
                    refusal,
                    symbiote_event_log::Refusal::DomainRejected(
                        KernelError::InvalidPhaseTransition { .. }
                            | KernelError::CancelAlreadyRequested(_)
                    )
                ) {
                    return Err(SimError::Oracle(OracleError::StateMismatch {
                        field: "unexpected_cancel_refusal",
                    }));
                }
                *counter += 1;
                check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
                check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
                return Ok(());
            }
            Ok(_) => {
                return Err(SimError::Oracle(OracleError::StateMismatch {
                    field: "invalid_cancel_unexpectedly_accepted",
                }));
            }
            Err(err) => return Err(SimError::Runtime(err)),
        }
    }
}

fn find_pending_retry(view: ExecutionView<'_>) -> Option<(JobId, EventId)> {
    for accepted in view.event_log().accepted() {
        if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload()
            && view
                .job(*job)
                .is_some_and(|rec| rec.phase == JobPhase::InDoubt && !rec.cancel_requested)
        {
            return Some((*job, accepted.id()));
        }
    }
    None
}

fn build_live_splice_transitions() -> Option<Vec<Transition<CapabilityId, GuardTag>>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_a = PlaceId::const_new::<2>();
    let p_b = PlaceId::const_new::<3>();
    let p_c0 = PlaceId::const_new::<4>();
    let p_c1 = PlaceId::const_new::<5>();
    let p_c2 = PlaceId::const_new::<6>();
    let p_exit = PlaceId::const_new::<7>();
    let p_term_a = PlaceId::const_new::<8>();
    let p_term_b = PlaceId::const_new::<9>();
    Some(vec![
        Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p_entry, None)],
            vec![p_a, p_b, p_c0],
            CAP_BND_SPLICE_START,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p_a, Some(GuardTag::const_new::<1>()))],
            vec![p_term_a],
            CAP_BND_SPLICE_RACE_A,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p_b, None)],
            vec![p_term_b],
            CAP_BND_SPLICE_RACE_B,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p_c0, None)],
            vec![p_c1],
            CAP_BND_SPLICE_WAIT_1,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p_c1, None)],
            vec![p_c2],
            CAP_BND_SPLICE_WAIT_2,
        )
        .ok()?,
        Transition::try_atomic(
            TransitionId::const_new::<6>(),
            vec![InputPort::dependency(p_c2, None)],
            vec![p_exit],
            CAP_BND_SPLICE_SMALL_C,
        )
        .ok()?,
    ])
}

const PLACE_CEILING_HEADROOM: usize = 36;
const TRANSITION_CEILING_HEADROOM: usize = 14;
const LIVE_SPLICE_PLACES: usize = 9;
const LIVE_SPLICE_TRANSITIONS: usize = 6;
const MAX_GUARD_TAG_RAW: usize = 1024;
const PLACE_PAD_FANOUT: usize = 64;

const _: () = {
    assert!(MAX_PLACES >= 64 && MAX_PLACES <= 4096);
    assert!(MAX_TRANSITIONS >= 64 && MAX_TRANSITIONS <= 4096);
    assert!(MAX_PLACES <= MAX_TRANSITIONS);
    assert!(
        (MAX_PLACES - PLACE_CEILING_HEADROOM - LIVE_SPLICE_PLACES).div_ceil(PLACE_PAD_FANOUT + 1)
            <= PLACE_PAD_FANOUT
    );
    assert!(
        MAX_TRANSITIONS - TRANSITION_CEILING_HEADROOM - LIVE_SPLICE_TRANSITIONS < MAX_GUARD_TAG_RAW
    );
};

fn build_place_ceiling_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    // 9 live places + 2-level fan-out dead-branch terminal padding = `MAX_PLACES - 36` places
    // with only O(MAX_PLACES / 64) transitions so replay and splice validation stay fast.
    let p_entry = PlaceId::const_new::<1>();
    let p_a = PlaceId::const_new::<2>();
    let p_exit = PlaceId::const_new::<7>();
    let p_term_a = PlaceId::const_new::<8>();
    let p_term_b = PlaceId::const_new::<9>();

    let total_places_usize = MAX_PLACES - PLACE_CEILING_HEADROOM;
    let total_places = u16::try_from(total_places_usize).ok()?;
    let pad_places = total_places_usize - LIVE_SPLICE_PLACES;
    let hub_count = pad_places.div_ceil(PLACE_PAD_FANOUT + 1);
    let term_pad_count = pad_places - hub_count;

    let mut places = Vec::with_capacity(total_places_usize);
    for raw in 1u16..=total_places {
        places.push(PlaceId::try_new(raw).ok()?);
    }

    let mut transitions = build_live_splice_transitions()?;
    let mut terminals = Vec::with_capacity(2 + term_pad_count);
    terminals.push(p_term_a);
    terminals.push(p_term_b);

    let hub_start = u16::try_from(LIVE_SPLICE_PLACES + 1).ok()?;
    let mut hub_places = Vec::with_capacity(hub_count);
    for offset in 0..hub_count {
        let raw = hub_start + u16::try_from(offset).ok()?;
        hub_places.push(PlaceId::try_new(raw).ok()?);
    }
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<7>(),
            vec![InputPort::dependency(p_a, Some(GuardTag::const_new::<99>()))],
            hub_places.clone(),
            CAP_BND_SPLICE_PAD,
        )
        .ok()?,
    );

    let mut next_term_raw = hub_start + u16::try_from(hub_count).ok()?;
    let base_per_hub = term_pad_count / hub_count;
    let extra_hubs = term_pad_count % hub_count;
    for (idx, &hub) in hub_places.iter().enumerate() {
        let count = base_per_hub + usize::from(idx < extra_hubs);
        let mut outs = Vec::with_capacity(count);
        for _ in 0..count {
            let term = PlaceId::try_new(next_term_raw).ok()?;
            next_term_raw += 1;
            outs.push(term);
            terminals.push(term);
        }
        let tid = TransitionId::try_new(8 + u16::try_from(idx).ok()?).ok()?;
        transitions.push(
            Transition::try_atomic(
                tid,
                vec![InputPort::dependency(hub, None)],
                outs,
                CAP_BND_SPLICE_PAD,
            )
            .ok()?,
        );
    }

    let net = PetriNet::try_new(places, transitions).ok()?;
    WorkflowNet::try_new(net, p_entry, p_exit, terminals).ok()
}

fn build_transition_ceiling_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    // 9 places + `MAX_TRANSITIONS - 14` transitions (6 live + distinct-guard parallel padding transitions p_a -> p_exit).
    let p_entry = PlaceId::const_new::<1>();
    let p_a = PlaceId::const_new::<2>();
    let p_b = PlaceId::const_new::<3>();
    let p_c0 = PlaceId::const_new::<4>();
    let p_c1 = PlaceId::const_new::<5>();
    let p_c2 = PlaceId::const_new::<6>();
    let p_exit = PlaceId::const_new::<7>();
    let p_term_a = PlaceId::const_new::<8>();
    let p_term_b = PlaceId::const_new::<9>();

    let total_transitions = MAX_TRANSITIONS - TRANSITION_CEILING_HEADROOM;
    let padding_count = u16::try_from(total_transitions - LIVE_SPLICE_TRANSITIONS).ok()?;

    let places = vec![p_entry, p_a, p_b, p_c0, p_c1, p_c2, p_exit, p_term_a, p_term_b];
    let mut transitions = Vec::with_capacity(total_transitions);
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p_entry, None)],
            vec![p_a, p_b, p_c0],
            CAP_BND_SPLICE_START,
        )
        .ok()?,
    );
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p_a, Some(GuardTag::const_new::<1>()))],
            vec![p_term_a],
            CAP_BND_SPLICE_RACE_A,
        )
        .ok()?,
    );
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p_b, None)],
            vec![p_term_b],
            CAP_BND_SPLICE_RACE_B,
        )
        .ok()?,
    );
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p_c0, None)],
            vec![p_c1],
            CAP_BND_SPLICE_WAIT_1,
        )
        .ok()?,
    );
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p_c1, None)],
            vec![p_c2],
            CAP_BND_SPLICE_WAIT_2,
        )
        .ok()?,
    );
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<6>(),
            vec![InputPort::dependency(p_c2, None)],
            vec![p_exit],
            CAP_BND_SPLICE_SMALL_C,
        )
        .ok()?,
    );

    for idx in 0u16..padding_count {
        let tid = TransitionId::try_new(7 + idx).ok()?;
        let guard = GuardTag::try_new(2 + idx).ok()?;
        transitions.push(
            Transition::try_atomic(
                tid,
                vec![InputPort::dependency(p_a, Some(guard))],
                vec![p_exit],
                CAP_BND_SPLICE_PAD,
            )
            .ok()?,
        );
    }

    let net = PetriNet::try_new(places, transitions).ok()?;
    WorkflowNet::try_new(net, p_entry, p_exit, vec![p_term_a, p_term_b]).ok()
}

fn build_splice_race_worker(
    ceiling: SpliceCeilingKind,
    seed: SimSeed,
    profile: FaultProfile,
) -> Result<SimWorker, SimError> {
    let (a_len, b_len, c_len) = match ceiling {
        // Base `MAX_PLACES - 36`: +25 = MAX_PLACES - 11 <= MAX_PLACES; +20 would be MAX_PLACES + 9 (PlaceLimitExceeded); +8 = MAX_PLACES - 3 <= MAX_PLACES.
        // Transitions: 6 live + 1 fan-out root + hub_count + 25 + 8 << MAX_TRANSITIONS.
        SpliceCeilingKind::MaxPlaces => (25usize, 20usize, 8usize),
        // Base `MAX_TRANSITIONS - 14`: +12 = MAX_TRANSITIONS - 2 <= MAX_TRANSITIONS; +12 would be MAX_TRANSITIONS + 10 (TransitionLimitExceeded); +2 == MAX_TRANSITIONS.
        SpliceCeilingKind::MaxTransitions => (12usize, 12usize, 2usize),
    };
    let wf_a = sequence(vec![CAP_BND_SPLICE_BIG_STEP; a_len])
        .map_err(|_| SimError::SessionDidNotComplete(TickKind::Idle))?;
    let wf_b = sequence(vec![CAP_BND_SPLICE_BIG_STEP; b_len])
        .map_err(|_| SimError::SessionDidNotComplete(TickKind::Idle))?;
    let wf_c = sequence(vec![CAP_BND_SPLICE_SMALL_STEP; c_len])
        .map_err(|_| SimError::SessionDidNotComplete(TickKind::Idle))?;

    let mut worker = SimWorker::new(seed, profile);
    let _ = worker
        .register_capability(CAP_BND_SPLICE_START, CapabilityBehavior::ok("start"))
        .register_capability(
            CAP_BND_SPLICE_RACE_A,
            CapabilityBehavior::ok("race-a").with_expansion(ExpansionProposal::Inline(wf_a), true),
        )
        .register_capability(
            CAP_BND_SPLICE_RACE_B,
            CapabilityBehavior::ok("race-b").with_expansion(ExpansionProposal::Inline(wf_b), true),
        )
        .register_capability(CAP_BND_SPLICE_WAIT_1, CapabilityBehavior::ok("wait-1"))
        .register_capability(CAP_BND_SPLICE_WAIT_2, CapabilityBehavior::ok("wait-2"))
        .register_capability(
            CAP_BND_SPLICE_SMALL_C,
            CapabilityBehavior::ok("small-c").with_expansion(ExpansionProposal::Inline(wf_c), true),
        )
        .register_capability(CAP_BND_SPLICE_BIG_STEP, CapabilityBehavior::ok("big"))
        .register_capability(CAP_BND_SPLICE_SMALL_STEP, CapabilityBehavior::ok("small"));
    Ok(worker)
}

fn build_loop_child_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let t_main = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CAP_BND_LOOP_CHILD_MAIN,
    )
    .ok()?;
    let t_side = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        CAP_BND_LOOP_CHILD_SIDE,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t_main, t_side]).ok()?;
    WorkflowNet::try_new(net, p1, p2, vec![p4]).ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoopJobPhase {
    Dispatched,
    InDoubt { will_retry: bool },
    AwaitingRetry,
    Running,
    CancelTimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoopInFlight {
    job: DispatchedJob<String>,
    phase: LoopJobPhase,
}

/// Custom adversarial worker supporting length-4 retry chains, loop-iteration counting,
/// post-exit child splices, and `CancelObserved -> TimedOut -> LateNotification`.
#[derive(Debug, Clone)]
struct AdversarialLoopWorker {
    rng: SimRng,
    profile: FaultProfile,
    session: symbiote_runtime::WorkerSessionSlot,
    in_flight: Vec<LoopInFlight>,
    ready_reports: VecDeque<WorkerReport<String>>,
    unacked_report: Option<WorkerReport<String>>,
    retry_counts: BTreeMap<(symbiote_kernel::ScopeInstanceId, TransitionId), usize>,
    forced_chain_done: bool,
    child_splices_done: BTreeSet<symbiote_kernel::ScopeInstanceId>,
    cancel_requested_jobs: BTreeSet<JobId>,
}

impl AdversarialLoopWorker {
    const fn new(seed: SimSeed, profile: FaultProfile) -> Self {
        Self {
            rng: SimRng::new(seed),
            profile,
            session: symbiote_runtime::WorkerSessionSlot::new(),
            in_flight: Vec::new(),
            ready_reports: VecDeque::new(),
            unacked_report: None,
            retry_counts: BTreeMap::new(),
            forced_chain_done: false,
            child_splices_done: BTreeSet::new(),
            cancel_requested_jobs: BTreeSet::new(),
        }
    }

    fn has_pending_work(&self) -> bool {
        self.unacked_report.is_some()
            || !self.ready_reports.is_empty()
            || !self.in_flight.is_empty()
    }

    fn notify_job_retried(&mut self, superseded: JobId) {
        self.in_flight.retain(|entry| entry.job.job_id != superseded);
        self.ready_reports.push_back(WorkerReport::LateNotification {
            job: superseded,
            detail: format!("late report from superseded retry job {}", superseded.as_u64()),
        });
    }

    fn step_delivery(&mut self) {
        let staged = core::mem::take(&mut self.in_flight);
        let mut next_in_flight = Vec::with_capacity(staged.len());
        let mut batches: Vec<Vec<WorkerReport<String>>> = Vec::new();

        for mut entry in staged {
            let job_id = entry.job.job_id;
            match entry.phase {
                LoopJobPhase::Dispatched => {
                    let cap = *entry.job.input.capability();
                    let key = (entry.job.scope, entry.job.transition);
                    let retries_so_far = self.retry_counts.get(&key).copied().unwrap_or(0);
                    // Force a deterministic length-4 retry chain on CAP_BND_LOOP_INIT so every
                    // seed hammers deep JobRetried chains + 4 late notifications + recovery.
                    let force_retry = cap == CAP_BND_LOOP_INIT && retries_so_far < 4;
                    let random_in_doubt = cap != CAP_BND_LOOP_CANCEL_VICTIM
                        && self.rng.chance_percent(self.profile.in_doubt_pct.as_u8());
                    if force_retry {
                        let _ = self.retry_counts.insert(key, retries_so_far + 1);
                        if retries_so_far == 3 {
                            self.forced_chain_done = true;
                        }
                        entry.phase = LoopJobPhase::InDoubt { will_retry: true };
                        batches.push(vec![WorkerReport::InDoubt { job: job_id }]);
                    } else if random_in_doubt {
                        let will_retry = retries_so_far < 3 && self.rng.chance_percent(45);
                        if will_retry {
                            let _ = self.retry_counts.insert(key, retries_so_far + 1);
                        }
                        entry.phase = LoopJobPhase::InDoubt { will_retry };
                        batches.push(vec![WorkerReport::InDoubt { job: job_id }]);
                    } else {
                        entry.phase = if self.cancel_requested_jobs.contains(&job_id) {
                            LoopJobPhase::CancelTimedOut
                        } else {
                            LoopJobPhase::Running
                        };
                        batches.push(vec![WorkerReport::Started { job: job_id }]);
                    }
                    next_in_flight.push(entry);
                }
                LoopJobPhase::InDoubt { will_retry: false } => {
                    entry.phase = if self.cancel_requested_jobs.contains(&job_id) {
                        LoopJobPhase::CancelTimedOut
                    } else {
                        LoopJobPhase::Running
                    };
                    batches.push(vec![WorkerReport::Reconciled { job: job_id }]);
                    next_in_flight.push(entry);
                }
                LoopJobPhase::InDoubt { will_retry: true } => {
                    if self.cancel_requested_jobs.contains(&job_id) {
                        entry.phase = LoopJobPhase::CancelTimedOut;
                        batches.push(vec![WorkerReport::Reconciled { job: job_id }]);
                        next_in_flight.push(entry);
                        continue;
                    }
                    entry.phase = LoopJobPhase::AwaitingRetry;
                    batches.push(vec![WorkerReport::RetryEvidence {
                        job: job_id,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::try_new(job_id.as_u64())
                                .unwrap_or(RetryWitnessId::const_new::<1>()),
                        ),
                    }]);
                    next_in_flight.push(entry);
                }
                LoopJobPhase::AwaitingRetry => {
                    next_in_flight.push(entry);
                }
                LoopJobPhase::Running => {
                    // Hold CAP_BND_LOOP_CANCEL_VICTIM open in Running until Coordinator issues
                    // request_cancel so every seed deterministically exercises CancelObserved -> TimedOut.
                    if *entry.job.input.capability() == CAP_BND_LOOP_CANCEL_VICTIM {
                        next_in_flight.push(entry);
                    } else {
                        let report = self.build_success(&entry.job);
                        batches.push(vec![report]);
                    }
                }
                LoopJobPhase::CancelTimedOut => {
                    // Deliver CancelAcknowledged -> stale Succeeded (refused!) -> Failed(TimedOut)
                    // -> LateNotification (accepted on Failed!).
                    let stale_success = self.build_success(&entry.job);
                    batches.push(vec![
                        WorkerReport::CancelAcknowledged { job: job_id },
                        stale_success,
                        WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut },
                        WorkerReport::LateNotification {
                            job: job_id,
                            detail: format!(
                                "late notice after cancel-observed timeout {}",
                                job_id.as_u64()
                            ),
                        },
                    ]);
                }
            }
        }

        self.in_flight = next_in_flight;
        if batches.len() > 1 && self.rng.chance_percent(self.profile.reorder_pct.as_u8()) {
            self.rng.shuffle(&mut batches);
        }
        for batch in batches {
            self.ready_reports.extend(batch);
        }
    }

    fn build_success(&mut self, dispatched: &DispatchedJob<String>) -> WorkerReport<String> {
        let cap = *dispatched.input.capability();
        let items = dispatched.input.context().items();

        let (outcome, delta, expansion) = if cap == CAP_BND_LOOP_INIT {
            (GuardTag::const_new::<1>(), vec!["init".to_owned()], None)
        } else if cap == CAP_BND_LOOP_CHILD_MAIN {
            let iter_count = items.iter().filter(|s| *s == "iter").count();
            let tag = if iter_count < 3 { TAG_BND_LOOP_AGAIN } else { TAG_BND_LOOP_DONE };
            (tag, vec!["iter".to_owned()], None)
        } else if cap == CAP_BND_LOOP_CHILD_SIDE {
            let exp = if self.child_splices_done.insert(dispatched.scope) {
                sequence(vec![CAP_BND_LOOP_CHILD_SPLICE]).ok().map(ExpansionProposal::Inline)
            } else {
                None
            };
            (GuardTag::const_new::<1>(), vec!["child-side".to_owned()], exp)
        } else if cap == CAP_BND_LOOP_CHILD_SPLICE {
            (GuardTag::const_new::<1>(), vec!["child-splice".to_owned()], None)
        } else if cap == CAP_BND_LOOP_AGAIN {
            (GuardTag::const_new::<1>(), vec!["again".to_owned()], None)
        } else if cap == CAP_BND_LOOP_DONE {
            (GuardTag::const_new::<1>(), vec!["done".to_owned()], None)
        } else if cap == CAP_BND_LOOP_CHAIN {
            (GuardTag::const_new::<1>(), vec!["step".to_owned()], None)
        } else {
            (GuardTag::const_new::<1>(), vec!["victim".to_owned()], None)
        };

        WorkerReport::Succeeded { job: dispatched.job_id, outcome, context_delta: delta, expansion }
    }
}

impl WorkerPort<String> for AdversarialLoopWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.in_flight.push(LoopInFlight { job, phase: LoopJobPhase::Dispatched });
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId) {
        let _ = self.cancel_requested_jobs.insert(job);
        for entry in &mut self.in_flight {
            if entry.job.job_id == job {
                if entry.phase == LoopJobPhase::Running {
                    entry.phase = LoopJobPhase::CancelTimedOut;
                } else if entry.phase == (LoopJobPhase::InDoubt { will_retry: true }) {
                    entry.phase = LoopJobPhase::InDoubt { will_retry: false };
                }
            }
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.take() {
            return Some(report);
        }
        self.ready_reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.as_ref() {
            return Some(report.clone());
        }
        let next = self.ready_reports.pop_front()?;
        self.unacked_report = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job) {
            self.unacked_report = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked_report.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job)
            || self.ready_reports.iter().any(|report| report.job_id() == job)
            || self
                .in_flight
                .iter()
                .any(|entry| entry.job.job_id == job && entry.phase != LoopJobPhase::AwaitingRetry)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        if self.has_pending_work()
            || !self.retry_counts.is_empty()
            || self.forced_chain_done
            || !self.child_splices_done.is_empty()
            || !self.cancel_requested_jobs.is_empty()
        {
            symbiote_runtime::WorkerRetentionState::RetainingWork
        } else {
            symbiote_runtime::WorkerRetentionState::Clean
        }
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, retention)
    }
}

#[cfg(test)]
mod tests {
    use symbiote_context::MAX_CONTEXT_ITEMS;
    use symbiote_kernel::SpliceRejectionReason;
    use symbiote_petri::{MAX_PLACES, MAX_TRANSITIONS};

    use super::{
        BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
        BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario,
        EXPECTED_COMPOSITE_OVERFLOW_CONTEXT, SpliceCeilingKind,
        run_boundary_composite_overflow_scenario, run_boundary_context_join_scenario,
        run_boundary_loop_retry_scenario, run_boundary_splice_race_scenario,
    };
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod boundary_splice_race_scenario {
        use super::*;

        #[test]
        fn max_places_race_rejects_overflow_and_admits_smaller_followup_splice() {
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;
            for seed in 1u64..=12 {
                let res = run_boundary_splice_race_scenario(
                    SpliceCeilingKind::MaxPlaces,
                    seed,
                    FaultProfile::chaos(),
                );
                assert_eq!(
                    res.map(|rep| {
                        assert_eq!(rep.splices_admitted, 2);
                        assert_eq!(rep.splices_rejected, 1);
                        assert_eq!(
                            rep.rejection_reasons,
                            vec![SpliceRejectionReason::PlaceLimitExceeded]
                        );
                        assert!(rep.final_place_count <= MAX_PLACES);
                        assert!(rep.final_place_count >= MAX_PLACES - 8);
                        assert_eq!(
                            rep.final_context_items,
                            vec![
                                "goal", "start", "wait-1", "wait-2", "small-c", "small", "small",
                                "small", "small", "small", "small", "small", "small"
                            ]
                        );
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                    }),
                    Ok(())
                );
            }
            assert!(total_crashes > 0);
            assert!(total_store_faults > 0);
        }

        #[test]
        fn max_transitions_race_rejects_overflow_and_hits_exact_transition_ceiling() {
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;
            for seed in 1u64..=12 {
                let res = run_boundary_splice_race_scenario(
                    SpliceCeilingKind::MaxTransitions,
                    seed,
                    FaultProfile::chaos(),
                );
                assert_eq!(
                    res.map(|rep| {
                        assert_eq!(rep.splices_admitted, 2);
                        assert_eq!(rep.splices_rejected, 1);
                        assert_eq!(
                            rep.rejection_reasons,
                            vec![SpliceRejectionReason::TransitionLimitExceeded]
                        );
                        assert_eq!(rep.final_transition_count, MAX_TRANSITIONS);
                        assert_eq!(
                            rep.final_context_items,
                            vec!["goal", "start", "wait-1", "wait-2", "small-c", "small", "small"]
                        );
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                    }),
                    Ok(())
                );
            }
            assert!(total_crashes > 0);
            assert!(total_store_faults > 0);
        }
    }

    mod boundary_loop_and_retry_chaos_scenario {
        use super::*;

        #[test]
        fn cyclic_workflow_runs_four_iterations_length_4_retry_chain_and_all_phase_cancels() {
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;
            for seed in 1u64..=12 {
                let res = run_boundary_loop_retry_scenario(seed, FaultProfile::chaos());
                assert_eq!(
                    res.map(|rep| {
                        assert_eq!(rep.loop_iterations, 4);
                        assert_eq!(rep.splices_admitted, 4);
                        assert!(rep.max_retry_chain_len >= 4);
                        assert!(rep.invalid_cancels_refused >= 4);
                        assert!(rep.cancel_observed_timeout_verified);
                        assert!(rep.max_causal_depth >= 40);
                        assert_eq!(rep.scope_rollup.len(), 5);
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                    }),
                    Ok(())
                );
            }
            assert!(total_crashes > 0);
            assert!(total_store_faults > 0);
        }
    }

    mod boundary_context_join_scenario {
        use super::*;

        #[test]
        fn exact_256_composite_and_atomic_joins_complete_and_reject_257_side_overflow() {
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;
            let mut total_overflow_rejections = 0usize;
            for seed in 1u64..=12 {
                let res = run_boundary_context_join_scenario(seed, FaultProfile::chaos());
                assert_eq!(
                    res.map(|rep| {
                        assert_eq!(rep.final_context_len, MAX_CONTEXT_ITEMS);
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_overflow_rejections += rep.overflow_validation_rejections;
                    }),
                    Ok(())
                );
            }
            assert!(total_crashes > 0);
            assert!(total_store_faults > 0);
            assert!(total_overflow_rejections > 0);
        }

        #[test]
        fn composite_join_overflow_isolates_root_and_nested_terminal_branches_under_chaos() {
            let expected: Vec<String> =
                EXPECTED_COMPOSITE_OVERFLOW_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;
            let mut total_post_exit_rejections = 0usize;

            let clean = run_boundary_composite_overflow_scenario(1, FaultProfile::clean());
            assert_eq!(
                clean.map(|rep| {
                    assert_eq!(rep.store_faults_recovered, 0);
                    assert_eq!(rep.composite_entry_rejections, 2);
                    assert_eq!(rep.post_exit_composite_entry_rejections, 1);
                    assert_eq!(rep.atomic_join_overflow_rejections, 1);
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.scope_rollup.len(), 2);
                    assert_eq!(rep.final_context_items, expected);
                }),
                Ok(())
            );

            for seed in 1u64..=16 {
                let res = run_boundary_composite_overflow_scenario(seed, FaultProfile::chaos());
                assert_eq!(
                    res.map(|rep| {
                        assert_eq!(rep.composite_entry_rejections, 2);
                        assert_eq!(rep.atomic_join_overflow_rejections, 1);
                        assert_eq!(rep.splices_admitted, 2);
                        assert_eq!(rep.scope_rollup.len(), 2);
                        assert_eq!(rep.final_context_items, expected);
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_post_exit_rejections += rep.post_exit_composite_entry_rejections;
                    }),
                    Ok(())
                );
            }
            assert!(total_crashes > 0);
            assert!(total_store_faults > 0);
            assert!(total_post_exit_rejections > 0);
        }
    }

    mod wave3_stress {
        use super::*;

        #[test]
        #[ignore = "500-seed Wave 3 release boundary chaos sweep; invoke with --ignored"]
        fn stress_500_seeds_boundary_chaos() {
            let splice = BoundarySpliceRaceScenario::new().with_confluence_trials(4);
            let loop_sc = BoundaryLoopAndRetryChaosScenario::new().with_confluence_trials(4);
            let ctx_sc = BoundaryContextJoinScenario::new().with_confluence_trials(4);
            let ovf_sc = BoundaryCompositeOverflowScenario::new().with_confluence_trials(4);
            let expected_ovf: Vec<String> =
                EXPECTED_COMPOSITE_OVERFLOW_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

            let mut total_ticks = 0usize;
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;
            let mut total_confluence = 0usize;
            let mut total_retries = 0usize;
            let mut total_composite_rejections = 0usize;
            let mut total_post_exit_composite_rejections = 0usize;

            for seed in 1u64..=500 {
                let s = SimSeed(seed);
                let p = FaultProfile::chaos();

                let r1 = splice.run(SpliceCeilingKind::MaxPlaces, s, p);
                assert_eq!(
                    r1.map(|rep| {
                        assert_eq!(rep.splices_admitted, 2);
                        assert_eq!(rep.splices_rejected, 1);
                        total_ticks += rep.ticks;
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_confluence += rep.confluence_trials_passed;
                    }),
                    Ok(()),
                    "MaxPlaces seed {seed} failed"
                );

                let r2 = splice.run(SpliceCeilingKind::MaxTransitions, s, p);
                assert_eq!(
                    r2.map(|rep| {
                        assert_eq!(rep.splices_admitted, 2);
                        assert_eq!(rep.splices_rejected, 1);
                        assert_eq!(rep.final_transition_count, MAX_TRANSITIONS);
                        total_ticks += rep.ticks;
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_confluence += rep.confluence_trials_passed;
                    }),
                    Ok(()),
                    "MaxTransitions seed {seed} failed"
                );

                let r3 = loop_sc.run(s, p);
                assert_eq!(
                    r3.map(|rep| {
                        assert_eq!(rep.loop_iterations, 4);
                        assert_eq!(rep.splices_admitted, 4);
                        assert!(rep.max_retry_chain_len >= 4);
                        assert!(rep.cancel_observed_timeout_verified);
                        total_ticks += rep.ticks;
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_retries += rep.retries_executed;
                        total_confluence += rep.confluence_trials_passed;
                    }),
                    Ok(()),
                    "LoopRetry seed {seed} failed"
                );

                let r4 = ctx_sc.run(s, p);
                assert_eq!(
                    r4.map(|rep| {
                        assert_eq!(rep.final_context_len, MAX_CONTEXT_ITEMS);
                        total_ticks += rep.ticks;
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_confluence += rep.confluence_trials_passed;
                    }),
                    Ok(()),
                    "ContextJoin seed {seed} failed"
                );

                let r5 = ovf_sc.run(s, p);
                assert_eq!(
                    r5.map(|rep| {
                        assert_eq!(rep.composite_entry_rejections, 2);
                        assert_eq!(rep.atomic_join_overflow_rejections, 1);
                        assert_eq!(rep.splices_admitted, 2);
                        assert_eq!(rep.final_context_items, expected_ovf);
                        total_ticks += rep.ticks;
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_composite_rejections += rep.composite_entry_rejections;
                        total_post_exit_composite_rejections +=
                            rep.post_exit_composite_entry_rejections;
                        total_confluence += rep.confluence_trials_passed;
                    }),
                    Ok(()),
                    "CompositeOverflow seed {seed} failed"
                );
            }
            println!(
                "WAVE4-BND 500x5=2500 sessions: ticks={total_ticks} crashes={total_crashes} store_faults={total_store_faults} retries={total_retries} comp_rejections={total_composite_rejections} post_exit_comp_rejections={total_post_exit_composite_rejections} confluence={total_confluence}"
            );
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_context::MAX_CONTEXT_ITEMS;

    use super::{
        BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
        BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario, SpliceCeilingKind,
    };
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod boundary_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn reproduces_identical_boundary_reports_for_any_seed(seed in any::<u64>()) {
                let s = SimSeed(seed);
                let p = FaultProfile::chaos();

                let a1 = BoundarySpliceRaceScenario::new()
                    .with_confluence_trials(2)
                    .run(SpliceCeilingKind::MaxPlaces, s, p);
                let a2 = BoundarySpliceRaceScenario::new()
                    .with_confluence_trials(2)
                    .run(SpliceCeilingKind::MaxPlaces, s, p);
                prop_assert_eq!(&a1, &a2);
                prop_assert!(a1.is_ok());

                let b1 = BoundaryLoopAndRetryChaosScenario::new()
                    .with_confluence_trials(2)
                    .run(s, p);
                let b2 = BoundaryLoopAndRetryChaosScenario::new()
                    .with_confluence_trials(2)
                    .run(s, p);
                prop_assert_eq!(&b1, &b2);
                prop_assert!(b1.is_ok());

                let c1 = BoundaryContextJoinScenario::new()
                    .with_confluence_trials(2)
                    .run(s, p);
                let c2 = BoundaryContextJoinScenario::new()
                    .with_confluence_trials(2)
                    .run(s, p);
                prop_assert_eq!(&c1, &c2);
                prop_assert_eq!(c1.map(|rep| rep.final_context_len), Ok(MAX_CONTEXT_ITEMS));

                let d1 = BoundaryCompositeOverflowScenario::new()
                    .with_confluence_trials(2)
                    .run(s, p);
                let d2 = BoundaryCompositeOverflowScenario::new()
                    .with_confluence_trials(2)
                    .run(s, p);
                prop_assert_eq!(&d1, &d2);
                prop_assert_eq!(d1.map(|rep| rep.composite_entry_rejections), Ok(2));
            }
        }
    }
}
