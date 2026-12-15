//! Hierarchical `WorkflowNet` `DemoScenario`, crash-recovery driver, and multi-seed sweeps.

use core::fmt;
use std::collections::BTreeSet;

use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, fan_out_join,
    sequence,
};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, ExecutionView, Fact, JobId, JobPhase, ScopeRollup, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, MAX_PLACES, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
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
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Capability identifier for the root `Plan` transition.
pub const CAP_PLAN: CapabilityId = CapabilityId::const_new::<1>();
/// Capability identifier for the composite `Implement` `draft` starter transition.
pub const CAP_DRAFT: CapabilityId = CapabilityId::const_new::<2>();
/// Capability identifier for the composite `Implement` parallel `code` transition.
pub const CAP_CODE: CapabilityId = CapabilityId::const_new::<3>();
/// Capability identifier for the composite `Implement` parallel `tests` transition.
pub const CAP_TESTS: CapabilityId = CapabilityId::const_new::<4>();
/// Capability identifier for the composite `Implement` `integrate` join transition.
pub const CAP_INTEGRATE: CapabilityId = CapabilityId::const_new::<5>();
/// Capability identifier for the root `Verify` transition.
pub const CAP_VERIFY: CapabilityId = CapabilityId::const_new::<6>();
/// Capability identifier for the root `Ship` transition.
pub const CAP_SHIP: CapabilityId = CapabilityId::const_new::<7>();
/// Capability identifier inside the distilled `PatternCatalog` remediation `Pattern`.
pub const CAP_REMEDIATE: CapabilityId = CapabilityId::const_new::<8>();
/// Capability identifier inside the `Inline` post-verification `WorkflowNet`.
pub const CAP_INLINE_CHECK: CapabilityId = CapabilityId::const_new::<9>();
/// Capability identifier for the non-returning `Terminal` `Audit` side-branch.
pub const CAP_AUDIT: CapabilityId = CapabilityId::const_new::<10>();
/// Capability identifier for the non-returning `Terminal` `Telemetry` side-branch.
pub const CAP_TELEMETRY: CapabilityId = CapabilityId::const_new::<11>();

/// Canonical `PatternId` string registered for the distilled remediation `Pattern`.
pub const REMEDIATION_PATTERN_NAME: &str = "remediation/distilled";

/// Exact deterministic `Context` sequence produced at root `exit` by [`DemoScenario`].
pub const EXPECTED_DEMO_CONTEXT: [&str; 10] = [
    "goal",
    "plan",
    "remediate",
    "draft",
    "code",
    "tests",
    "integrate",
    "verify",
    "inline-check",
    "ship",
];

const MAX_CRASHES_PER_RUN: usize = 16;

/// Typed simulation error returned by [`DemoScenario`] and seed sweeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimError {
    /// Underlying [`Coordinator`] runtime operation failed.
    Runtime(RuntimeError),
    /// Step-level or replay-confluence [`crate::InvariantOracle`] check failed.
    Oracle(OracleError),
    /// Simulation exceeded its configured maximum tick limit without completing.
    TickBudgetExceeded {
        /// Configured tick limit.
        limit: usize,
    },
    /// `Session` halted in a non-completing [`TickKind`] (`Stuck` or `Idle`).
    SessionDidNotComplete(TickKind),
}

impl fmt::Display for SimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Runtime(err) => write!(f, "simulation runtime error: {err}"),
            Self::Oracle(err) => write!(f, "simulation oracle error: {err}"),
            Self::TickBudgetExceeded { limit } => {
                write!(f, "simulation exceeded tick budget of {limit} ticks")
            }
            Self::SessionDidNotComplete(kind) => {
                write!(f, "simulation halted without root exit in tick kind `{kind}`")
            }
        }
    }
}

impl core::error::Error for SimError {}

