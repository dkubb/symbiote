//! Multi-level nested composite `Terminal` side-branch and post-exit `Splice` chaos DST scenario.
//!
//! Exercises 2- and 3-level nested composites (`Root -> L1 -> {L2, L1_TermComp -> L1_TermInner}`)
//! where:
//! - `Terminal` side-branches execute concurrently with and strictly after `ExitComposite`,
//! - dynamic `SpliceAdmitted` revisions commit inside a child scope after its `ExitComposite`,
//!   including splicing directly onto a transition whose output is a `Terminal` place,
//! - inadmissible post-exit `SpliceRejected` (`TerminalInDegreeExceeded`) resolves cleanly,
//! - nested `Composite` transitions execute inside `Terminal` side-branches and return directly
//!   into their parent scope's `Terminal` place,
//! - full `FaultProfile::chaos()` faults (reordering, `InDoubt` + retry, `CancelRequested` during
//!   both `Submitted` and `Running`, late notifications, mid-flight `Coordinator::recover`, and
//!   pure `Fact::causes()` causal replay confluence) run across every tick.

use std::collections::BTreeSet;

use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, ExecutionView, Fact, JobId, JobPhase, ROOT_SCOPE_ID, ScopeDrainState,
    ScopeInstanceId, ScopeOutputState, ScopeRollup, SessionId, SpliceRejectionReason,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogStore, ExpansionProposal, RuntimeError, TickKind,
    TickOutcome,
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

/// Capability identifier for the root starter transition.
pub const CAP_NT_ROOT_START: CapabilityId = CapabilityId::const_new::<401>();
/// Capability identifier for the root exit finish transition.
pub const CAP_NT_ROOT_FINISH: CapabilityId = CapabilityId::const_new::<402>();
/// Capability identifier for the root isolated `Terminal` side-branch.
pub const CAP_NT_ROOT_SIDE: CapabilityId = CapabilityId::const_new::<403>();

/// Capability identifier for the Level 1 starter fan-out transition.
pub const CAP_NT_L1_START: CapabilityId = CapabilityId::const_new::<404>();
/// Capability identifier for the Level 1 exit finish transition.
pub const CAP_NT_L1_FINISH: CapabilityId = CapabilityId::const_new::<405>();
/// Capability identifier for the Level 1 isolated `Terminal` side-branch.
pub const CAP_NT_L1_ISOLATED_SIDE: CapabilityId = CapabilityId::const_new::<406>();

/// Capability identifier for the Level 2 fork writing directly to `exit` and two `Terminal` branches.
pub const CAP_NT_L2_FORK: CapabilityId = CapabilityId::const_new::<407>();
/// Capability identifier for the Level 2 post-exit `Terminal` branch step proposing a catalog `Splice`.
pub const CAP_NT_L2_SIDE_STEP: CapabilityId = CapabilityId::const_new::<408>();
/// Capability identifier inside the Level 2 post-exit catalog `Splice` composite child main step.
pub const CAP_NT_L2_SIDE_SPLICE_CHECK: CapabilityId = CapabilityId::const_new::<409>();
/// Capability identifier inside the Level 2 post-exit catalog `Splice` composite child `Terminal` branch.
pub const CAP_NT_L2_SPLICED_CHILD_TERM: CapabilityId = CapabilityId::const_new::<421>();
/// Capability identifier for the Level 2 transition writing directly to a `Terminal` place and splicing.
pub const CAP_NT_L2_SIDE_TERM: CapabilityId = CapabilityId::const_new::<410>();
/// Capability identifier inside the Level 2 post-exit `Terminal`-target inline `Splice`.
pub const CAP_NT_L2_TERM_SPLICE_CHECK: CapabilityId = CapabilityId::const_new::<411>();
/// Capability identifier for the Level 2 isolated `Terminal` branch proposing an inadmissible splice.
pub const CAP_NT_L2_BAD_SPLICE: CapabilityId = CapabilityId::const_new::<412>();
/// Capability identifier inside the inadmissible multi-exit-in-degree splice proposal (branch A).
pub const CAP_NT_BAD_BRANCH_A: CapabilityId = CapabilityId::const_new::<413>();
/// Capability identifier inside the inadmissible multi-exit-in-degree splice proposal (branch B).
pub const CAP_NT_BAD_BRANCH_B: CapabilityId = CapabilityId::const_new::<414>();

