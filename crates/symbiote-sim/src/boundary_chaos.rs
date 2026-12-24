//! Boundary and adversarial DST scenarios hammering Symbiote's hard domain ceilings,
//! concurrent `SpliceRejected`/`SpliceAdmitted` races, `WorkflowNet` feedback cycles,
//! deep retry/causal chains, all-phase cancel attempts, and `MAX_CONTEXT_ITEMS` joins.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_context::{Context, ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, CompositeEntryRejectionReason, ExecutionView, Fact, FailureKind, JobId,
    KernelError, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, ScopeDrainState,
    ScopeInstanceId, ScopeOutputState, ScopeRollup, SessionId, SpliceRejectionReason,
};
use symbiote_petri::{
    GuardTag, InputPort, MAX_PLACES, MAX_TRANSITIONS, PlaceId, Transition, TransitionId,
    WorkflowNet,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, ExpansionProposal, RuntimeError, TickKind,
    WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::OracleError;
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{SimError, build_workflow_net};
use crate::store::{
    FaultyEventLogStore, SimTickStep, drain_while_some_dyn, drive_ticks_until_done_dyn,
    load_and_verify_confluence, retry_coord_write, start_session_with_retries,
    step_sim_tick_with_store_parity, step_sim_worker_or_halt, verify_coord_step_and_parity,
    verify_recovered_coord,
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

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_max_ticks(mut self, max_ticks: usize) -> Self {
        self.max_ticks = max_ticks;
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
        Self::build_workflow(ceiling)
            .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
            .and_then(|workflow| {
                build_splice_race_worker(ceiling, seed, profile).and_then(|worker| {
                    run_sim_boundary_session(
                        workflow,
                        worker,
                        SimBoundaryRunSpec {
                            capacity: self.capacity,
                            max_ticks: self.max_ticks,
                            confluence_trials: self.confluence_trials,
                            store_seed: seed.as_u64() ^ 0x61c8_8646_80b5_83eb,
                            driver_seed: seed.as_u64() ^ 0x3c6e_f372_fe94_f82b,
                            profile,
                        },
                    )
                    .and_then(|(coord, counters, exit_tokens)| {
                        self.finalize_report(ceiling, seed, counters, &coord, &exit_tokens)
                    })
                })
            })
    }

    fn finalize_report(
        &self,
        ceiling: SpliceCeilingKind,
        seed: SimSeed,
        counters: RunCounters,
        coord: &SimBoundaryCoord,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<SpliceRaceReport, SimError> {
        load_and_verify_confluence(
            coord.store(),
            seed.as_u64() ^ 0xa54f_f53a_5f1d_36f1,
            self.confluence_trials,
        )
        .and_then(|(snapshot, confluence)| {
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
                    Fact::SessionStarted { .. }
                    | Fact::JobCreated { .. }
                    | Fact::CompositeEntered { .. }
                    | Fact::CompositeEntryRejected { .. }
                    | Fact::CompositeExited { .. }
                    | Fact::JobSubmitted { .. }
                    | Fact::JobRunning { .. }
                    | Fact::JobInDoubt { .. }
                    | Fact::RetryEvidenceRecorded { .. }
                    | Fact::JobRetried { .. }
                    | Fact::CancelRequested { .. }
                    | Fact::CancelAcknowledged { .. }
                    | Fact::JobSucceeded { .. }
                    | Fact::JobFailed { .. }
                    | Fact::JobCancelled { .. }
                    | Fact::LateNotificationRecorded { .. }
                    | Fact::AdmissionsPaused { .. }
                    | Fact::AdmissionsResumed { .. }
                    | Fact::SteeringGuidanceQueued { .. }
                    | Fact::SessionCompleted { .. }
                    | Fact::SessionCancelled { .. }
                    | Fact::ContextUpdated { .. } => {}
                }
            }
            let final_wf = coord.view().scope_workflow(ROOT_SCOPE_ID);
            let final_place_count = final_wf.map_or(0, |wf| wf.net().places().len());
            let final_transition_count = final_wf.map_or(0, |wf| wf.net().transitions().len());
            validate_splice_ceiling_bounds(final_place_count, final_transition_count).map(|()| {
                let final_context_items = exit_tokens
                    .first()
                    .and_then(|tok| coord.contexts().get(*tok.data()))
                    .map_or_default(|ctx| ctx.items().to_vec());
                SpliceRaceReport {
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
                }
            })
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

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_max_ticks(mut self, max_ticks: usize) -> Self {
        self.max_ticks = max_ticks;
        self
    }

    /// Build the cyclic `WorkflowNet` with a guarded feedback arc, looped composite, deep tail chain, and cancel side-branch.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        build_loop_child_workflow()
            .zip((1u16..=21).map(PlaceId::try_from_u16).collect::<Option<Vec<PlaceId>>>())
            .and_then(|(loop_child, places)| {
                let p_entry = PlaceId::const_new::<1>();
                let p_loop = PlaceId::const_new::<2>();
                let p_decide = PlaceId::const_new::<3>();
                let p_side_cancel = PlaceId::const_new::<4>();
                let p_term_cancel = PlaceId::const_new::<5>();
                let p_chain_start = PlaceId::const_new::<6>();
                let p_exit = PlaceId::const_new::<21>();

                let mut transitions = vec![
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p_entry, None)],
                        vec![p_loop, p_side_cancel],
                        CAP_BND_LOOP_INIT,
                    )
                    .ok(),
                    Transition::try_composite(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p_loop, None)],
                        vec![p_decide],
                        loop_child,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p_decide, Some(TAG_BND_LOOP_AGAIN))],
                        vec![p_loop],
                        CAP_BND_LOOP_AGAIN,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p_decide, Some(TAG_BND_LOOP_DONE))],
                        vec![p_chain_start],
                        CAP_BND_LOOP_DONE,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<5>(),
                        vec![InputPort::dependency(p_side_cancel, None)],
                        vec![p_term_cancel],
                        CAP_BND_LOOP_CANCEL_VICTIM,
                    )
                    .ok(),
                ];
                transitions.extend((0u16..15).map(|step| {
                    PlaceId::try_from_u16(6 + step)
                        .zip(PlaceId::try_from_u16(7 + step))
                        .zip(TransitionId::try_from_u16(6 + step))
                        .and_then(|((pin, pout), tid)| {
                            Transition::try_atomic(
                                tid,
                                vec![InputPort::dependency(pin, None)],
                                vec![pout],
                                CAP_BND_LOOP_CHAIN,
                            )
                            .ok()
                        })
                }));

                build_workflow_net(places, transitions, p_entry, p_exit, vec![p_term_cancel])
            })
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
        Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
            |workflow| {
                let catalog = InMemoryPatternCatalog::new();
                let worker = AdversarialLoopWorker::new(seed, profile);
                let initial_context = sim_context!("goal");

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
                let capacity = self.capacity;
                start_session_with_retries(
                    &mut coord,
                    SessionId::const_new::<1>(),
                    workflow,
                    initial_context,
                    GuardTag::const_new::<1>(),
                    capacity,
                    &mut counters.store_faults,
                )
                .and_then(|()| {
                    let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0x510e_527f_ade6_82d1);
                    let mut probes = LoopCancelProbes::default();
                    let mut ticks = 0usize;
                    let mut completed_tokens = Vec::new();

                    drive_ticks_until_done_dyn(&mut ticks, self.max_ticks, &mut |tick_count| {
                        step_loop_retry_tick(
                            &mut coord,
                            &catalog,
                            capacity,
                            self.confluence_trials > 0,
                            profile,
                            tick_count,
                            &mut probes,
                            &mut driver_rng,
                            &mut counters,
                            &mut completed_tokens,
                        )
                    })
                    .and_then(|()| {
                        counters.ticks = ticks;
                        self.finalize_loop_report(
                            seed,
                            counters,
                            probes.invalid_cancels_refused,
                            &coord,
                            &completed_tokens,
                        )
                    })
                })
            },
        )
    }

    fn finalize_loop_report(
        &self,
        seed: SimSeed,
        counters: RunCounters,
        invalid_cancels_refused: usize,
        coord: &LoopCoordinator,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<LoopRetryChaosReport, SimError> {
        load_and_verify_confluence(
            coord.store(),
            seed.as_u64() ^ 0x9b05_688c_2b3e_6c1f,
            self.confluence_trials,
        )
        .and_then(|(snapshot, confluence)| {
            let facts: Vec<(u32, &Fact)> = snapshot
                .accepted
                .iter()
                .map(|accepted| (accepted.depth().as_u32(), accepted.payload()))
                .collect();
            let summary = summarize_loop_facts(&facts);

            let final_context_items = exit_tokens
                .first()
                .and_then(|tok| coord.contexts().get(*tok.data()))
                .map_or_default(|ctx| ctx.items().to_vec());

            let scope_rollup = coord.view().scope_rollup();
            validate_loop_retry_rollup(&scope_rollup).map(|()| LoopRetryChaosReport {
                seed,
                ticks: counters.ticks,
                crashes_recovered: counters.crashes,
                store_faults_recovered: counters.store_faults,
                loop_iterations: summary.loop_iterations,
                retries_executed: summary.retries_executed,
                max_retry_chain_len: summary.max_retry_chain_len,
                invalid_cancels_refused,
                cancel_observed_timeout_verified: summary.cancel_observed_timeout_verified,
                max_causal_depth: summary.max_causal_depth,
                splices_admitted: summary.splices_admitted,
                confluence_trials_passed: confluence.trials_passed,
                final_context_items,
                scope_rollup,
            })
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

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_max_ticks(mut self, max_ticks: usize) -> Self {
        self.max_ticks = max_ticks;
        self
    }

    /// Build the exact-256 `Composite` + atomic fan-in join `WorkflowNet`.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let c_p1 = PlaceId::const_new::<1>();
        let c_p2 = PlaceId::const_new::<2>();
        let c_p3 = PlaceId::const_new::<3>();
        let c_p4 = PlaceId::const_new::<4>();
        build_workflow_net(
            vec![c_p1, c_p2, c_p3, c_p4],
            vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(c_p1, None)],
                    vec![c_p2, c_p3],
                    CAP_BND_CTX_COMP_MAIN,
                )
                .ok(),
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(c_p3, None)],
                    vec![c_p4],
                    CAP_BND_CTX_COMP_OVERFLOW_SIDE,
                )
                .ok(),
            ],
            c_p1,
            c_p2,
            vec![c_p4],
        )
        .and_then(|child_wf| {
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

            build_workflow_net(
                vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10, p11],
                vec![
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2, p3, p6, p7],
                        CAP_BND_CTX_SPLIT,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p4],
                        CAP_BND_CTX_FILL_A,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p5],
                        CAP_BND_CTX_FILL_B,
                    )
                    .ok(),
                    Transition::try_composite(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                        vec![p10],
                        child_wf,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<5>(),
                        vec![InputPort::dependency(p6, None)],
                        vec![p8],
                        CAP_BND_CTX_FILL_C,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<6>(),
                        vec![InputPort::dependency(p7, None)],
                        vec![p9],
                        CAP_BND_CTX_FILL_D,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<7>(),
                        vec![InputPort::dependency(p8, None), InputPort::dependency(p9, None)],
                        vec![p11],
                        CAP_BND_CTX_ATOM_JOIN,
                    )
                    .ok(),
                ],
                p1,
                p10,
                vec![p11],
            )
        })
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
        Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
            |workflow| {
                let worker = build_context_join_worker(seed, profile);
                run_sim_boundary_session(
                    workflow,
                    worker,
                    SimBoundaryRunSpec {
                        capacity: self.capacity,
                        max_ticks: self.max_ticks,
                        confluence_trials: self.confluence_trials,
                        store_seed: seed.as_u64() ^ 0x5c4b_91a2_37de_f041,
                        driver_seed: seed.as_u64() ^ 0x1f83_d9ab_fb41_bd6b,
                        profile,
                    },
                )
                .and_then(|(coord, counters, exit_tokens)| {
                    self.finalize_report(
                        seed,
                        counters.ticks,
                        counters.crashes,
                        counters.store_faults,
                        &coord,
                        &exit_tokens,
                    )
                })
            },
        )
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
        load_and_verify_confluence(
            coord.store(),
            seed.as_u64() ^ 0x5be0_cd19_137e_2179,
            self.confluence_trials,
        )
        .and_then(|(snapshot, confluence)| {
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
            validate_exact_max_context_items(final_context_len).map(|()| {
                ContextJoinBoundaryReport {
                    seed,
                    ticks,
                    crashes_recovered,
                    store_faults_recovered,
                    final_context_len,
                    overflow_validation_rejections,
                    confluence_trials_passed: confluence.trials_passed,
                }
            })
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

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_max_ticks(mut self, max_ticks: usize) -> Self {
        self.max_ticks = max_ticks;
        self
    }

    /// Build the 2-level workflow with overflowing composite joins at both root and child depths.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        build_overflow_l1_workflow().zip(sequence(vec![CAP_BND_OVF_REJECTED_CHILD]).ok()).and_then(
            |(l1_wf, rejected_child)| {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let p7 = PlaceId::const_new::<7>();
                let p8 = PlaceId::const_new::<8>();
                let p9 = PlaceId::const_new::<9>();

                build_workflow_net(
                    vec![p1, p2, p3, p4, p5, p6, p7, p8, p9],
                    vec![
                        Transition::try_atomic(
                            TransitionId::const_new::<1>(),
                            vec![InputPort::dependency(p1, None)],
                            vec![p2, p3, p6],
                            CAP_BND_CTX_SPLIT,
                        )
                        .ok(),
                        Transition::try_atomic(
                            TransitionId::const_new::<2>(),
                            vec![InputPort::dependency(p2, None)],
                            vec![p4],
                            CAP_BND_CTX_FILL_A,
                        )
                        .ok(),
                        Transition::try_atomic(
                            TransitionId::const_new::<3>(),
                            vec![InputPort::dependency(p3, None)],
                            vec![p5],
                            CAP_BND_CTX_FILL_B,
                        )
                        .ok(),
                        Transition::try_composite(
                            TransitionId::const_new::<4>(),
                            vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                            vec![p9],
                            rejected_child,
                        )
                        .ok(),
                        Transition::try_composite(
                            TransitionId::const_new::<5>(),
                            vec![InputPort::dependency(p6, None)],
                            vec![p7],
                            l1_wf,
                        )
                        .ok(),
                        Transition::try_atomic(
                            TransitionId::const_new::<6>(),
                            vec![InputPort::dependency(p7, None)],
                            vec![p8],
                            CAP_BND_OVF_ROOT_FINISH,
                        )
                        .ok(),
                    ],
                    p1,
                    p8,
                    vec![p9],
                )
            },
        )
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
        Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
            |workflow| {
                build_composite_overflow_worker(seed, profile).and_then(|worker| {
                    run_sim_boundary_session(
                        workflow,
                        worker,
                        SimBoundaryRunSpec {
                            capacity: self.capacity,
                            max_ticks: self.max_ticks,
                            confluence_trials: self.confluence_trials,
                            store_seed: seed.as_u64() ^ 0x3b8c_51e4_a90d_7f25,
                            driver_seed: seed.as_u64() ^ 0x243f_6a88_85a3_08d3,
                            profile,
                        },
                    )
                    .and_then(|(coord, counters, exit_tokens)| {
                        self.finalize_report(
                            seed,
                            counters.ticks,
                            counters.crashes,
                            counters.store_faults,
                            &coord,
                            &exit_tokens,
                        )
                    })
                })
            },
        )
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
        load_and_verify_confluence(
            coord.store(),
            seed.as_u64() ^ 0x1319_8a2e_0370_7344,
            self.confluence_trials,
        )
        .and_then(|(snapshot, confluence)| {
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
                    Fact::CompositeEntryRejected {
                        reason:
                            CompositeEntryRejectionReason::RecordTooLarge
                            | CompositeEntryRejectionReason::InvalidRecord,
                        ..
                    }
                    | Fact::JobFailed {
                        reason:
                            FailureKind::CapabilityError
                            | FailureKind::TimedOut
                            | FailureKind::Cancelled,
                        ..
                    }
                    | Fact::SessionStarted { .. }
                    | Fact::JobCreated { .. }
                    | Fact::CompositeEntered { .. }
                    | Fact::JobSubmitted { .. }
                    | Fact::JobRunning { .. }
                    | Fact::JobInDoubt { .. }
                    | Fact::RetryEvidenceRecorded { .. }
                    | Fact::JobRetried { .. }
                    | Fact::CancelRequested { .. }
                    | Fact::CancelAcknowledged { .. }
                    | Fact::JobSucceeded { .. }
                    | Fact::JobCancelled { .. }
                    | Fact::LateNotificationRecorded { .. }
                    | Fact::SpliceRejected { .. }
                    | Fact::AdmissionsPaused { .. }
                    | Fact::AdmissionsResumed { .. }
                    | Fact::SteeringGuidanceQueued { .. }
                    | Fact::SessionCompleted { .. }
                    | Fact::SessionCancelled { .. }
                    | Fact::ContextUpdated { .. } => {}
                }
            }

            let scope_rollup = coord.view().scope_rollup();
            validate_composite_overflow_rollup(&scope_rollup).map(|()| {
                let final_context_items = exit_tokens
                    .first()
                    .and_then(|tok| coord.contexts().get(*tok.data()))
                    .map_or_default(|ctx| ctx.items().to_vec());

                CompositeOverflowReport {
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
                }
            })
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
}