/// Deterministic summary produced by a completed simulation `Session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimReport {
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
    /// Count of transient `EventLogStore` persistence faults recovered without losing state.
    pub store_faults_recovered: usize,
    /// Count of dynamic `SpliceAdmitted` facts committed during the `Session`.
    pub splices_admitted: usize,
    /// Count of inadmissible `SpliceRejected` facts recorded during the `Session`.
    pub splices_rejected: usize,
    /// Count of `JobRetried` facts committed after accepted `RetrySafetyEvidence`.
    pub retries_executed: usize,
    /// Count of cooperative cancellation races initiated via [`Coordinator::request_cancel`].
    pub cancel_races_tested: usize,
    /// Count of random causal linearizations verified by [`verify_replay_confluence`].
    pub confluence_trials_passed: usize,
    /// Final accumulated `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
    /// Final hierarchical [`ScopeRollup`] across every `ScopeInstance`.
    pub scope_rollup: Vec<ScopeRollup>,
}

/// Configurable multi-level hierarchical `WorkflowNet` simulation harness.
///
/// Builds `Plan -> Composite(Implement: fan_out_join(draft, [code, tests], integrate)) -> Verify -> Ship`
/// alongside two non-returning `Terminal` side-branches (`Audit`, `Telemetry`),
/// registers a distilled remediation `Pattern` in `InMemoryPatternCatalog`,
/// drives [`Coordinator::tick`] under a seeded [`FaultProfile`], and verifies
/// both per-tick invariants and post-run causal replay confluence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemoScenario {
    capacity: Capacity,
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for DemoScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl DemoScenario {
    /// Construct a [`DemoScenario`] with default capacity (`4`), `12` confluence trials, and `2048` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { capacity: Capacity::const_new::<4>(), confluence_trials: 12, max_ticks: 2048 }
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

    /// Build the hierarchical demo `WorkflowNet`.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let implement_net =
            fan_out_join(CAP_DRAFT, vec![CAP_CODE, CAP_TESTS], CAP_INTEGRATE).ok()?;
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let p7 = PlaceId::const_new::<7>();
        let p8 = PlaceId::const_new::<8>();
        let p9 = PlaceId::const_new::<9>();

        let t_plan = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p6],
            CAP_PLAN,
        )
        .ok()?;
        let t_impl = Transition::try_composite(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p3],
            implement_net,
        )
        .ok()?;
        let t_verify = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4, p8],
            CAP_VERIFY,
        )
        .ok()?;
        let t_ship = Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, None)],
            vec![p5],
            CAP_SHIP,
        )
        .ok()?;
        let t_audit = Transition::try_atomic(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p6, None)],
            vec![p7],
            CAP_AUDIT,
        )
        .ok()?;
        let t_telemetry = Transition::try_atomic(
            TransitionId::const_new::<6>(),
            vec![InputPort::dependency(p8, None)],
            vec![p9],
            CAP_TELEMETRY,
        )
        .ok()?;

        let net = PetriNet::try_new(
            vec![p1, p2, p3, p4, p5, p6, p7, p8, p9],
            vec![t_plan, t_impl, t_verify, t_ship, t_audit, t_telemetry],
        )
        .ok()?;
        WorkflowNet::try_new(net, p1, p5, vec![p7, p9]).ok()
    }

    /// Build the demo `InMemoryPatternCatalog` containing the distilled remediation `Pattern`.
    #[must_use]
    pub fn build_catalog() -> InMemoryPatternCatalog<CapabilityId, GuardTag> {
        let mut catalog = InMemoryPatternCatalog::new();
        let pattern_id = PatternId::try_new(REMEDIATION_PATTERN_NAME.to_owned()).ok();
        let remediation_wf = sequence(vec![CAP_REMEDIATE]).ok();
        drop(pattern_id.zip(remediation_wf).map(|(id, wf)| {
            catalog.register(Pattern::new(id, PatternVersion::const_new::<1>(), wf))
        }));
        catalog
    }

    /// Construct a [`SimWorker`] configured with all demo capability behaviors and dynamic splices.
    #[must_use]
    pub fn build_worker(seed: SimSeed, profile: FaultProfile) -> SimWorker {
        let mut worker = SimWorker::new(seed, profile);
        let plan_behavior = CapabilityBehavior {
            expansion: PatternId::try_new(REMEDIATION_PATTERN_NAME.to_owned()).ok().map(|id| {
                ExpansionProposal::PatternRef {
                    id,
                    version: Some(PatternVersion::const_new::<1>()),
                }
            }),
            expand_once: true,
            ..CapabilityBehavior::ok("plan")
        };
        let verify_behavior = CapabilityBehavior {
            expansion: sequence(vec![CAP_INLINE_CHECK]).ok().map(ExpansionProposal::Inline),
            expand_once: true,
            ..CapabilityBehavior::ok("verify")
        };

        let _ = worker
            .register_capability(CAP_PLAN, plan_behavior)
            .register_capability(CAP_REMEDIATE, CapabilityBehavior::ok("remediate"))
            .register_capability(CAP_DRAFT, CapabilityBehavior::ok("draft"))
            .register_capability(CAP_CODE, CapabilityBehavior::ok("code"))
            .register_capability(CAP_TESTS, CapabilityBehavior::ok("tests"))
            .register_capability(CAP_INTEGRATE, CapabilityBehavior::ok("integrate"))
            .register_capability(CAP_VERIFY, verify_behavior)
            .register_capability(CAP_INLINE_CHECK, CapabilityBehavior::ok("inline-check"))
            .register_capability(CAP_SHIP, CapabilityBehavior::ok("ship"))
            .register_capability(CAP_AUDIT, CapabilityBehavior::ok("audit").isolated())
            .register_capability(CAP_TELEMETRY, CapabilityBehavior::ok("telemetry").isolated());
        worker
    }

    /// Execute the hierarchical splice demo under `seed` and `profile`.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if runtime execution, step invariants, tick budget,
    /// or replay confluence fail.
    pub fn run(&self, seed: SimSeed, profile: FaultProfile) -> Result<SimReport, SimError> {
        Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
            |workflow| {
                let catalog = Self::build_catalog();
                let worker = Self::build_worker(seed, profile);
                let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
                self.run_custom(seed, profile, workflow, &catalog, worker, initial_context)
            },
        )
    }

    /// Execute any custom `WorkflowNet`, `PatternCatalog`, and [`SimWorker`] through the
    /// crash-recovering simulation driver with per-tick invariant checks and replay confluence.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if runtime execution, step invariants, tick budget,
    /// root completion, or replay confluence fail.
    pub fn run_custom(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
        worker: SimWorker,
        initial_context: Context<String>,
    ) -> Result<SimReport, SimError> {
        let policy = SchedulerPolicy::new(self.capacity, CausalFifoRanker);
        let store = FaultyEventLogStore::new(
            SimSeed(seed.as_u64() ^ 0x6a09_e667_f3bc_c908),
            profile.store_fault_pct,
        );
        let mut coord = Coordinator::new(
            store,
            catalog.clone(),
            worker,
            DeterministicEnv::new(),
            policy,
            ContextStore::new(),
        );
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

        let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0x9e37_79b9_7f4a_7c15);
        let mut cancel_attempted: BTreeSet<JobId> = BTreeSet::new();
        let mut ticks = 0usize;
        let mut crashes_recovered = 0usize;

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
                TickOutcome::Progressed(accepted) => {
                    self.handle_progressed(
                        &mut coord,
                        &accepted.payload().clone(),
                        profile,
                        &mut driver_rng,
                        &mut cancel_attempted,
                        &mut store_faults_recovered,
                    )?;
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
                coord = self.crash_and_recover(coord, catalog.clone())?;
                crashes_recovered += 1;
            }
        }

        Err(SimError::TickBudgetExceeded { limit: self.max_ticks })
    }

    fn handle_progressed(
        &self,
        coord: &mut SimCoordinator,
        fact: &Fact,
        profile: FaultProfile,
        driver_rng: &mut SimRng,
        cancel_attempted: &mut BTreeSet<JobId>,
        store_faults_recovered: &mut usize,
    ) -> Result<(), SimError> {
        let capacity = self.capacity;
        if let Fact::JobRunning { job, .. } = fact
            && cancel_attempted.insert(*job)
            && driver_rng.chance_percent(profile.cancel_race_pct.as_u8())
        {
            drop(retry_store_write(
                coord,
                |c| c.request_cancel(*job),
                |c| {
                    check_step_invariants(&c.view(), capacity)?;
                    check_store_parity(&c.view(), c.store())
                },
                store_faults_recovered,
            )?);
            check_step_invariants(&coord.view(), self.capacity).map_err(SimError::Oracle)?;
            check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
        }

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
            check_step_invariants(&coord.view(), self.capacity).map_err(SimError::Oracle)?;
            check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
        }
        Ok(())
    }

    fn crash_and_recover(
        &self,
        coord: SimCoordinator,
        catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ) -> Result<SimCoordinator, SimError> {
        let durable_store = coord.store().clone();
        let durable_contexts = coord.contexts().clone();
        let surviving_worker = coord.worker().clone();
        drop(coord);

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
        Ok(recovered)
    }

    fn finalize_report<S: EventLogStore>(
        &self,
        seed: SimSeed,
        ticks: usize,
        crashes_recovered: usize,
        store_faults_recovered: usize,
        coord: &Coordinator<
            String,
            S,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            SimWorker,
            DeterministicEnv,
            CausalFifoRanker,
        >,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<SimReport, SimError> {
        let snapshot = coord
            .store()
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
        verify_replay_confluence(
            &snapshot,
            seed.as_u64() ^ 0x51a7_c0de_cafe_beef,
            self.confluence_trials,
        )
        .map_err(SimError::Oracle)
        .map(|confluence| {
            let mut splices_admitted = 0usize;
            let mut splices_rejected = 0usize;
            let mut retries_executed = 0usize;
            let mut cancel_races_tested = 0usize;
            for accepted in &snapshot.accepted {
                match accepted.payload() {
                    Fact::SpliceAdmitted { .. } => splices_admitted += 1,
                    Fact::SpliceRejected { .. } => splices_rejected += 1,
                    Fact::JobRetried { .. } => retries_executed += 1,
                    Fact::CancelRequested { .. } => cancel_races_tested += 1,
                    _ => {}
                }
            }

            let final_context_items = exit_tokens
                .first()
                .and_then(|tok| coord.contexts().get(*tok.data()))
                .map_or_default(|ctx| ctx.items().to_vec());

            SimReport {
                seed,
                ticks,
                accepted_events: snapshot.accepted.len(),
                rejected_events: snapshot.rejected.len(),
                crashes_recovered,
                store_faults_recovered,
                splices_admitted,
                splices_rejected,
                retries_executed,
                cancel_races_tested,
                confluence_trials_passed: confluence.trials_passed,
                final_context_items,
                scope_rollup: coord.view().scope_rollup(),
            }
        })
    }
}