/// Capability identifier for the starter inside `L1`'s `Terminal`-branch nested `Composite`.
pub const CAP_NT_TERM_COMP_START: CapabilityId = CapabilityId::const_new::<415>();
/// Capability identifier for the side-branch inside `L1`'s `Terminal`-branch nested `Composite`.
pub const CAP_NT_TERM_COMP_SIDE: CapabilityId = CapabilityId::const_new::<416>();
/// Capability identifier inside `L1`'s `Terminal`-branch nested `Composite` splice.
pub const CAP_NT_TERM_COMP_SPLICE: CapabilityId = CapabilityId::const_new::<417>();

/// Capability identifier for the 3rd-level nested composite inside `L1`'s `Terminal` side-branch.
pub const CAP_NT_TERM_INNER_FORK: CapabilityId = CapabilityId::const_new::<418>();
/// Capability identifier for the post-exit `Terminal` side-branch inside `L1_TermInner`.
pub const CAP_NT_TERM_INNER_SIDE: CapabilityId = CapabilityId::const_new::<419>();
/// Capability identifier inside the post-exit `Splice` admitted in `L1_TermInner`.
pub const CAP_NT_TERM_INNER_SPLICE: CapabilityId = CapabilityId::const_new::<420>();

/// Canonical `PatternId` registered for the Level 2 post-exit `Splice` `Pattern`.
pub const PATTERN_NT_L2_SIDE_SPLICE: &str = "nested-terminal/l2-side-check";

/// Exact deterministic root `exit` `Context` items produced by [`NestedTerminalChaosScenario`].
pub const EXPECTED_NESTED_TERMINAL_CONTEXT: [&str; 6] =
    ["goal", "root-start", "l1-start", "l2-fork", "l1-finish", "root-finish"];

const MAX_CRASHES_PER_RUN: usize = 20;

/// Deterministic report produced by [`NestedTerminalChaosScenario::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedTerminalReport {
    /// Seed used to initialize the simulation world.
    pub seed: SimSeed,
    /// Total [`Coordinator::tick`] calls executed.
    pub ticks: usize,
    /// Total accepted `Fact`s persisted in `EventLogStore`.
    pub accepted_events: usize,
    /// Total permanently consumed rejected `EventId`s persisted in `EventLogStore`.
    pub rejected_events: usize,
    /// Count of mid-flight `Coordinator` crashes recovered via [`Coordinator::recover`].
    pub crashes_recovered: usize,
    /// Count of transient `EventLogStore` persistence faults recovered with intact store parity.
    pub store_faults_recovered: usize,
    /// Total dynamic `SpliceAdmitted` facts committed across all scopes.
    pub splices_admitted: usize,
    /// Count of `SpliceAdmitted` facts committed in a child scope strictly after its `CompositeExited`.
    pub post_exit_splices_admitted: usize,
    /// Count of `CompositeEntered` facts whose parent child scope had already emitted `CompositeExited`.
    pub post_exit_composite_entries: usize,
    /// Total `SpliceRejected` facts committed across all scopes.
    pub splices_rejected: usize,
    /// Count of `SpliceRejected` facts with [`SpliceRejectionReason::TerminalInDegreeExceeded`].
    pub terminal_in_degree_rejections: usize,
    /// Count of `JobRetried` facts committed.
    pub retries_executed: usize,
    /// Count of `CancelRequested` facts committed (across both `Submitted` and `Running` jobs).
    pub cancel_races_tested: usize,
    /// Count of `CancelRequested` facts issued while the target `Job` was still in `Submitted`.
    pub submitted_cancels_tested: usize,
    /// Count of `CancelRequested` facts issued while the target `Job` was in `Running`.
    pub running_cancels_tested: usize,
    /// Count of randomized causal linearizations verified by [`verify_replay_confluence`].
    pub confluence_trials_passed: usize,
    /// Final accumulated `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
    /// Final hierarchical [`ScopeRollup`] across all five `ScopeInstance`s.
    pub scope_rollup: Vec<ScopeRollup>,
}

