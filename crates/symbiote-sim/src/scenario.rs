//! Hierarchical `WorkflowNet` `DemoScenario`, crash-recovery driver, and multi-seed sweeps.

use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, fan_out_join,
    sequence,
};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, ExecutionView, Fact, JobId, ScopeRollup, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, MAX_PLACES, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    ArtifactStore, Coordinator, DeterministicEnv, EventLogStore, ExpansionProposal,
    NoopContextSink, RuntimeError, TickKind,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::{
    OracleError, check_no_stranded_jobs, check_worker_ownership_on_completion,
    verify_producer_provenance, verify_replay_confluence,
};
use crate::ports::SimArtifactStore;
use crate::rng::{SimRng, SimSeed, SimulationSeedTriple};
use crate::store::{
    FaultyEventLogStore, SimTickStep, classify_sim_tick_outcome, drain_while_some_dyn,
    drive_ticks_until_done_dyn, load_snapshot_for_sim, retry_coord_write,
    start_session_with_retries, step_sim_worker_or_halt, step_tick_with_store_parity,
    verify_recovered_coord,
};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Build a validated `WorkflowNet` from `Option<Transition>` entries without
/// per-transition `?` branches.
pub(crate) fn build_workflow_net(
    places: Vec<PlaceId>,
    transitions: Vec<Option<Transition<CapabilityId, GuardTag>>>,
    entry: PlaceId,
    exit: PlaceId,
    terminals: Vec<PlaceId>,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    transitions
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .and_then(|trs| PetriNet::try_new(places, trs).ok())
        .and_then(|net| WorkflowNet::try_new(net, entry, exit, terminals).ok())
}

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
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SimError {
    /// Underlying [`Coordinator`] runtime operation failed.
    #[error("simulation runtime error: {0}")]
    Runtime(RuntimeError),
    /// Step-level or replay-confluence [`crate::InvariantOracle`] check failed.
    #[error("simulation oracle error: {0}")]
    Oracle(OracleError),
    /// Simulation exceeded its configured maximum tick limit without completing.
    #[error("simulation exceeded tick budget of {limit} ticks")]
    TickBudgetExceeded {
        /// Configured tick limit.
        limit: usize,
    },
    /// `Session` halted in a non-completing [`TickKind`] (`Stuck` or `Idle`).
    #[error("simulation halted without root exit in tick kind `{0}`")]
    SessionDidNotComplete(TickKind),
}