type SimCoordinator = Coordinator<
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

/// Run the hierarchical dynamic-splice simulation demo for a single `seed` and `profile`.
///
/// # Errors
///
/// Returns [`SimError`] if execution, step invariants, or replay confluence fail.
pub fn run_hierarchical_splice_demo(
    seed: u64,
    profile: FaultProfile,
) -> Result<SimReport, SimError> {
    DemoScenario::new().run(SimSeed(seed), profile)
}

/// Execute [`run_hierarchical_splice_demo`] across `count` consecutive seeds starting at `start_seed`.
///
/// # Errors
///
/// Returns the first [`SimError`] encountered on any seed in the sweep.
pub fn run_seed_sweep(
    start_seed: u64,
    count: u64,
    profile: FaultProfile,
) -> Result<Vec<SimReport>, SimError> {
    let mut reports = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for offset in 0..count {
        reports.push(run_hierarchical_splice_demo(start_seed.wrapping_add(offset), profile)?);
    }
    Ok(reports)
}

/// Build a valid inline `WorkflowNet` with `(MAX_PLACES / 2) + 3` places that
/// executes only two atomic transitions on the happy path (`GuardTag(1)`), so
/// two concurrent inline proposals overflow `MAX_PLACES` and exercise both
/// `Fact::SpliceAdmitted` and `Fact::SpliceRejected` under chaos.
fn build_half_capacity_inline_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    const TOTAL_PLACES_USIZE: usize = (MAX_PLACES / 2) + 3;
    const PAD_FANOUT: usize = 64;
    let total_places = u16::try_from(TOTAL_PLACES_USIZE).ok()?;
    let pad_places = TOTAL_PLACES_USIZE - 3;
    let pad_transitions = pad_places.div_ceil(PAD_FANOUT);
    let p_entry = PlaceId::const_new::<1>();
    let p_decision = PlaceId::const_new::<2>();
    let p_exit = PlaceId::const_new::<3>();

    let mut places = Vec::with_capacity(TOTAL_PLACES_USIZE);
    places.push(p_entry);
    places.push(p_decision);
    places.push(p_exit);

    let mut transitions = Vec::with_capacity(2 + pad_transitions);
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p_entry, None)],
            vec![p_decision],
            CAP_INLINE_CHECK,
        )
        .ok()?,
    );
    transitions.push(
        Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p_decision, Some(GuardTag::const_new::<1>()))],
            vec![p_exit],
            CAP_REMEDIATE,
        )
        .ok()?,
    );

    let mut terminals = Vec::with_capacity(pad_places);
    let mut next_place_raw = 4u16;
    for chunk_idx in 0..pad_transitions {
        let remaining = usize::from(total_places - next_place_raw + 1);
        let chunk_len = remaining.min(PAD_FANOUT);
        let mut outs = Vec::with_capacity(chunk_len);
        for _ in 0..chunk_len {
            let place = PlaceId::try_new(next_place_raw).ok()?;
            next_place_raw += 1;
            places.push(place);
            terminals.push(place);
            outs.push(place);
        }
        let tr_id = TransitionId::try_new(3 + u16::try_from(chunk_idx).ok()?).ok()?;
        let guard = GuardTag::try_new(2 + u16::try_from(chunk_idx).ok()?).ok()?;
        transitions.push(
            Transition::try_atomic(
                tr_id,
                vec![InputPort::dependency(p_decision, Some(guard))],
                outs,
                CAP_AUDIT,
            )
            .ok()?,
        );
    }

    let net = PetriNet::try_new(places, transitions).ok()?;
    WorkflowNet::try_new(net, p_entry, p_exit, terminals).ok()
}