/// Chaos scenario hammering nested `Terminal` side-branches, nested `Composite`s inside
/// `Terminal` branches, and post-`ExitComposite` dynamic `Splice`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NestedTerminalChaosScenario {
    capacity: Capacity,
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for NestedTerminalChaosScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl NestedTerminalChaosScenario {
    /// Construct a [`NestedTerminalChaosScenario`] with capacity `4`, `10` confluence trials, and `4096` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { capacity: Capacity::const_new::<4>(), confluence_trials: 10, max_ticks: 4096 }
    }

    /// Override the scheduler [`Capacity`] enforced during simulation.
    #[inline]
    #[must_use]
    pub const fn with_capacity(mut self, capacity: Capacity) -> Self {
        self.capacity = capacity;
        self
    }

    /// Override the number of randomized causal linearizations verified at completion.
    #[inline]
    #[must_use]
    pub const fn with_confluence_trials(mut self, trials: usize) -> Self {
        self.confluence_trials = trials;
        self
    }

    /// Override the maximum tick budget before returning [`SimError::TickBudgetExceeded`].
    #[inline]
    #[must_use]
    pub const fn with_max_ticks(mut self, max_ticks: usize) -> Self {
        self.max_ticks = max_ticks;
        self
    }

    /// Build the 3-level nested composite `WorkflowNet` with `Terminal` side-branches at every depth.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let level1 = build_level1_workflow()?;
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();

        let t_start = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p5],
            CAP_NT_ROOT_START,
        )
        .ok()?;
        let t_l1 = Transition::try_composite(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p3],
            level1,
        )
        .ok()?;
        let t_finish = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4],
            CAP_NT_ROOT_FINISH,
        )
        .ok()?;
        let t_side = Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p5, None)],
            vec![p6],
            CAP_NT_ROOT_SIDE,
        )
        .ok()?;

        let net =
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t_start, t_l1, t_finish, t_side])
                .ok()?;
        WorkflowNet::try_new(net, p1, p4, vec![p6]).ok()
    }

    /// Build the `InMemoryPatternCatalog` holding the Level 2 post-exit `Splice` `Pattern`.
    ///
    /// The pattern wraps a nested `Composite` transition whose child `WorkflowNet` itself has a
    /// `Terminal` side-branch, exercising `EnterComposite` and `ExitComposite` inside a spliced
    /// revision strictly after the parent scope's own `ExitComposite`.
    #[must_use]
    pub fn build_catalog() -> InMemoryPatternCatalog<CapabilityId, GuardTag> {
        let mut catalog = InMemoryPatternCatalog::new();
        let pid = PatternId::try_new(PATTERN_NT_L2_SIDE_SPLICE.to_owned()).ok();
        let wf = build_spliced_composite_pattern();
        drop(pid.zip(wf).map(|(id, child_wf)| {
            catalog.register(Pattern::new(id, PatternVersion::const_new::<1>(), child_wf))
        }));
        catalog
    }

    /// Build the seeded [`SimWorker`] with post-exit splices and an inadmissible `Terminal` splice.
    #[must_use]
    pub fn build_worker(seed: SimSeed, profile: FaultProfile) -> SimWorker {
        let mut worker = SimWorker::new(seed, profile);

        let l2_side_behavior =
            PatternId::try_new(PATTERN_NT_L2_SIDE_SPLICE.to_owned()).ok().map_or_else(
                || CapabilityBehavior::ok("l2-side-step"),
                |id| {
                    CapabilityBehavior::ok("l2-side-step").with_expansion(
                        ExpansionProposal::PatternRef {
                            id,
                            version: Some(PatternVersion::const_new::<1>()),
                        },
                        true,
                    )
                },
            );

        let l2_term_behavior = sequence(vec![CAP_NT_L2_TERM_SPLICE_CHECK]).ok().map_or_else(
            || CapabilityBehavior::ok("l2-side-term"),
            |wf| {
                CapabilityBehavior::ok("l2-side-term")
                    .with_expansion(ExpansionProposal::Inline(wf), true)
            },
        );

        let l2_bad_splice_behavior = build_two_in_degree_exit_workflow().map_or_else(
            || CapabilityBehavior::ok("l2-bad-splice").isolated(),
            |wf| {
                CapabilityBehavior::ok("l2-bad-splice")
                    .with_expansion(ExpansionProposal::Inline(wf), true)
                    .isolated()
            },
        );

        let term_comp_side_behavior = sequence(vec![CAP_NT_TERM_COMP_SPLICE]).ok().map_or_else(
            || CapabilityBehavior::ok("term-comp-side"),
            |wf| {
                CapabilityBehavior::ok("term-comp-side")
                    .with_expansion(ExpansionProposal::Inline(wf), true)
            },
        );

        let term_inner_side_behavior = sequence(vec![CAP_NT_TERM_INNER_SPLICE]).ok().map_or_else(
            || CapabilityBehavior::ok("term-inner-side"),
            |wf| {
                CapabilityBehavior::ok("term-inner-side")
                    .with_expansion(ExpansionProposal::Inline(wf), true)
            },
        );

        let _ = worker
            .register_capability(CAP_NT_ROOT_START, CapabilityBehavior::ok("root-start"))
            .register_capability(CAP_NT_ROOT_FINISH, CapabilityBehavior::ok("root-finish"))
            .register_capability(CAP_NT_ROOT_SIDE, CapabilityBehavior::ok("root-side").isolated())
            .register_capability(CAP_NT_L1_START, CapabilityBehavior::ok("l1-start"))
            .register_capability(CAP_NT_L1_FINISH, CapabilityBehavior::ok("l1-finish"))
            .register_capability(
                CAP_NT_L1_ISOLATED_SIDE,
                CapabilityBehavior::ok("l1-isolated-side").isolated(),
            )
            .register_capability(CAP_NT_L2_FORK, CapabilityBehavior::ok("l2-fork"))
            .register_capability(CAP_NT_L2_SIDE_STEP, l2_side_behavior)
            .register_capability(
                CAP_NT_L2_SIDE_SPLICE_CHECK,
                CapabilityBehavior::ok("l2-side-splice-check"),
            )
            .register_capability(
                CAP_NT_L2_SPLICED_CHILD_TERM,
                CapabilityBehavior::ok("l2-spliced-child-term").isolated(),
            )
            .register_capability(CAP_NT_L2_SIDE_TERM, l2_term_behavior)
            .register_capability(
                CAP_NT_L2_TERM_SPLICE_CHECK,
                CapabilityBehavior::ok("l2-term-splice-check"),
            )
            .register_capability(CAP_NT_L2_BAD_SPLICE, l2_bad_splice_behavior)
            .register_capability(CAP_NT_BAD_BRANCH_A, CapabilityBehavior::ok("bad-a"))
            .register_capability(CAP_NT_BAD_BRANCH_B, CapabilityBehavior::ok("bad-b"))
            .register_capability(CAP_NT_TERM_COMP_START, CapabilityBehavior::ok("term-comp-start"))
            .register_capability(CAP_NT_TERM_COMP_SIDE, term_comp_side_behavior)
            .register_capability(
                CAP_NT_TERM_COMP_SPLICE,
                CapabilityBehavior::ok("term-comp-splice"),
            )
            .register_capability(CAP_NT_TERM_INNER_FORK, CapabilityBehavior::ok("term-inner-fork"))
            .register_capability(CAP_NT_TERM_INNER_SIDE, term_inner_side_behavior)
            .register_capability(
                CAP_NT_TERM_INNER_SPLICE,
                CapabilityBehavior::ok("term-inner-splice"),
            );
        worker
    }

    /// Execute [`NestedTerminalChaosScenario`] under `seed` and `profile`.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if execution, step/drain invariants, tick budget, or
    /// pure `Fact::causes()` causal replay confluence fail.
    pub fn run(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
    ) -> Result<NestedTerminalReport, SimError> {
        let workflow =
            Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
        let catalog = Self::build_catalog();
        let worker = Self::build_worker(seed, profile);
        let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();

        let mut coord = Coordinator::new(
            FaultyEventLogStore::new(
                SimSeed(seed.as_u64() ^ 0x91e1_0da5_c79e_7b1d),
                profile.store_fault_pct,
            ),
            catalog.clone(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(self.capacity, CausalFifoRanker),
            ContextStore::new(),
        );
        let mut state = NtRunState::default();
        start_session_with_retries(
            &mut coord,
            SessionId::const_new::<1>(),
            workflow,
            initial_context,
            GuardTag::const_new::<1>(),
            self.capacity,
            &mut state.store_faults_recovered,
        )?;
        check_drain_consistency(coord.view())?;

        let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0x6a09_e667_f3bc_c908);

        while state.ticks < self.max_ticks {
            let Some(outcome) = step_tick_with_store_parity(
                &mut coord,
                self.capacity,
                &mut state.ticks,
                &mut state.store_faults_recovered,
            )?
            else {
                check_drain_consistency(coord.view())?;
                continue;
            };
            check_drain_consistency(coord.view())?;

            match outcome {
                TickOutcome::Completed(exit_tokens) => {
                    return self.finalize_report(seed, &state, &coord, &exit_tokens);
                }
                TickOutcome::Progressed(accepted) => {
                    let fact = accepted.payload().clone();
                    self.handle_progressed(
                        &mut coord,
                        &fact,
                        profile,
                        &mut driver_rng,
                        &mut state,
                    )?;
                    // Interleave worker report waves with structural ticks so completions race
                    // directly with ExitComposite, EnterComposite, AdmitSplice, and RejectSplice.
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

            if state.crashes_recovered < MAX_CRASHES_PER_RUN
                && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
            {
                let mid_seed = driver_rng.next_u64();
                coord = self.crash_and_recover(coord, catalog.clone(), mid_seed)?;
                state.crashes_recovered += 1;
            }
        }

        Err(SimError::TickBudgetExceeded { limit: self.max_ticks })
    }

    fn handle_progressed(
        &self,
        coord: &mut NtCoordinator,
        fact: &Fact,
        profile: FaultProfile,
        driver_rng: &mut SimRng,
        state: &mut NtRunState,
    ) -> Result<(), SimError> {
        let capacity = self.capacity;
        match fact {
            Fact::JobSubmitted { job, .. }
                if !state.cancel_attempted.contains(job)
                    && driver_rng.chance_percent(profile.cancel_race_pct.as_u8() / 3) =>
            {
                let _ = state.cancel_attempted.insert(*job);
                drop(retry_store_write(
                    coord,
                    |c| c.request_cancel(*job),
                    |c| {
                        check_step_invariants(&c.view(), capacity)?;
                        check_store_parity(&c.view(), c.store())
                    },
                    &mut state.store_faults_recovered,
                )?);
                state.submitted_cancels_tested += 1;
                check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
                check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
                check_drain_consistency(coord.view())?;
            }
            Fact::JobRunning { job, .. }
                if !state.cancel_attempted.contains(job)
                    && driver_rng.chance_percent(profile.cancel_race_pct.as_u8()) =>
            {
                let _ = state.cancel_attempted.insert(*job);
                drop(retry_store_write(
                    coord,
                    |c| c.request_cancel(*job),
                    |c| {
                        check_step_invariants(&c.view(), capacity)?;
                        check_store_parity(&c.view(), c.store())
                    },
                    &mut state.store_faults_recovered,
                )?);
                state.running_cancels_tested += 1;
                check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
                check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
                check_drain_consistency(coord.view())?;
            }
            _ => {}
        }

        while let Some((superseded, evidence_event)) = find_pending_retry(coord.view()) {
            drop(retry_store_write(
                coord,
                |c| c.retry_job(superseded, evidence_event),
                |c| {
                    check_step_invariants(&c.view(), capacity)?;
                    check_store_parity(&c.view(), c.store())
                },
                &mut state.store_faults_recovered,
            )?);
            coord.worker_mut().notify_job_retried(superseded);
            check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
            check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
            check_drain_consistency(coord.view())?;
        }
        Ok(())
    }

    fn crash_and_recover(
        &self,
        coord: NtCoordinator,
        catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
        confluence_seed: u64,
    ) -> Result<NtCoordinator, SimError> {
        let durable_store = coord.store().clone();
        let durable_contexts = coord.contexts().clone();
        let surviving_worker = coord.worker().clone();
        drop(coord);

        // Verify mid-flight 15-field replay confluence while jobs, ready transitions,
        // pending expansions, and child scopes are actively in flight.
        if self.confluence_trials > 0 {
            let snapshot = durable_store
                .load_snapshot()
                .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
            drop(
                verify_replay_confluence(&snapshot, confluence_seed, 2)
                    .map_err(SimError::Oracle)?,
            );
        }

        let recovered = Coordinator::recover(
            durable_store,
            catalog,
            surviving_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(self.capacity, CausalFifoRanker),
            durable_contexts,
        )
        .map_err(SimError::Runtime)?;
        check_step_invariants(&recovered.view(), self.capacity).map_err(SimError::Oracle)?;
        check_store_parity(&recovered.view(), recovered.store()).map_err(SimError::Oracle)?;
        check_drain_consistency(recovered.view())?;
        Ok(recovered)
    }

    fn finalize_report(
        &self,
        seed: SimSeed,
        state: &NtRunState,
        coord: &NtCoordinator,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<NestedTerminalReport, SimError> {
        let snapshot = coord
            .store()
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
        let confluence = verify_replay_confluence(
            &snapshot,
            seed.as_u64() ^ 0xbb67_ae85_84ca_a73b,
            self.confluence_trials,
        )
        .map_err(SimError::Oracle)?;

        let mut exited_scopes: BTreeSet<ScopeInstanceId> = BTreeSet::new();
        let mut splices_admitted = 0usize;
        let mut post_exit_splices_admitted = 0usize;
        let mut post_exit_composite_entries = 0usize;
        let mut splices_rejected = 0usize;
        let mut terminal_in_degree_rejections = 0usize;
        let mut retries_executed = 0usize;
        let mut cancel_races_tested = 0usize;

        for accepted in &snapshot.accepted {
            match accepted.payload() {
                Fact::CompositeExited { child_scope, .. } => {
                    let _ = exited_scopes.insert(*child_scope);
                }
                Fact::CompositeEntered { parent_scope, .. } => {
                    if exited_scopes.contains(parent_scope) {
                        post_exit_composite_entries += 1;
                    }
                }
                Fact::SpliceAdmitted { scope, .. } => {
                    splices_admitted += 1;
                    if exited_scopes.contains(scope) {
                        post_exit_splices_admitted += 1;
                    }
                }
                Fact::SpliceRejected { reason, .. } => {
                    splices_rejected += 1;
                    if *reason == SpliceRejectionReason::TerminalInDegreeExceeded {
                        terminal_in_degree_rejections += 1;
                    }
                }
                Fact::JobRetried { .. } => retries_executed += 1,
                Fact::CancelRequested { .. } => cancel_races_tested += 1,
                _ => {}
            }
        }

        let final_context_items = exit_tokens
            .first()
            .and_then(|tok| coord.contexts().get(*tok.data()))
            .map_or_default(|ctx| ctx.items().to_vec());

        let scope_rollup = coord.view().scope_rollup();
        if scope_rollup.len() != 6
            || scope_rollup[0].scope_id != ROOT_SCOPE_ID
            || !scope_rollup.iter().all(|s| {
                s.output_state == ScopeOutputState::Returned
                    && s.drain_state == ScopeDrainState::Drained
                    && s.open_jobs == 0
            })
        {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "nested_terminal_rollup",
            }));
        }

        Ok(NestedTerminalReport {
            seed,
            ticks: state.ticks,
            accepted_events: snapshot.accepted.len(),
            rejected_events: snapshot.rejected.len(),
            crashes_recovered: state.crashes_recovered,
            store_faults_recovered: state.store_faults_recovered,
            splices_admitted,
            post_exit_splices_admitted,
            post_exit_composite_entries,
            splices_rejected,
            terminal_in_degree_rejections,
            retries_executed,
            cancel_races_tested,
            submitted_cancels_tested: state.submitted_cancels_tested,
            running_cancels_tested: state.running_cancels_tested,
            confluence_trials_passed: confluence.trials_passed,
            final_context_items,
            scope_rollup,
        })
    }
}