#[derive(Default)]
struct LoopCancelProbes {
    invalid_cancels_refused: usize,
    probed: BTreeSet<CancelProbeKind>,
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
                )
            }
            Fact::JobInDoubt { job, .. } if self.probed.insert(CancelProbeKind::InDoubt) => {
                assert_cancel_refused(
                    coord,
                    *job,
                    capacity,
                    &mut self.invalid_cancels_refused,
                    store_faults_recovered,
                )
                .and_then(|()| probe_owned_in_doubt_retry(coord, *job, capacity))
            }
            Fact::RetryEvidenceRecorded { job, .. } if !self.direct_evidence_probed => {
                self.direct_evidence_probed = true;
                // Exercise Coordinator::record_retry_evidence directly under store faults once unowned.
                retry_coord_write(
                    coord,
                    capacity,
                    |c| {
                        c.record_retry_evidence(
                            *job,
                            RetrySafetyEvidence::explicit_policy(
                                RetryWitnessId::const_new::<7001>(),
                            ),
                        )
                    },
                    store_faults_recovered,
                )
                .map(|_| ())
            }
            Fact::JobRunning { job, .. } => {
                let is_victim = coord
                    .view()
                    .job(*job)
                    .is_some_and(|rec| rec.capability == CAP_BND_LOOP_CANCEL_VICTIM);
                if is_victim {
                    retry_coord_write(
                        coord,
                        capacity,
                        |c| c.request_cancel(*job),
                        store_faults_recovered,
                    )
                    .and_then(|_| {
                        assert_cancel_refused(
                            coord,
                            *job,
                            capacity,
                            &mut self.invalid_cancels_refused,
                            store_faults_recovered,
                        )
                    })
                } else {
                    Ok(())
                }
            }
            Fact::CancelAcknowledged { job, .. } => assert_cancel_refused(
                coord,
                *job,
                capacity,
                &mut self.invalid_cancels_refused,
                store_faults_recovered,
            ),
            Fact::SessionStarted { .. }
            | Fact::JobCreated { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::JobRetried { .. }
            | Fact::CancelRequested { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. } => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RunCounters {
    ticks: usize,
    crashes: usize,
    store_faults: usize,
}

struct LoopFactSummary {
    loop_iterations: usize,
    retries_executed: usize,
    max_retry_chain_len: usize,
    cancel_observed_timeout_verified: bool,
    max_causal_depth: u32,
    splices_admitted: usize,
}

fn summarize_loop_facts(facts: &[(u32, &Fact)]) -> LoopFactSummary {
    let mut loop_iterations = 0usize;
    let mut retries_executed = 0usize;
    let mut splices_admitted = 0usize;
    let mut max_causal_depth = 0u32;
    let mut retry_parent: BTreeMap<JobId, JobId> = BTreeMap::new();
    let mut timed_out_cancelled_jobs: BTreeSet<JobId> = BTreeSet::new();
    let mut late_notified_jobs: BTreeSet<JobId> = BTreeSet::new();
    let mut cancel_acked_jobs: BTreeSet<JobId> = BTreeSet::new();

    for &(depth, fact) in facts {
        if depth > max_causal_depth {
            max_causal_depth = depth;
        }
        match fact {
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
            Fact::JobFailed {
                reason:
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut
                    | FailureKind::Cancelled,
                ..
            }
            | Fact::SessionStarted { .. }
            | Fact::JobCreated { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::CancelRequested { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobCancelled { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. } => {}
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

    LoopFactSummary {
        loop_iterations,
        retries_executed,
        max_retry_chain_len,
        cancel_observed_timeout_verified,
        max_causal_depth,
        splices_admitted,
    }
}

fn validate_splice_ceiling_bounds(
    final_place_count: usize,
    final_transition_count: usize,
) -> Result<(), SimError> {
    if final_place_count > MAX_PLACES || final_transition_count > MAX_TRANSITIONS {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "splice_ceiling_bounds",
        }));
    }
    Ok(())
}

fn all_scopes_returned_and_drained(scope_rollup: &[ScopeRollup]) -> bool {
    scope_rollup.iter().all(|s| {
        s.output_state == ScopeOutputState::Returned
            && s.drain_state == ScopeDrainState::Drained
            && s.open_jobs == 0
    })
}

fn validate_loop_retry_rollup(scope_rollup: &[ScopeRollup]) -> Result<(), SimError> {
    if scope_rollup.len() != 5 || !all_scopes_returned_and_drained(scope_rollup) {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "loop_retry_rollup" }));
    }
    Ok(())
}