/// Run a two-branch concurrent inline `Splice` overflow scenario under `seed`
/// and `profile`, admitting the first inline `WorkflowNet` and rejecting the
/// second via `Fact::SpliceRejected` (`PlaceLimitExceeded`) under chaos,
/// transient store faults, mid-flight `Coordinator::recover`, and 15-field
/// `StateFingerprint` replay confluence.
///
/// # Errors
///
/// Returns [`SimError`] if execution, invariants, store parity, or replay confluence fail.
pub fn run_concurrent_splice_overflow_chaos(
    seed: u64,
    profile: FaultProfile,
) -> Result<SimReport, SimError> {
    run_concurrent_splice_overflow_with_trials(seed, profile, 12)
}

fn build_concurrent_overflow_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();

    let t_plan = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p5, p7],
        CAP_PLAN,
    )
    .ok()?;
    let t_verify = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p3],
        CAP_VERIFY,
    )
    .ok()?;
    let t_ship = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        CAP_SHIP,
    )
    .ok()?;
    let t_branch_a = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p5, None)],
        vec![p6],
        CAP_CODE,
    )
    .ok()?;
    let t_branch_b = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p7, None)],
        vec![p8],
        CAP_TESTS,
    )
    .ok()?;

    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6, p7, p8],
        vec![t_plan, t_verify, t_ship, t_branch_a, t_branch_b],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p4, vec![p6, p8]).ok()
}