/// Run [`NestedTerminalChaosScenario`] for a single `seed` and `profile`.
///
/// # Errors
///
/// Returns [`SimError`] if execution, invariants, or causal replay confluence fail.
pub fn run_nested_terminal_chaos_scenario(
    seed: u64,
    profile: FaultProfile,
) -> Result<NestedTerminalReport, SimError> {
    NestedTerminalChaosScenario::new().run(SimSeed(seed), profile)
}

#[derive(Default)]
struct NtRunState {
    ticks: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
    submitted_cancels_tested: usize,
    running_cancels_tested: usize,
    cancel_attempted: BTreeSet<JobId>,
}

type NtCoordinator = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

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

fn check_drain_consistency(view: ExecutionView<'_>) -> Result<(), SimError> {
    let rollups = view.scope_rollup();
    for scope in &rollups {
        if scope.open_jobs > 0 && scope.drain_state != ScopeDrainState::Active {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "scope_drain_open_jobs",
            }));
        }
        if scope.drain_state == ScopeDrainState::Active
            && let Some(parent_id) = scope.parent
            && !rollups
                .iter()
                .any(|p| p.scope_id == parent_id && p.drain_state == ScopeDrainState::Active)
        {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "scope_drain_parent_propagation",
            }));
        }
    }
    Ok(())
}