fn validate_exact_max_context_items(final_context_len: usize) -> Result<(), SimError> {
    if final_context_len != MAX_CONTEXT_ITEMS {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "exact_max_context_items",
        }));
    }
    Ok(())
}

fn validate_composite_overflow_rollup(scope_rollup: &[ScopeRollup]) -> Result<(), SimError> {
    if scope_rollup.len() != 2
        || scope_rollup[0].scope_id != ROOT_SCOPE_ID
        || !all_scopes_returned_and_drained(scope_rollup)
    {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "composite_overflow_rollup",
        }));
    }
    Ok(())
}

fn validate_owned_in_doubt_retry_probe(
    is_owned: bool,
    job: JobId,
    probe: &Result<symbiote_event_log::Accepted<Fact>, RuntimeError>,
) -> Result<(), SimError> {
    if !is_owned || *probe != Err(RuntimeError::WorkerStillOwnsJob(job)) {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "owned_in_doubt_forbids_retry_evidence",
        }));
    }
    Ok(())
}

fn validate_cancel_refusal(
    refusal: &symbiote_event_log::Refusal<KernelError>,
) -> Result<(), SimError> {
    if !matches!(
        refusal,
        symbiote_event_log::Refusal::DomainRejected(
            KernelError::InvalidPhaseTransition { .. } | KernelError::CancelAlreadyRequested(_)
        )
    ) {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "unexpected_cancel_refusal",
        }));
    }
    Ok(())
}