pub(crate) fn run_concurrent_splice_overflow_with_trials(
    seed: u64,
    profile: FaultProfile,
    confluence_trials: usize,
) -> Result<SimReport, SimError> {
    let workflow = build_concurrent_overflow_workflow()
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let half_wf = build_half_capacity_inline_workflow()
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let mut worker = SimWorker::new(SimSeed(seed), profile);
    let _ = worker
        .register_capability(CAP_PLAN, CapabilityBehavior::ok("plan"))
        .register_capability(CAP_VERIFY, CapabilityBehavior::ok("verify"))
        .register_capability(CAP_SHIP, CapabilityBehavior::ok("ship"))
        .register_capability(
            CAP_CODE,
            CapabilityBehavior::ok("code")
                .with_expansion(ExpansionProposal::Inline(half_wf.clone()), true),
        )
        .register_capability(
            CAP_TESTS,
            CapabilityBehavior::ok("tests")
                .with_expansion(ExpansionProposal::Inline(half_wf), true),
        )
        .register_capability(CAP_INLINE_CHECK, CapabilityBehavior::ok("splice-router"))
        .register_capability(CAP_REMEDIATE, CapabilityBehavior::ok("splice-take"));

    let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
    DemoScenario::new().with_confluence_trials(confluence_trials).run_custom(
        SimSeed(seed),
        profile,
        workflow,
        &InMemoryPatternCatalog::new(),
        worker,
        initial_context,
    )
}