fn build_level1_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let level2 = build_level2_workflow()?;
    let term_comp = build_term_comp_workflow()?;

    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();

    let t_start = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p5, p7],
        CAP_NT_L1_START,
    )
    .ok()?;
    let t_l2 = Transition::try_composite(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p3],
        level2,
    )
    .ok()?;
    let t_finish = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        CAP_NT_L1_FINISH,
    )
    .ok()?;
    let t_term_comp = Transition::try_composite(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p5, None)],
        vec![p6],
        term_comp,
    )
    .ok()?;
    let t_isolated = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p7, None)],
        vec![p8],
        CAP_NT_L1_ISOLATED_SIDE,
    )
    .ok()?;

    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6, p7, p8],
        vec![t_start, t_l2, t_finish, t_term_comp, t_isolated],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p4, vec![p6, p8]).ok()
}

fn build_level2_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();

    let t_fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3, p6],
        CAP_NT_L2_FORK,
    )
    .ok()?;
    let t_side_step = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        CAP_NT_L2_SIDE_STEP,
    )
    .ok()?;
    let t_side_term = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p4, None)],
        vec![p5],
        CAP_NT_L2_SIDE_TERM,
    )
    .ok()?;
    let t_bad_splice = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p6, None)],
        vec![p7],
        CAP_NT_L2_BAD_SPLICE,
    )
    .ok()?;

    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6, p7],
        vec![t_fork, t_side_step, t_side_term, t_bad_splice],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p2, vec![p5, p7]).ok()
}