fn step_loop_worker_or_halt(
    coord: &mut LoopCoordinator,
    outcome_kind: TickKind,
) -> Result<(), SimError> {
    if !coord.worker().has_pending_work() {
        return Err(SimError::SessionDidNotComplete(outcome_kind));
    }
    coord.worker_mut().step_delivery();
    Ok(())
}

#[derive(Clone, Copy)]
struct SimBoundaryRunSpec {
    capacity: Capacity,
    max_ticks: usize,
    confluence_trials: usize,
    store_seed: u64,
    driver_seed: u64,
    profile: FaultProfile,
}

fn probe_owned_in_doubt_retry(
    coord: &mut LoopCoordinator,
    job: JobId,
    capacity: Capacity,
) -> Result<(), SimError> {
    // Owned InDoubt jobs must refuse direct retry evidence with WorkerStillOwnsJob.
    let is_owned = coord.worker().job_ownership(job).is_owned();
    let probe = coord.record_retry_evidence(
        job,
        RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<7001>()),
    );
    validate_owned_in_doubt_retry_probe(is_owned, job, &probe)
        .and_then(|()| verify_coord_step_and_parity(coord, capacity).map_err(SimError::Oracle))
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-tick helper keeps loop-retry scenario concise"
)]
fn step_loop_retry_tick(
    coord: &mut LoopCoordinator,
    catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: Capacity,
    verify_mid_flight: bool,
    profile: FaultProfile,
    tick_count: &mut usize,
    probes: &mut LoopCancelProbes,
    driver_rng: &mut SimRng,
    counters: &mut RunCounters,
    completed_tokens: &mut Vec<symbiote_kernel::KernelToken>,
) -> Result<bool, SimError> {
    step_sim_tick_with_store_parity(
        coord,
        capacity,
        tick_count,
        &mut counters.store_faults,
        true,
        None,
    )
    .and_then(|step| match step {
        SimTickStep::Continue => Ok(false),
        SimTickStep::Completed(exit_tokens) => {
            *completed_tokens = exit_tokens;
            Ok(true)
        }
        SimTickStep::Progressed(accepted) => {
            let fact = accepted.payload().clone();
            probes
                .handle_fact(coord, &fact, capacity, &mut counters.store_faults)
                .and_then(|()| {
                    drain_pending_loop_retries(coord, capacity, &mut counters.store_faults)
                })
                .and_then(|()| {
                    if coord.worker().has_pending_work()
                        && driver_rng.chance_percent(profile.reorder_pct.as_u8() / 2)
                    {
                        coord.worker_mut().step_delivery();
                    }
                    maybe_crash_and_recover_boundary(
                        coord,
                        catalog,
                        capacity,
                        verify_mid_flight,
                        profile,
                        driver_rng,
                        &mut counters.crashes,
                    )
                    .map(|()| false)
                })
        }
        SimTickStep::Blocked(kind, _) => step_loop_worker_or_halt(coord, kind).and_then(|()| {
            maybe_crash_and_recover_boundary(
                coord,
                catalog,
                capacity,
                verify_mid_flight,
                profile,
                driver_rng,
                &mut counters.crashes,
            )
            .map(|()| false)
        }),
    })
}