#[cfg(test)]
mod tests {
    use symbiote_atlas::{InMemoryPatternCatalog, guarded_branch};
    use symbiote_context::Context;
    use symbiote_kernel::{CapabilityId, KernelError, ROOT_SCOPE_ID, RevisionId, ScopeInstanceId};
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{RuntimeError, TickKind};
    use symbiote_scheduler::Capacity;

    use super::{
        CAP_PLAN, DemoScenario, EXPECTED_DEMO_CONTEXT, SimError, run_hierarchical_splice_demo,
        run_seed_sweep,
    };
    use crate::fault::{FaultProfile, Percent};
    use crate::oracle::OracleError;
    use crate::rng::SimSeed;
    use crate::worker::{CancelRaceMode, CapabilityBehavior, SimWorker};

    fn expected_context() -> Vec<String> {
        EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
    }

    mod sim_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let cases = [
                SimError::Runtime(RuntimeError::Kernel(KernelError::SessionNotStarted)),
                SimError::Oracle(OracleError::StateMismatch { field: "scope_rollup" }),
                SimError::TickBudgetExceeded { limit: 10 },
                SimError::SessionDidNotComplete(TickKind::Stuck),
            ];
            for err in cases {
                assert_eq!(err.clone(), err);
                assert_ne!(format!("{err:?}"), "");
                assert_ne!(err.to_string(), "");
            }
        }
    }

    mod demo_scenario {
        use super::*;

        #[test]
        fn clean_run_executes_hierarchical_composite_and_both_dynamic_splices() {
            let scenario = DemoScenario::default()
                .with_capacity(Capacity::const_new::<4>())
                .with_confluence_trials(8)
                .with_max_ticks(512);
            let report = scenario.run(SimSeed(1), FaultProfile::clean());
            assert_eq!(
                report.map(|rep| {
                    assert_eq!(rep.seed, SimSeed(1));
                    assert_eq!(rep.crashes_recovered, 0);
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.retries_executed, 0);
                    assert_eq!(rep.cancel_races_tested, 0);
                    assert_eq!(rep.rejected_events, 0);
                    assert_eq!(rep.confluence_trials_passed, 8);
                    assert_eq!(rep.final_context_items, expected_context());
                    assert_eq!(rep.scope_rollup.len(), 2);
                    assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
                    assert_eq!(rep.scope_rollup[0].revision, RevisionId::const_new::<3>());
                    assert!(rep.scope_rollup[0].output_state.is_returned());
                    assert!(rep.scope_rollup[0].drain_state.is_drained());
                    assert_eq!(rep.scope_rollup[1].scope_id, ScopeInstanceId::const_new::<2>());
                    assert!(rep.scope_rollup[1].output_state.is_returned());
                    assert!(rep.scope_rollup[1].drain_state.is_drained());
                }),
                Ok(())
            );
        }

        #[test]
        fn detects_tick_budget_exceeded_stuck_and_idle_halts() {
            let budget_err =
                DemoScenario::new().with_max_ticks(3).run(SimSeed(1), FaultProfile::clean());
            assert_eq!(budget_err, Err(SimError::TickBudgetExceeded { limit: 3 }));

            // Unmatched guarded token triggers SessionDidNotComplete(Stuck).
            let stuck_wf = guarded_branch(
                CAP_PLAN,
                vec![(GuardTag::const_new::<9>(), CapabilityId::const_new::<2>())],
                None,
            )
            .ok();
            let init = Context::try_new(vec!["goal".to_owned()]).ok();
            let checked = stuck_wf.zip(init).map(|(wf, ctx)| {
                let mut worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
                let _ = worker.register_capability(
                    CAP_PLAN,
                    CapabilityBehavior::ok("router").with_outcome(GuardTag::const_new::<1>()),
                );
                let res = DemoScenario::new().run_custom(
                    SimSeed(1),
                    FaultProfile::clean(),
                    wf,
                    &InMemoryPatternCatalog::new(),
                    worker,
                    ctx,
                );
                assert_eq!(res, Err(SimError::SessionDidNotComplete(TickKind::Stuck)));
            });
            assert_eq!(checked, Some(()));

            // Single atomic step cancelled with AlwaysAckFirst halts in Idle without root exit.
            let linear_wf = symbiote_atlas::sequence(vec![CAP_PLAN]).ok();
            let init2 = Context::try_new(vec!["goal".to_owned()]).ok();
            let checked_idle = linear_wf.zip(init2).map(|(wf, ctx)| {
                let profile =
                    FaultProfile { cancel_race_pct: Percent::HUNDRED, ..FaultProfile::clean() };
                let worker = SimWorker::new(SimSeed(2), profile)
                    .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                let res = DemoScenario::new().run_custom(
                    SimSeed(2),
                    profile,
                    wf,
                    &InMemoryPatternCatalog::new(),
                    worker,
                    ctx,
                );
                assert_eq!(res, Err(SimError::SessionDidNotComplete(TickKind::Idle)));
            });
            assert_eq!(checked_idle, Some(()));
        }

        #[test]
        fn finalize_report_propagates_snapshot_load_error() {
            use symbiote_context::ContextStore;
            use symbiote_event_log::{Accepted, EventId};
            use symbiote_kernel::Fact;
            use symbiote_runtime::{
                Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, StoreError,
            };
            use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

            struct FailingSnapshotStore;

            impl EventLogStore for FailingSnapshotStore {
                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    Err(StoreError::Backend("snapshot read failed".to_owned()))
                }

                fn persist_accepted(&mut self, _event: &Accepted<Fact>) -> Result<(), StoreError> {
                    Ok(())
                }

                fn persist_rejected(
                    &mut self,
                    _id: EventId,
                    _reason: &str,
                ) -> Result<(), StoreError> {
                    Ok(())
                }
            }

            let coord = Coordinator::new(
                FailingSnapshotStore,
                InMemoryPatternCatalog::new(),
                SimWorker::new(SimSeed(1), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ContextStore::new(),
            );
            let res = DemoScenario::new().finalize_report(SimSeed(1), 1, 0, 0, &coord, &[]);
            assert_eq!(
                res,
                Err(SimError::Runtime(RuntimeError::Store(StoreError::Backend(
                    "snapshot read failed".to_owned(),
                ))))
            );
        }
    }

    mod run_seed_sweep {
        use super::*;

        #[test]
        fn fifty_plus_chaos_seeds_complete_with_identical_context_and_exercise_all_faults() {
            let sweep = run_seed_sweep(1, 56, FaultProfile::chaos());
            assert_eq!(
                sweep.map(|reports| {
                    assert_eq!(reports.len(), 56);
                    let mut total_crashes = 0usize;
                    let mut total_store_faults = 0usize;
                    let mut total_splices_rejected = 0usize;
                    let mut total_retries = 0usize;
                    let mut total_cancels = 0usize;
                    let mut total_rejected = 0usize;

                    for (idx, rep) in reports.iter().enumerate() {
                        assert_eq!(rep.seed, SimSeed(1 + idx as u64));
                        assert_eq!(rep.splices_admitted, 2);
                        assert_eq!(rep.confluence_trials_passed, 12);
                        assert_eq!(rep.final_context_items, expected_context());
                        assert_eq!(rep.scope_rollup.len(), 2);
                        assert!(rep.scope_rollup.iter().all(|r| {
                            r.output_state.is_returned()
                                && r.drain_state.is_drained()
                                && r.open_jobs == 0
                        }));
                        total_crashes += rep.crashes_recovered;
                        total_store_faults += rep.store_faults_recovered;
                        total_splices_rejected += rep.splices_rejected;
                        total_retries += rep.retries_executed;
                        total_cancels += rep.cancel_races_tested;
                        total_rejected += rep.rejected_events;
                    }

                    assert!(total_crashes > 0);
                    assert!(total_store_faults > 0);
                    assert!(total_splices_rejected > 0);
                    assert!(total_retries > 0);
                    assert!(total_cancels > 0);
                    assert!(total_rejected > 0);
                }),
                Ok(())
            );

            // Determinism: identical seed + profile produces byte-for-byte identical SimReport.
            let first = run_hierarchical_splice_demo(2026, FaultProfile::chaos());
            let second = run_hierarchical_splice_demo(2026, FaultProfile::chaos());
            assert_eq!(first, second);
        }

        #[test]
        fn concurrent_splice_overflow_admits_first_and_rejects_second_under_chaos() {
            let expected: Vec<String> =
                ["goal", "plan", "verify", "ship"].into_iter().map(ToOwned::to_owned).collect();

            let mut total_store_faults = 0usize;
            let mut total_crashes = 0usize;
            for seed in 1u64..=12 {
                let rep =
                    super::super::run_concurrent_splice_overflow_chaos(seed, FaultProfile::chaos());
                assert_eq!(
                    rep.map(|r| {
                        assert_eq!(r.splices_admitted, 1);
                        assert_eq!(r.splices_rejected, 1);
                        assert_eq!(r.confluence_trials_passed, 12);
                        assert_eq!(r.final_context_items, expected);
                        total_store_faults += r.store_faults_recovered;
                        total_crashes += r.crashes_recovered;
                    }),
                    Ok(())
                );
            }
            assert!(total_store_faults > 0);
            assert!(total_crashes > 0);
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{DemoScenario, EXPECTED_DEMO_CONTEXT, run_hierarchical_splice_demo};
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod demo_scenario {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn any_seed_under_chaos_completes_with_canonical_context_and_replays_deterministically(
                seed in any::<u64>(),
            ) {
                let first = DemoScenario::new()
                    .with_confluence_trials(4)
                    .run(SimSeed(seed), FaultProfile::chaos());
                let second = DemoScenario::new()
                    .with_confluence_trials(4)
                    .run(SimSeed(seed), FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
                if let Ok(rep) = first {
                    let expected: Vec<String> =
                        EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    prop_assert_eq!(rep.final_context_items, expected);
                    prop_assert_eq!(rep.splices_admitted, 2);
                    prop_assert_eq!(rep.confluence_trials_passed, 4);
                }
            }
        }
    }

    mod run_hierarchical_splice_demo {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn clean_profile_produces_identical_report_across_all_seeds(seed in any::<u64>()) {
                let report = run_hierarchical_splice_demo(seed, FaultProfile::clean());
                prop_assert!(report.is_ok());
                if let Ok(rep) = report {
                    let expected: Vec<String> =
                        EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    prop_assert_eq!(rep.final_context_items, expected);
                    prop_assert_eq!(rep.crashes_recovered, 0);
                    prop_assert_eq!(rep.rejected_events, 0);
                    prop_assert_eq!(rep.splices_admitted, 2);
                }
            }
        }
    }
}