fn build_term_comp_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let inner = build_term_inner_workflow()?;
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();

    let t_start = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p4],
        CAP_NT_TERM_COMP_START,
    )
    .ok()?;
    let t_inner = Transition::try_composite(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p3],
        inner,
    )
    .ok()?;
    let t_side = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p4, None)],
        vec![p5],
        CAP_NT_TERM_COMP_SIDE,
    )
    .ok()?;

    let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5], vec![t_start, t_inner, t_side]).ok()?;
    WorkflowNet::try_new(net, p1, p3, vec![p5]).ok()
}

fn build_term_inner_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();

    let t_fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CAP_NT_TERM_INNER_FORK,
    )
    .ok()?;
    let t_side = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        CAP_NT_TERM_INNER_SIDE,
    )
    .ok()?;

    let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t_fork, t_side]).ok()?;
    WorkflowNet::try_new(net, p1, p2, vec![p4]).ok()
}

fn build_spliced_composite_pattern() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    // Child workflow inside the spliced Composite transition: forks to exit + Terminal side-branch.
    let c_p1 = PlaceId::const_new::<1>();
    let c_p2 = PlaceId::const_new::<2>();
    let c_p3 = PlaceId::const_new::<3>();
    let c_p4 = PlaceId::const_new::<4>();
    let c_main = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(c_p1, None)],
        vec![c_p2, c_p3],
        CAP_NT_L2_SIDE_SPLICE_CHECK,
    )
    .ok()?;
    let c_term = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(c_p3, None)],
        vec![c_p4],
        CAP_NT_L2_SPLICED_CHILD_TERM,
    )
    .ok()?;
    let child_net = PetriNet::try_new(vec![c_p1, c_p2, c_p3, c_p4], vec![c_main, c_term]).ok()?;
    let child_wf = WorkflowNet::try_new(child_net, c_p1, c_p2, vec![c_p4]).ok()?;

    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t_comp = Transition::try_composite(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        child_wf,
    )
    .ok()?;
    let outer_net = PetriNet::try_new(vec![p1, p2], vec![t_comp]).ok()?;
    WorkflowNet::try_new(outer_net, p1, p2, Vec::new()).ok()
}