fn run_sim_boundary_session(
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    worker: SimWorker,
    spec: SimBoundaryRunSpec,
) -> Result<(SimBoundaryCoord, RunCounters, Vec<symbiote_kernel::KernelToken>), SimError> {
    let catalog = InMemoryPatternCatalog::new();
    let initial_context = sim_context!("goal");
    let mut coord = Coordinator::new(
        FaultyEventLogStore::new(SimSeed(spec.store_seed), spec.profile.store_fault_pct),
        catalog.clone(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(spec.capacity, CausalFifoRanker),
        ContextStore::new(),
    );
    let mut counters = RunCounters::default();
    start_session_with_retries(
        &mut coord,
        SessionId::const_new::<1>(),
        workflow,
        initial_context,
        GuardTag::const_new::<1>(),
        spec.capacity,
        &mut counters.store_faults,
    )
    .and_then(|()| {
        let mut driver_rng = SimRng::from_u64(spec.driver_seed);
        let mut ticks = 0usize;
        let mut completed_tokens = Vec::new();
        drive_ticks_until_done_dyn(&mut ticks, spec.max_ticks, &mut |tick_count| {
            step_sim_tick_with_store_parity(
                &mut coord,
                spec.capacity,
                tick_count,
                &mut counters.store_faults,
                true,
                None,
            )
            .and_then(|step| match step {
                SimTickStep::Continue => Ok(false),
                SimTickStep::Completed(exit_tokens) => {
                    completed_tokens = exit_tokens;
                    Ok(true)
                }
                SimTickStep::Progressed(_) => {
                    drain_pending_sim_retries(&mut coord, spec.capacity, &mut counters.store_faults)
                        .and_then(|()| {
                            if coord.worker().has_pending_work()
                                && driver_rng.chance_percent(spec.profile.reorder_pct.as_u8() / 2)
                            {
                                let _ = coord.worker_mut().step_delivery();
                            }
                            maybe_crash_and_recover_boundary(
                                &mut coord,
                                &catalog,
                                spec.capacity,
                                spec.confluence_trials > 0,
                                spec.profile,
                                &mut driver_rng,
                                &mut counters.crashes,
                            )
                            .map(|()| false)
                        })
                }
                SimTickStep::Blocked(kind, _) => step_sim_worker_or_halt(coord.worker_mut(), kind)
                    .and_then(|()| {
                        maybe_crash_and_recover_boundary(
                            &mut coord,
                            &catalog,
                            spec.capacity,
                            spec.confluence_trials > 0,
                            spec.profile,
                            &mut driver_rng,
                            &mut counters.crashes,
                        )
                        .map(|()| false)
                    }),
            })
        })
        .map(|()| {
            counters.ticks = ticks;
            (coord, counters, completed_tokens)
        })
    })
}

fn maybe_crash_and_recover_boundary<W: WorkerPort<String> + Clone>(
    coord: &mut GenericBoundaryCoord<W>,
    catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: Capacity,
    check_confluence: bool,
    profile: FaultProfile,
    driver_rng: &mut SimRng,
    crashes: &mut usize,
) -> Result<(), SimError> {
    if *crashes < MAX_CRASHES_PER_RUN
        && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
    {
        crash_and_recover_coord(
            coord,
            catalog.clone(),
            capacity,
            check_confluence,
            driver_rng.next_u64(),
        )
        .map(|()| {
            *crashes += 1;
        })
    } else {
        Ok(())
    }
}

fn drain_pending_loop_retries(
    coord: &mut LoopCoordinator,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    drain_while_some_dyn(&mut || {
        find_pending_retry(coord.view()).map(|(superseded, evidence_event)| {
            retry_coord_write(
                coord,
                capacity,
                |c| c.retry_job(superseded, evidence_event),
                store_faults_recovered,
            )
            .and_then(|_| {
                coord.worker_mut().notify_job_retried(superseded);
                verify_coord_step_and_parity(coord, capacity).map_err(SimError::Oracle)
            })
        })
    })
}

fn drain_pending_sim_retries(
    coord: &mut SimBoundaryCoord,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    drain_while_some_dyn(&mut || {
        find_pending_retry(coord.view()).map(|(superseded, evidence_event)| {
            retry_coord_write(
                coord,
                capacity,
                |c| c.retry_job(superseded, evidence_event),
                store_faults_recovered,
            )
            .and_then(|_| {
                coord.worker_mut().notify_job_retried(superseded);
                verify_coord_step_and_parity(coord, capacity).map_err(SimError::Oracle)
            })
        })
    })
}

fn crash_and_recover_coord<W: WorkerPort<String> + Clone>(
    coord: &mut GenericBoundaryCoord<W>,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: Capacity,
    check_confluence: bool,
    confluence_seed: u64,
) -> Result<(), SimError> {
    let durable_store = coord.store().clone();
    let durable_contexts = coord.contexts().clone();
    let surviving_worker = coord.worker().clone();
    let mid_ok = if check_confluence {
        load_and_verify_confluence(&durable_store, confluence_seed, 2).map(|_| ())
    } else {
        Ok(())
    };
    mid_ok.and_then(|()| {
        verify_recovered_coord(
            Coordinator::recover(
                durable_store,
                catalog,
                surviving_worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(capacity, CausalFifoRanker),
                durable_contexts,
            ),
            capacity,
        )
        .map(|recovered| {
            *coord = recovered;
        })
    })
}

fn build_overflow_l1_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    sequence(vec![CAP_BND_OVF_REJECTED_CHILD])
        .ok()
        .zip((1u16..=14).map(PlaceId::try_from_u16).collect::<Option<Vec<PlaceId>>>())
        .and_then(|(rejected_child, places)| {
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
            build_workflow_net(
                places,
                vec![
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2, p3, p4, p8, p10, p11],
                        CAP_BND_OVF_L1_FORK,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p5],
                        CAP_BND_CTX_FILL_A,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p4, None)],
                        vec![p6],
                        CAP_BND_CTX_FILL_B,
                    )
                    .ok(),
                    Transition::try_composite(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p5, None), InputPort::dependency(p6, None)],
                        vec![p7],
                        rejected_child,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<5>(),
                        vec![InputPort::dependency(p8, None)],
                        vec![p9],
                        CAP_BND_OVF_L1_SPLICER,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<6>(),
                        vec![InputPort::dependency(p10, None)],
                        vec![p12],
                        CAP_BND_CTX_FILL_C,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<7>(),
                        vec![InputPort::dependency(p11, None)],
                        vec![p13],
                        CAP_BND_CTX_FILL_D,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<8>(),
                        vec![InputPort::dependency(p12, None), InputPort::dependency(p13, None)],
                        vec![p14],
                        CAP_BND_CTX_ATOM_JOIN,
                    )
                    .ok(),
                ],
                p1,
                p2,
                vec![p7, p9, p14],
            )
        })
}