/// Deterministic summary produced by a completed simulation `Session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimReport {
    /// Seed used to initialize the simulation world.
    pub seed: SimSeed,
    /// Independent `(workflow_seed, schedule_seed, fault_seed)` triple driving this session.
    pub seed_triple: SimulationSeedTriple,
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
        fan_out_join(CAP_DRAFT, vec![CAP_CODE, CAP_TESTS], CAP_INTEGRATE).ok().and_then(
            |implement_net| {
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
                            vec![p2, p6],
                            CAP_PLAN,
                        )
                        .ok(),
                        Transition::try_composite(
                            TransitionId::const_new::<2>(),
                            vec![InputPort::dependency(p2, None)],
                            vec![p3],
                            implement_net,
                        )
                        .ok(),
                        Transition::try_atomic(
                            TransitionId::const_new::<3>(),
                            vec![InputPort::dependency(p3, None)],
                            vec![p4, p8],
                            CAP_VERIFY,
                        )
                        .ok(),
                        Transition::try_atomic(
                            TransitionId::const_new::<4>(),
                            vec![InputPort::dependency(p4, None)],
                            vec![p5],
                            CAP_SHIP,
                        )
                        .ok(),
                        Transition::try_atomic(
                            TransitionId::const_new::<5>(),
                            vec![InputPort::dependency(p6, None)],
                            vec![p7],
                            CAP_AUDIT,
                        )
                        .ok(),
                        Transition::try_atomic(
                            TransitionId::const_new::<6>(),
                            vec![InputPort::dependency(p8, None)],
                            vec![p9],
                            CAP_TELEMETRY,
                        )
                        .ok(),
                    ],
                    p1,
                    p5,
                    vec![p7, p9],
                )
            },
        )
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
        let raw = seed.as_u64();
        let seeds = SimulationSeedTriple::new(raw, raw, raw);
        self.run_with_explicit_seed_and_triple(seed, seeds, profile)
    }

    /// Execute the hierarchical splice demo using an explicit [`SimulationSeedTriple`]
    /// separating schedule/delivery (`schedule_seed`) from store/crash faults (`fault_seed`).
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if runtime execution, step invariants, tick budget,
    /// or replay confluence fail.
    pub fn run_with_seeds(
        &self,
        seeds: SimulationSeedTriple,
        profile: FaultProfile,
    ) -> Result<SimReport, SimError> {
        self.run_with_explicit_seed_and_triple(seeds.workflow_sim_seed(), seeds, profile)
    }

    fn run_with_explicit_seed_and_triple(
        &self,
        seed: SimSeed,
        seeds: SimulationSeedTriple,
        profile: FaultProfile,
    ) -> Result<SimReport, SimError> {
        Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
            |workflow| {
                let catalog = Self::build_catalog();
                let worker = Self::build_worker(seeds.schedule_sim_seed(), profile);
                let initial_context = sim_context!("goal");
                self.run_custom_with_seeds(
                    seed,
                    seeds,
                    profile,
                    workflow,
                    &catalog,
                    worker,
                    initial_context,
                )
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
        let raw = seed.as_u64();
        let seeds = SimulationSeedTriple::new(raw, raw, raw);
        self.run_custom_with_seeds(seed, seeds, profile, workflow, catalog, worker, initial_context)
    }

    #[expect(clippy::too_many_arguments, reason = "internal driver carries explicit seed triple")]
    fn run_custom_with_seeds(
        &self,
        seed: SimSeed,
        seeds: SimulationSeedTriple,
        profile: FaultProfile,
        workflow: WorkflowNet<CapabilityId, GuardTag>,
        catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
        worker: SimWorker,
        initial_context: Context<String>,
    ) -> Result<SimReport, SimError> {
        let fault_raw = seeds.fault_sim_seed().as_u64();
        let policy = SchedulerPolicy::new(self.capacity, CausalFifoRanker);
        let store = FaultyEventLogStore::new(
            SimSeed(fault_raw ^ 0x6a09_e667_f3bc_c908),
            profile.store_fault_pct,
        );
        let artifacts =
            SimArtifactStore::new(SimSeed(fault_raw ^ 0xbb67_ae85_84ca_a73b), Percent::ZERO);
        let mut coord = Coordinator::new(
            store,
            catalog.clone(),
            worker,
            DeterministicEnv::new(),
            policy,
            ContextStore::new(),
        )
        .with_artifact_store(artifacts);
        let mut store_faults_recovered = 0usize;
        start_session_with_retries(
            &mut coord,
            SessionId::const_new::<1>(),
            workflow,
            initial_context,
            GuardTag::const_new::<1>(),
            self.capacity,
            &mut store_faults_recovered,
        )
        .and_then(|()| {
            let mut driver_rng = SimRng::from_u64(fault_raw ^ 0x9e37_79b9_7f4a_7c15);
            let mut ticks = 0usize;
            let mut crashes_recovered = 0usize;
            let mut completed_tokens = Vec::new();

            drive_ticks_until_done_dyn(&mut ticks, self.max_ticks, &mut |tick_count| {
                self.step_demo_tick(
                    &mut coord,
                    catalog,
                    profile,
                    tick_count,
                    &mut driver_rng,
                    &mut store_faults_recovered,
                    &mut crashes_recovered,
                    &mut completed_tokens,
                )
            })
            .and_then(|()| {
                self.finalize_report(
                    seed,
                    seeds,
                    ticks,
                    crashes_recovered,
                    store_faults_recovered,
                    &coord,
                    &completed_tokens,
                )
            })
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "single-tick helper keeps DemoScenario runner concise"
    )]
    fn step_demo_tick(
        &self,
        coord: &mut SimCoordinator,
        catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
        profile: FaultProfile,
        tick_count: &mut usize,
        driver_rng: &mut SimRng,
        store_faults_recovered: &mut usize,
        crashes_recovered: &mut usize,
        completed_tokens: &mut Vec<symbiote_kernel::KernelToken>,
    ) -> Result<bool, SimError> {
        step_tick_with_store_parity(coord, self.capacity, tick_count, store_faults_recovered)
            .and_then(|maybe_outcome| match maybe_outcome {
                None => Ok(false),
                Some(outcome) => {
                    classify_sim_tick_outcome(outcome, true, None).and_then(|classified| {
                        match classified {
                            SimTickStep::Completed(exit_tokens) => {
                                *completed_tokens = exit_tokens;
                                Ok(true)
                            }
                            SimTickStep::Continue => self
                                .maybe_crash_and_recover(
                                    coord,
                                    catalog,
                                    profile,
                                    driver_rng,
                                    crashes_recovered,
                                )
                                .map(|()| false),
                            SimTickStep::Progressed(accepted) => self
                                .handle_progressed(
                                    coord,
                                    &accepted.payload().clone(),
                                    profile,
                                    driver_rng,
                                    store_faults_recovered,
                                )
                                .and_then(|()| {
                                    self.maybe_crash_and_recover(
                                        coord,
                                        catalog,
                                        profile,
                                        driver_rng,
                                        crashes_recovered,
                                    )
                                    .map(|()| false)
                                }),
                            SimTickStep::Blocked(kind, _) => {
                                step_sim_worker_or_halt(coord.worker_mut(), kind).and_then(|()| {
                                    self.maybe_crash_and_recover(
                                        coord,
                                        catalog,
                                        profile,
                                        driver_rng,
                                        crashes_recovered,
                                    )
                                    .map(|()| false)
                                })
                            }
                        }
                    })
                }
            })
    }

    fn maybe_crash_and_recover(
        &self,
        coord: &mut SimCoordinator,
        catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
        profile: FaultProfile,
        driver_rng: &mut SimRng,
        crashes_recovered: &mut usize,
    ) -> Result<(), SimError> {
        if *crashes_recovered < MAX_CRASHES_PER_RUN
            && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
        {
            self.crash_and_recover(coord, catalog.clone()).map(|()| {
                *crashes_recovered += 1;
            })
        } else {
            Ok(())
        }
    }

    fn handle_progressed(
        &self,
        coord: &mut SimCoordinator,
        fact: &Fact,
        profile: FaultProfile,
        driver_rng: &mut SimRng,
        store_faults_recovered: &mut usize,
    ) -> Result<(), SimError> {
        let cancelled = if let Fact::JobRunning { job, .. } = fact
            && driver_rng.chance_percent(profile.cancel_race_pct.as_u8())
        {
            retry_coord_write(
                coord,
                self.capacity,
                |c| c.request_cancel(*job),
                store_faults_recovered,
            )
            .map(|_| ())
        } else {
            Ok(())
        };

        cancelled.and_then(|()| {
            drain_while_some_dyn(&mut || {
                find_pending_retry(coord.view()).map(|(superseded, evidence_event)| {
                    retry_coord_write(
                        coord,
                        self.capacity,
                        |c| c.retry_job(superseded, evidence_event),
                        store_faults_recovered,
                    )
                    .map(|_| {
                        coord.worker_mut().notify_job_retried(superseded);
                    })
                })
            })
        })
    }

    fn crash_and_recover(
        &self,
        coord: &mut SimCoordinator,
        catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ) -> Result<(), SimError> {
        let durable_store = coord.store().clone();
        let durable_contexts = coord.contexts().clone();
        let durable_artifacts = coord.artifacts().clone();
        let surviving_worker = coord.worker().clone();

        let recovered = Coordinator::recover(
            durable_store,
            catalog,
            surviving_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(self.capacity, CausalFifoRanker),
            durable_contexts,
        )
        .map(|c| c.with_artifact_store(durable_artifacts));
        verify_recovered_coord(recovered, self.capacity).map(|next| {
            *coord = next;
        })
    }

    #[expect(clippy::too_many_arguments, reason = "internal report assembly carries seed triple")]
    fn finalize_report<S: EventLogStore, A: ArtifactStore>(
        &self,
        seed: SimSeed,
        seed_triple: SimulationSeedTriple,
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
            NoopContextSink,
            A,
        >,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<SimReport, SimError> {
        check_no_stranded_jobs(coord.view())
            .and_then(|()| check_worker_ownership_on_completion(coord.worker(), coord.view()))
            .and_then(|()| verify_producer_provenance(&coord.view(), coord.artifacts()))
            .map_err(SimError::Oracle)
            .and_then(|_| load_snapshot_for_sim(coord.store()))
            .and_then(|snapshot| {
                verify_replay_confluence(
                    &snapshot,
                    seed_triple.fault_sim_seed().as_u64() ^ 0x51a7_c0de_cafe_beef,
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
                            Fact::SessionStarted { .. }
                            | Fact::JobCreated { .. }
                            | Fact::CompositeEntered { .. }
                            | Fact::CompositeEntryRejected { .. }
                            | Fact::CompositeExited { .. }
                            | Fact::JobSubmitted { .. }
                            | Fact::JobRunning { .. }
                            | Fact::JobInDoubt { .. }
                            | Fact::RetryEvidenceRecorded { .. }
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

                    let final_context_items = exit_tokens
                        .first()
                        .and_then(|tok| coord.contexts().get(*tok.data()))
                        .map_or_default(|ctx| ctx.items().to_vec());

                    SimReport {
                        seed,
                        seed_triple,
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
    NoopContextSink,
    SimArtifactStore,
>;

/// Only live evidence for the current doubt can authorize reconciliation.
/// A failed job may be retryable, but it needs its failure event instead.
pub(crate) fn find_pending_retry(view: ExecutionView<'_>) -> Option<(JobId, EventId)> {
    for accepted in view.event_log().accepted() {
        if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload()
            && view.current_retry_evidence(*job).contains(&accepted.id())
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

/// Run the hierarchical dynamic-splice simulation demo with an explicit
/// [`SimulationSeedTriple`] separating workflow, schedule, and fault streams.
///
/// # Errors
///
/// Returns [`SimError`] if execution, step invariants, or replay confluence fail.
pub fn run_hierarchical_splice_demo_with_seeds(
    seeds: SimulationSeedTriple,
    profile: FaultProfile,
) -> Result<SimReport, SimError> {
    DemoScenario::new().run_with_seeds(seeds, profile)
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
    (0..count)
        .map(|offset| run_hierarchical_splice_demo(start_seed.wrapping_add(offset), profile))
        .collect()
}

/// Build a valid inline `WorkflowNet` with `(MAX_PLACES / 2) + 3` places that
/// executes only two atomic transitions on the happy path (`GuardTag(1)`), so
/// two concurrent inline proposals overflow `MAX_PLACES` and exercise both
/// `Fact::SpliceAdmitted` and `Fact::SpliceRejected` under chaos.
fn build_half_capacity_inline_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    const TOTAL_PLACES_USIZE: usize = (MAX_PLACES / 2) + 3;
    const PAD_FANOUT: usize = 64;
    let total_places = u16::try_from(TOTAL_PLACES_USIZE).ok();
    let pad_places = TOTAL_PLACES_USIZE - 3;
    let pad_transitions = pad_places.div_ceil(PAD_FANOUT);
    let p_entry = PlaceId::const_new::<1>();
    let p_decision = PlaceId::const_new::<2>();
    let p_exit = PlaceId::const_new::<3>();

    total_places.and_then(|total_places| {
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
            .ok(),
        );
        transitions.push(
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p_decision, Some(GuardTag::const_new::<1>()))],
                vec![p_exit],
                CAP_REMEDIATE,
            )
            .ok(),
        );

        let mut terminals = Vec::with_capacity(pad_places);
        let mut next_place_raw = 4u16;
        for chunk_idx in 0..pad_transitions {
            let remaining = usize::from(total_places - next_place_raw + 1);
            let chunk_len = remaining.min(PAD_FANOUT);
            let chunk_places: Option<Vec<PlaceId>> = (0..chunk_len)
                .map(|offset| {
                    PlaceId::try_from_u16(next_place_raw + u16::try_from(offset).unwrap_or(0))
                })
                .collect();
            next_place_raw += u16::try_from(chunk_len).unwrap_or(0);
            let idx_u16 = u16::try_from(chunk_idx).ok();
            let tr = chunk_places.zip(idx_u16).and_then(|(outs, idx)| {
                places.extend_from_slice(&outs);
                terminals.extend_from_slice(&outs);
                TransitionId::try_from_u16(3 + idx).zip(GuardTag::try_from_u16(2 + idx)).and_then(
                    |(tr_id, guard)| {
                        Transition::try_atomic(
                            tr_id,
                            vec![InputPort::dependency(p_decision, Some(guard))],
                            outs,
                            CAP_AUDIT,
                        )
                        .ok()
                    },
                )
            });
            transitions.push(tr);
        }

        build_workflow_net(places, transitions, p_entry, p_exit, terminals)
    })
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

    build_workflow_net(
        vec![p1, p2, p3, p4, p5, p6, p7, p8],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p5, p7],
                CAP_PLAN,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p3],
                CAP_VERIFY,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CAP_SHIP,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p5, None)],
                vec![p6],
                CAP_CODE,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<5>(),
                vec![InputPort::dependency(p7, None)],
                vec![p8],
                CAP_TESTS,
            )
            .ok(),
        ],
        p1,
        p4,
        vec![p6, p8],
    )
}

pub(crate) fn run_concurrent_splice_overflow_with_trials(
    seed: u64,
    profile: FaultProfile,
    confluence_trials: usize,
) -> Result<SimReport, SimError> {
    build_concurrent_overflow_workflow()
        .zip(build_half_capacity_inline_workflow())
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
        .and_then(|(workflow, half_wf)| {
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

            let initial_context = sim_context!("goal");
            DemoScenario::new().with_confluence_trials(confluence_trials).run_custom(
                SimSeed(seed),
                profile,
                workflow,
                &InMemoryPatternCatalog::new(),
                worker,
                initial_context,
            )
        })
}

#[cfg(test)]
#[path = "../tests/unit/scenario.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/scenario.rs"]
mod proptests;