fn build_two_in_degree_exit_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t_a = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, Some(GuardTag::const_new::<2>()))],
        vec![p2],
        CAP_NT_BAD_BRANCH_A,
    )
    .ok()?;
    let t_b = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p1, Some(GuardTag::const_new::<3>()))],
        vec![p2],
        CAP_NT_BAD_BRANCH_B,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![t_a, t_b]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

#[cfg(test)]
mod tests {
    use symbiote_scheduler::Capacity;

    use super::{
        EXPECTED_NESTED_TERMINAL_CONTEXT, NestedTerminalChaosScenario,
        run_nested_terminal_chaos_scenario,
    };
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    fn expected_context() -> Vec<String> {
        EXPECTED_NESTED_TERMINAL_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
    }

    mod nested_terminal_chaos_scenario {
        use super::*;

        #[test]
        fn clean_run_executes_post_exit_splices_nested_terminal_composites_and_rejects_bad_splice()
        {
            let scenario = NestedTerminalChaosScenario::default()
                .with_capacity(Capacity::const_new::<4>())
                .with_confluence_trials(8)
                .with_max_ticks(2048);
            let report = scenario.run(SimSeed(1), FaultProfile::clean());
            assert_eq!(
                report.map(|rep| {
                    assert_eq!(rep.final_context_items, expected_context());
                    assert_eq!(rep.splices_admitted, 4);
                    assert!(rep.post_exit_splices_admitted >= 3);
                    assert!(rep.post_exit_composite_entries >= 1);
                    assert_eq!(rep.splices_rejected, 1);
                    assert_eq!(rep.terminal_in_degree_rejections, 1);
                    assert_eq!(rep.crashes_recovered, 0);
                    assert_eq!(rep.store_faults_recovered, 0);
                    assert_eq!(rep.rejected_events, 0);
                    assert_eq!(rep.confluence_trials_passed, 8);
                    assert_eq!(rep.scope_rollup.len(), 6);
                }),
                Ok(())
            );
        }