fn build_composite_overflow_worker(
    seed: SimSeed,
    profile: FaultProfile,
) -> Result<SimWorker, SimError> {
    sequence(vec![CAP_BND_OVF_ROOT_SPLICE])
        .ok()
        .zip(sequence(vec![CAP_BND_OVF_L1_SPLICE_CHECK]).ok())
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
        .map(|(root_splice, l1_splice)| {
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
                .register_capability(
                    CAP_BND_OVF_L1_SPLICE_CHECK,
                    CapabilityBehavior::ok("l1-splice"),
                )
                .register_capability(
                    CAP_BND_OVF_ROOT_FINISH,
                    CapabilityBehavior::ok("root-finish")
                        .with_expansion(ExpansionProposal::Inline(root_splice), true),
                )
                .register_capability(
                    CAP_BND_OVF_ROOT_SPLICE,
                    CapabilityBehavior::ok("root-splice"),
                );
            worker
        })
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
    match crate::store::retry_store_write(
        coord,
        |c| c.request_cancel(job),
        |c| verify_coord_step_and_parity(c, capacity),
        store_faults_recovered,
    ) {
        Err(SimError::Runtime(RuntimeError::Refused { refusal, .. })) => {
            validate_cancel_refusal(&refusal)?;
            *counter += 1;
            verify_coord_step_and_parity(coord, capacity).map_err(SimError::Oracle)
        }
        Ok(_) => Err(SimError::Oracle(OracleError::StateMismatch {
            field: "invalid_cancel_unexpectedly_accepted",
        })),
        Err(err) => Err(err),
    }
}

fn find_pending_retry(view: ExecutionView<'_>) -> Option<(JobId, EventId)> {
    for accepted in view.event_log().accepted() {
        if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload()
            && view.job(*job).is_some_and(|rec| rec.lifecycle.can_retry())
        {
            return Some((*job, accepted.id()));
        }
    }
    None
}