        #[test]
        fn chaos_sweep_holds_invariants_across_nested_terminals_and_post_exit_splices() {
            let mut total_post_exit_splices = 0usize;
            let mut total_post_exit_composites = 0usize;
            let mut total_terminal_rejections = 0usize;
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;
            let mut total_retries = 0usize;
            let mut total_submitted_cancels = 0usize;
            let mut total_running_cancels = 0usize;

            for seed in 1u64..=24 {
                let report = run_nested_terminal_chaos_scenario(seed, FaultProfile::chaos());
                assert_eq!(
                    report.map(|rep| {
                        assert_eq!(rep.final_context_items, expected_context());
                        assert_eq!(rep.splices_admitted, 4);
                        assert!(rep.post_exit_splices_admitted >= 1);
                        assert!(rep.post_exit_composite_entries >= 1);
                        assert_eq!(rep.scope_rollup.len(), 6);
                        total_post_exit_splices += rep.post_exit_splices_admitted;
                        total_post_exit_composites += rep.post_exit_composite_entries;
                        total_terminal_rejections += rep.terminal_in_degree_rejections;
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_retries += rep.retries_executed;
                        total_submitted_cancels += rep.submitted_cancels_tested;
                        total_running_cancels += rep.running_cancels_tested;
                    }),
                    Ok(())
                );
            }

            assert!(total_post_exit_splices >= 24);
            assert!(total_post_exit_composites >= 24);
            assert!(total_terminal_rejections > 0);
            assert!(total_crashes > 0);
            assert!(total_store_faults > 0);
            assert!(total_retries > 0);
            assert!(total_submitted_cancels > 0);
            assert!(total_running_cancels > 0);
        }

        #[test]
        #[ignore = "500-seed Wave 2 release chaos sweep; invoke with --ignored"]
        fn stress_500_seeds_nested_terminal_chaos() {
            let scenario = NestedTerminalChaosScenario::new().with_confluence_trials(6);
            let mut total_ticks = 0usize;
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;
            let mut total_post_exit = 0usize;
            let mut total_post_exit_comps = 0usize;
            let mut total_rejections = 0usize;
            let mut total_retries = 0usize;
            let mut total_cancels = 0usize;
            let mut total_submitted_cancels = 0usize;
            let mut total_running_cancels = 0usize;
            let mut total_confluence = 0usize;

            for seed in 1u64..=500 {
                let report = scenario.run(SimSeed(seed), FaultProfile::chaos());
                assert_eq!(
                    report.map(|rep| {
                        assert_eq!(rep.final_context_items, expected_context());
                        assert_eq!(rep.splices_admitted, 4);
                        total_ticks += rep.ticks;
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_post_exit += rep.post_exit_splices_admitted;
                        total_post_exit_comps += rep.post_exit_composite_entries;
                        total_rejections += rep.terminal_in_degree_rejections;
                        total_retries += rep.retries_executed;
                        total_cancels += rep.cancel_races_tested;
                        total_submitted_cancels += rep.submitted_cancels_tested;
                        total_running_cancels += rep.running_cancels_tested;
                        total_confluence += rep.confluence_trials_passed;
                    }),
                    Ok(()),
                    "seed {seed} failed"
                );
            }
            println!(
                "WAVE4-NT 500 seeds: ticks={total_ticks} crashes={total_crashes} store_faults={total_store_faults} post_exit_splices={total_post_exit} post_exit_composites={total_post_exit_comps} term_rejections={total_rejections} retries={total_retries} cancels={total_cancels} submitted_cancels={total_submitted_cancels} running_cancels={total_running_cancels} confluence={total_confluence}"
            );
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{EXPECTED_NESTED_TERMINAL_CONTEXT, NestedTerminalChaosScenario};
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod nested_terminal_chaos_scenario {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn reproduces_identical_report_and_context_for_any_seed(seed in any::<u64>()) {
                let first = NestedTerminalChaosScenario::new()
                    .with_confluence_trials(4)
                    .run(SimSeed(seed), FaultProfile::chaos());
                let second = NestedTerminalChaosScenario::new()
                    .with_confluence_trials(4)
                    .run(SimSeed(seed), FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
                if let Ok(rep) = first {
                    let expected: Vec<String> =
                        EXPECTED_NESTED_TERMINAL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    prop_assert_eq!(rep.final_context_items, expected);
                    prop_assert_eq!(rep.splices_admitted, 4);
                    prop_assert_eq!(rep.scope_rollup.len(), 6);
                }
            }
        }
    }
}