fn build_live_splice_transitions() -> Vec<Option<Transition<CapabilityId, GuardTag>>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_a = PlaceId::const_new::<2>();
    let p_b = PlaceId::const_new::<3>();
    let p_c0 = PlaceId::const_new::<4>();
    let p_c1 = PlaceId::const_new::<5>();
    let p_c2 = PlaceId::const_new::<6>();
    let p_exit = PlaceId::const_new::<7>();
    let p_term_a = PlaceId::const_new::<8>();
    let p_term_b = PlaceId::const_new::<9>();
    vec![
        Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p_entry, None)],
            vec![p_a, p_b, p_c0],
            CAP_BND_SPLICE_START,
        )
        .ok(),
        Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p_a, Some(GuardTag::const_new::<1>()))],
            vec![p_term_a],
            CAP_BND_SPLICE_RACE_A,
        )
        .ok(),
        Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p_b, None)],
            vec![p_term_b],
            CAP_BND_SPLICE_RACE_B,
        )
        .ok(),
        Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p_c0, None)],
            vec![p_c1],
            CAP_BND_SPLICE_WAIT_1,
        )
        .ok(),
        Transition::try_atomic(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p_c1, None)],
            vec![p_c2],
            CAP_BND_SPLICE_WAIT_2,
        )
        .ok(),
        Transition::try_atomic(
            TransitionId::const_new::<6>(),
            vec![InputPort::dependency(p_c2, None)],
            vec![p_exit],
            CAP_BND_SPLICE_SMALL_C,
        )
        .ok(),
    ]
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
    let pad_places = total_places_usize - LIVE_SPLICE_PLACES;
    let hub_count = pad_places.div_ceil(PLACE_PAD_FANOUT + 1);
    let term_pad_count = pad_places - hub_count;

    u16::try_from(total_places_usize)
        .ok()
        .zip(u16::try_from(LIVE_SPLICE_PLACES + 1).ok())
        .zip(u16::try_from(hub_count).ok())
        .and_then(|((total_places, hub_start), hub_count_u16)| {
            (1u16..=total_places)
                .map(PlaceId::try_from_u16)
                .collect::<Option<Vec<PlaceId>>>()
                .zip(
                    (0u16..hub_count_u16)
                        .map(|offset| PlaceId::try_from_u16(hub_start + offset))
                        .collect::<Option<Vec<PlaceId>>>(),
                )
                .and_then(|(places, hub_places)| {
                    let mut transitions = build_live_splice_transitions();
                    transitions.push(
                        Transition::try_atomic(
                            TransitionId::const_new::<7>(),
                            vec![InputPort::dependency(p_a, Some(GuardTag::const_new::<99>()))],
                            hub_places.clone(),
                            CAP_BND_SPLICE_PAD,
                        )
                        .ok(),
                    );

                    let mut terminals = Vec::with_capacity(2 + term_pad_count);
                    terminals.push(p_term_a);
                    terminals.push(p_term_b);

                    let mut next_term_raw = hub_start + hub_count_u16;
                    let base_per_hub = term_pad_count / hub_count;
                    let extra_hubs = term_pad_count % hub_count;
                    hub_places
                        .iter()
                        .enumerate()
                        .try_for_each(|(idx, &hub)| {
                            let count = base_per_hub + usize::from(idx < extra_hubs);
                            u16::try_from(count).ok().and_then(|count_u16| {
                                let term_range_end = next_term_raw + count_u16;
                                (next_term_raw..term_range_end)
                                    .map(PlaceId::try_from_u16)
                                    .collect::<Option<Vec<PlaceId>>>()
                                    .map(|outs| {
                                        next_term_raw = term_range_end;
                                        terminals.extend_from_slice(&outs);
                                        let transition = u16::try_from(idx)
                                            .ok()
                                            .and_then(|offset| {
                                                TransitionId::try_from_u16(8 + offset)
                                            })
                                            .and_then(|tid| {
                                                Transition::try_atomic(
                                                    tid,
                                                    vec![InputPort::dependency(hub, None)],
                                                    outs,
                                                    CAP_BND_SPLICE_PAD,
                                                )
                                                .ok()
                                            });
                                        transitions.push(transition);
                                    })
                            })
                        })
                        .and_then(|()| {
                            build_workflow_net(places, transitions, p_entry, p_exit, terminals)
                        })
                })
        })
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
    u16::try_from(total_transitions - LIVE_SPLICE_TRANSITIONS).ok().and_then(|padding_count| {
        let places = vec![p_entry, p_a, p_b, p_c0, p_c1, p_c2, p_exit, p_term_a, p_term_b];
        let mut transitions = build_live_splice_transitions();
        transitions.extend((0u16..padding_count).map(|idx| {
            TransitionId::try_from_u16(7 + idx).zip(GuardTag::try_from_u16(2 + idx)).and_then(
                |(tid, guard)| {
                    Transition::try_atomic(
                        tid,
                        vec![InputPort::dependency(p_a, Some(guard))],
                        vec![p_exit],
                        CAP_BND_SPLICE_PAD,
                    )
                    .ok()
                },
            )
        }));

        build_workflow_net(places, transitions, p_entry, p_exit, vec![p_term_a, p_term_b])
    })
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
    sequence(vec![CAP_BND_SPLICE_BIG_STEP; a_len])
        .ok()
        .zip(sequence(vec![CAP_BND_SPLICE_BIG_STEP; b_len]).ok())
        .zip(sequence(vec![CAP_BND_SPLICE_SMALL_STEP; c_len]).ok())
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
        .map(|((wf_a, wf_b), wf_c)| {
            let mut worker = SimWorker::new(seed, profile);
            let _ = worker
                .register_capability(CAP_BND_SPLICE_START, CapabilityBehavior::ok("start"))
                .register_capability(
                    CAP_BND_SPLICE_RACE_A,
                    CapabilityBehavior::ok("race-a")
                        .with_expansion(ExpansionProposal::Inline(wf_a), true),
                )
                .register_capability(
                    CAP_BND_SPLICE_RACE_B,
                    CapabilityBehavior::ok("race-b")
                        .with_expansion(ExpansionProposal::Inline(wf_b), true),
                )
                .register_capability(CAP_BND_SPLICE_WAIT_1, CapabilityBehavior::ok("wait-1"))
                .register_capability(CAP_BND_SPLICE_WAIT_2, CapabilityBehavior::ok("wait-2"))
                .register_capability(
                    CAP_BND_SPLICE_SMALL_C,
                    CapabilityBehavior::ok("small-c")
                        .with_expansion(ExpansionProposal::Inline(wf_c), true),
                )
                .register_capability(CAP_BND_SPLICE_BIG_STEP, CapabilityBehavior::ok("big"))
                .register_capability(CAP_BND_SPLICE_SMALL_STEP, CapabilityBehavior::ok("small"));
            worker
        })
}

fn build_loop_child_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    build_workflow_net(
        vec![p1, p2, p3, p4],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CAP_BND_LOOP_CHILD_MAIN,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CAP_BND_LOOP_CHILD_SIDE,
            )
            .ok(),
        ],
        p1,
        p2,
        vec![p4],
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoopJobPhase {
    Dispatched,
    InDoubt { will_retry: bool },
    AwaitingRetry,
    Running,
    CancelTimedOut(symbiote_event_log::EventId),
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
    session: symbiote_runtime::WorkerSessionContextSlot<String>,
    in_flight: Vec<LoopInFlight>,
    ready_reports: VecDeque<WorkerReport<String>>,
    unacked_report: Option<WorkerReport<String>>,
    retry_counts: BTreeMap<(symbiote_kernel::ScopeInstanceId, TransitionId), usize>,
    forced_chain_done: bool,
    child_splices_done: BTreeSet<symbiote_kernel::ScopeInstanceId>,
    cancel_requested_jobs: BTreeMap<JobId, symbiote_event_log::EventId>,
}

impl AdversarialLoopWorker {
    const fn new(seed: SimSeed, profile: FaultProfile) -> Self {
        Self {
            rng: SimRng::new(seed),
            profile,
            session: symbiote_runtime::WorkerSessionContextSlot::new(),
            in_flight: Vec::new(),
            ready_reports: VecDeque::new(),
            unacked_report: None,
            retry_counts: BTreeMap::new(),
            forced_chain_done: false,
            child_splices_done: BTreeSet::new(),
            cancel_requested_jobs: BTreeMap::new(),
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
                        entry.phase = self
                            .cancel_requested_jobs
                            .get(&job_id)
                            .copied()
                            .map_or(LoopJobPhase::Running, LoopJobPhase::CancelTimedOut);
                        batches.push(vec![WorkerReport::Started { job: job_id }]);
                    }
                    next_in_flight.push(entry);
                }
                LoopJobPhase::InDoubt { will_retry: false } => {
                    entry.phase = self
                        .cancel_requested_jobs
                        .get(&job_id)
                        .copied()
                        .map_or(LoopJobPhase::Running, LoopJobPhase::CancelTimedOut);
                    batches.push(vec![WorkerReport::Reconciled { job: job_id }]);
                    next_in_flight.push(entry);
                }
                LoopJobPhase::InDoubt { will_retry: true } => {
                    if let Some(&cancel_event) = self.cancel_requested_jobs.get(&job_id) {
                        entry.phase = LoopJobPhase::CancelTimedOut(cancel_event);
                        batches.push(vec![WorkerReport::Reconciled { job: job_id }]);
                        next_in_flight.push(entry);
                        continue;
                    }
                    entry.phase = LoopJobPhase::AwaitingRetry;
                    batches.push(vec![WorkerReport::RetryEvidence {
                        job: job_id,
                        evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::from(
                            job_id,
                        )),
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
                LoopJobPhase::CancelTimedOut(cancel_event) => {
                    // Deliver CancelAcknowledged -> stale Succeeded (refused!) -> Failed(TimedOut)
                    // -> LateNotification (accepted on Failed!).
                    let stale_success = self.build_success(&entry.job);
                    batches.push(vec![
                        WorkerReport::CancelAcknowledged { job: job_id, cancel_event },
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

    fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
        let requested_event = match signal {
            symbiote_runtime::CancelSignal::Requested(cancel_event) => Some(cancel_event),
            symbiote_runtime::CancelSignal::FenceRetired => None,
        };
        if let Some(cancel_event) = requested_event {
            let _ = self.cancel_requested_jobs.insert(job, cancel_event);
        }
        for entry in &mut self.in_flight {
            if entry.job.job_id == job {
                if let Some(cancel_event) =
                    requested_event.filter(|_| entry.phase == LoopJobPhase::Running)
                {
                    entry.phase = LoopJobPhase::CancelTimedOut(cancel_event);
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

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job) {
            self.unacked_report = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked_report.clone()
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        None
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

    fn next_job_deadline(
        &self,
        _target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        None
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        None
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

    fn verify_session_binding(
        &self,
        expected: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        symbiote_runtime::verify_worker_session_binding(
            self.session.binding(),
            self.retention_state(),
            expected,
        )
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_binding_with_state(binding, retention)
    }

    fn session_initial_context(&self) -> Option<&symbiote_context::Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state())
    }

    fn bind_session_with_context(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, initial_context, retention)
    }

    fn restore_job_report_cursor(
        &mut self,
        _job: JobId,
        _cursor: symbiote_runtime::JobReportCursor,
    ) {
    }

    fn deliver_steering_guidance(
        &mut self,
        _job: JobId,
        _guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }
}

#[cfg(test)]
#[path = "../tests/unit/boundary_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/boundary_chaos.rs"]
mod proptests;
