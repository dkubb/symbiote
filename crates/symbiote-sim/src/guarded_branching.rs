//! Dynamic guarded conflict branching, `Control` vs. `Dependency` port isolation, and `Stuck` diagnosis DST scenario.

use std::collections::BTreeSet;

use symbiote_atlas::{InMemoryPatternCatalog, guarded_branch};
use symbiote_context::ContextStore;
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, ExecutionView, Fact, JobId, SessionId, UnmatchedDataToken};
use symbiote_petri::{GuardTag, InputPort, PlaceId, Transition, TransitionId, WorkflowNet};
use symbiote_runtime::{Coordinator, DeterministicEnv, EventLogStore, TickKind, TickOutcome};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::verify_replay_confluence;
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{SimError, build_workflow_net};
use crate::store::{
    FaultyEventLogStore, drain_while_some_dyn, drive_ticks_until_done_dyn, load_snapshot_for_sim,
    retry_coord_write, start_session_with_retries, step_sim_worker_or_halt,
    step_tick_with_store_parity, verify_recovered_coord,
};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Capability identifier for the root entry fork `Transition`.
pub const CAP_GUARD_ENTRY: CapabilityId = CapabilityId::const_new::<201>();
/// Capability identifier for the `Dependency` data lane `Transition`.
pub const CAP_GUARD_DEP_WORK: CapabilityId = CapabilityId::const_new::<202>();
/// Capability identifier for the conflict-resolved `guarded_branch` router `Transition`.
pub const CAP_GUARD_ROUTER: CapabilityId = CapabilityId::const_new::<203>();
/// Capability identifier for guarded branch Alpha.
pub const CAP_GUARD_PATH_ALPHA: CapabilityId = CapabilityId::const_new::<204>();
/// Capability identifier for guarded branch Beta.
pub const CAP_GUARD_PATH_BETA: CapabilityId = CapabilityId::const_new::<205>();
/// Capability identifier for guarded branch Gamma.
pub const CAP_GUARD_PATH_GAMMA: CapabilityId = CapabilityId::const_new::<206>();
/// Capability identifier for the `guarded_branch` XOR-merge `Transition`.
pub const CAP_GUARD_MERGE: CapabilityId = CapabilityId::const_new::<207>();
/// Capability identifier for the downstream `Dependency` + guarded `Control` sink `Transition`.
pub const CAP_GUARD_SINK: CapabilityId = CapabilityId::const_new::<208>();

/// `GuardTag` routing tokens into [`CAP_GUARD_PATH_ALPHA`].
pub const TAG_PATH_ALPHA: GuardTag = GuardTag::const_new::<11>();
/// `GuardTag` routing tokens into [`CAP_GUARD_PATH_BETA`].
pub const TAG_PATH_BETA: GuardTag = GuardTag::const_new::<12>();
/// `GuardTag` routing tokens into [`CAP_GUARD_PATH_GAMMA`].
pub const TAG_PATH_GAMMA: GuardTag = GuardTag::const_new::<13>();
/// Unmatched `GuardTag` injected by [`CAP_GUARD_ROUTER`] to trigger `TickOutcome::Stuck`.
pub const TAG_PATH_UNMATCHED: GuardTag = GuardTag::const_new::<99>();

/// `GuardTag` admitted by the downstream `PortKind::Control` input port on [`CAP_GUARD_SINK`].
pub const TAG_CONTROL_ALLOW: GuardTag = GuardTag::const_new::<21>();
/// Unmatched `GuardTag` emitted by [`CAP_GUARD_MERGE`] to test `Control` guard `Stuck` diagnosis.
pub const TAG_CONTROL_DENY: GuardTag = GuardTag::const_new::<22>();

/// Exact canonical `Context` produced at root `exit` by [`GuardedBranchingScenario`].
///
/// Proves zero `PortKind::Control` payload items (`"router"`, `"secret-*"`, `"merge"`)
/// leak into [`CAP_GUARD_SINK`]'s `EffectiveInput`.
pub const EXPECTED_GUARDED_CONTEXT: [&str; 4] = ["goal", "guard-entry", "dep-payload", "sink-done"];

const MAX_CRASHES_PER_RUN: usize = 12;

/// Seeded route selection exercised by [`GuardedBranchingScenario`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BranchSelection {
    /// Route through guarded path Alpha and allow downstream `Control` gate.
    Alpha,
    /// Route through guarded path Beta and allow downstream `Control` gate.
    Beta,
    /// Route through guarded path Gamma and allow downstream `Control` gate.
    Gamma,
    /// Emit [`TAG_PATH_UNMATCHED`] inside `guarded_branch` to trigger `Stuck`.
    UnmatchedRouter,
    /// Emit [`TAG_CONTROL_DENY`] at the downstream `Control` port to trigger `Stuck`.
    UnmatchedControl,
}

impl BranchSelection {
    /// Deterministically select one of the five route or fault modes from `seed`.
    #[inline]
    #[must_use]
    pub const fn for_seed(seed: SimSeed) -> Self {
        match seed.as_u64() % 5 {
            0 => Self::Alpha,
            1 => Self::Beta,
            2 => Self::Gamma,
            3 => Self::UnmatchedRouter,
            _ => Self::UnmatchedControl,
        }
    }

    /// Return the `GuardTag` emitted by [`CAP_GUARD_ROUTER`] for this selection.
    #[inline]
    #[must_use]
    pub const fn router_tag(self) -> GuardTag {
        match self {
            Self::Alpha | Self::UnmatchedControl => TAG_PATH_ALPHA,
            Self::Beta => TAG_PATH_BETA,
            Self::Gamma => TAG_PATH_GAMMA,
            Self::UnmatchedRouter => TAG_PATH_UNMATCHED,
        }
    }

    /// Return the `GuardTag` emitted by [`CAP_GUARD_MERGE`] for this selection.
    #[inline]
    #[must_use]
    pub const fn merge_tag(self) -> GuardTag {
        match self {
            Self::UnmatchedControl => TAG_CONTROL_DENY,
            Self::Alpha | Self::Beta | Self::Gamma | Self::UnmatchedRouter => TAG_CONTROL_ALLOW,
        }
    }

    /// Return the expected matched branch `CapabilityId`, or `None` for `UnmatchedRouter`.
    #[inline]
    #[must_use]
    pub const fn expected_branch_capability(self) -> Option<CapabilityId> {
        match self {
            Self::Alpha | Self::UnmatchedControl => Some(CAP_GUARD_PATH_ALPHA),
            Self::Beta => Some(CAP_GUARD_PATH_BETA),
            Self::Gamma => Some(CAP_GUARD_PATH_GAMMA),
            Self::UnmatchedRouter => None,
        }
    }
}

/// Terminal outcome recorded by [`GuardedBranchingScenario`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardedOutcome {
    /// Matched guarded path completed root `exit` with isolated `Dependency` `Context`.
    Completed {
        /// Exact set of guarded branch capabilities executed during the `Session`.
        executed_branches: Vec<CapabilityId>,
        /// Final `Context` items carried by the root `exit` `Token`.
        final_context_items: Vec<String>,
    },
    /// Unmatched `GuardTag` halted cleanly in `TickOutcome::Stuck`.
    Stuck {
        /// Unmatched data tokens reported by the `Scheduler`.
        unmatched: Vec<UnmatchedDataToken>,
    },
}

/// Deterministic summary returned by [`GuardedBranchingScenario::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardedBranchReport {
    /// Seed used to initialize the simulation world.
    pub seed: SimSeed,
    /// Dynamic branch or fault selection executed for `seed`.
    pub selection: BranchSelection,
    /// Total [`Coordinator::tick`] calls executed.
    pub ticks: usize,
    /// Count of mid-flight `Coordinator` crashes recovered via [`Coordinator::recover`].
    pub crashes_recovered: usize,
    /// Count of transient `EventLogStore` persistence faults recovered without losing state.
    pub store_faults_recovered: usize,
    /// Count of random causal linearizations verified by [`verify_replay_confluence`].
    pub confluence_trials_passed: usize,
    /// Observed terminal outcome (`Completed` or `Stuck`).
    pub outcome: GuardedOutcome,
}

/// Dynamic guarded-branching and `Control`-vs-`Dependency` port isolation DST harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardedBranchingScenario {
    capacity: Capacity,
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for GuardedBranchingScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl GuardedBranchingScenario {
    /// Construct a [`GuardedBranchingScenario`] with capacity `4`, `10` confluence trials, and `2048` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { capacity: Capacity::const_new::<4>(), confluence_trials: 10, max_ticks: 2048 }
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

    /// Build the root `WorkflowNet` embedding a 3-way `symbiote_atlas::guarded_branch`
    /// composite feeding a downstream guarded `PortKind::Control` gate alongside a
    /// parallel `PortKind::Dependency` lane.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        guarded_branch(
            CAP_GUARD_ROUTER,
            vec![
                (TAG_PATH_ALPHA, CAP_GUARD_PATH_ALPHA),
                (TAG_PATH_BETA, CAP_GUARD_PATH_BETA),
                (TAG_PATH_GAMMA, CAP_GUARD_PATH_GAMMA),
            ],
            Some(CAP_GUARD_MERGE),
        )
        .ok()
        .and_then(|branch_wf| {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let p6 = PlaceId::const_new::<6>();

            build_workflow_net(
                vec![p1, p2, p3, p4, p5, p6],
                vec![
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2, p3],
                        CAP_GUARD_ENTRY,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p4],
                        CAP_GUARD_DEP_WORK,
                    )
                    .ok(),
                    Transition::try_composite(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p5],
                        branch_wf,
                    )
                    .ok(),
                    Transition::try_atomic(
                        TransitionId::const_new::<4>(),
                        vec![
                            InputPort::dependency(p4, None),
                            InputPort::control(p5, Some(TAG_CONTROL_ALLOW)),
                        ],
                        vec![p6],
                        CAP_GUARD_SINK,
                    )
                    .ok(),
                ],
                p1,
                p6,
                Vec::new(),
            )
        })
    }

    /// Build a [`SimWorker`] configured for `selection` under `seed` and `profile`.
    #[must_use]
    pub fn build_worker(
        seed: SimSeed,
        profile: FaultProfile,
        selection: BranchSelection,
    ) -> SimWorker {
        let mut worker = SimWorker::new(seed, profile);
        let _ = worker
            .register_capability(CAP_GUARD_ENTRY, CapabilityBehavior::ok("guard-entry"))
            .register_capability(CAP_GUARD_DEP_WORK, CapabilityBehavior::ok("dep-payload"))
            .register_capability(
                CAP_GUARD_ROUTER,
                CapabilityBehavior::ok("router").with_outcome(selection.router_tag()),
            )
            .register_capability(CAP_GUARD_PATH_ALPHA, CapabilityBehavior::ok("secret-alpha"))
            .register_capability(CAP_GUARD_PATH_BETA, CapabilityBehavior::ok("secret-beta"))
            .register_capability(CAP_GUARD_PATH_GAMMA, CapabilityBehavior::ok("secret-gamma"))
            .register_capability(
                CAP_GUARD_MERGE,
                CapabilityBehavior::ok("merge").with_outcome(selection.merge_tag()),
            )
            .register_capability(CAP_GUARD_SINK, CapabilityBehavior::ok("sink-done"));
        worker
    }

    /// Execute the guarded-branching scenario for `seed`, `profile`, and `selection`.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if runtime execution, step invariants, tick budget,
    /// `Idle` hang, or replay confluence fail.
    pub fn run_selection(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
        selection: BranchSelection,
    ) -> Result<GuardedBranchReport, SimError> {
        Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
            |workflow| {
                let catalog = InMemoryPatternCatalog::new();
                let worker = Self::build_worker(seed, profile, selection);
                let initial_context = sim_context!("goal");
                let policy = SchedulerPolicy::new(self.capacity, CausalFifoRanker);
                let store = FaultyEventLogStore::new(
                    SimSeed(seed.as_u64() ^ 0xbb67_ae85_84ca_a73b),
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
                let mut stats = GuardedLoopStats::default();
                start_session_with_retries(
                    &mut coord,
                    SessionId::const_new::<1>(),
                    workflow,
                    initial_context,
                    GuardTag::const_new::<1>(),
                    self.capacity,
                    &mut stats.store_faults_recovered,
                )
                .and_then(|()| {
                    let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0xa076_1d64_78bd_642f);
                    let mut finished_outcome = None;

                    drive_ticks_until_done_dyn(
                        &mut stats.ticks,
                        self.max_ticks,
                        &mut |tick_count| {
                            self.step_selection_tick(
                                &mut coord,
                                &catalog,
                                profile,
                                tick_count,
                                &mut driver_rng,
                                &mut stats.store_faults_recovered,
                                &mut stats.crashes_recovered,
                                &mut finished_outcome,
                            )
                        },
                    )
                    .and_then(|()| {
                        finished_outcome
                            .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
                            .and_then(|outcome| {
                                self.finalize(seed, selection, stats, &coord, outcome)
                            })
                    })
                })
            },
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "single-tick helper keeps guarded-branching driver concise"
    )]
    fn step_selection_tick(
        &self,
        coord: &mut GuardedCoordinator,
        catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
        profile: FaultProfile,
        tick_count: &mut usize,
        driver_rng: &mut SimRng,
        store_faults_recovered: &mut usize,
        crashes_recovered: &mut usize,
        finished_outcome: &mut Option<GuardedOutcome>,
    ) -> Result<bool, SimError> {
        step_tick_with_store_parity(coord, self.capacity, tick_count, store_faults_recovered)
            .and_then(|maybe_outcome| match maybe_outcome {
                None
                | Some(TickOutcome::ReportRefused { .. } | TickOutcome::ReportDropped { .. }) => {
                    Ok(false)
                }
                Some(TickOutcome::Completed(exit_tokens)) => {
                    let final_context_items = exit_tokens
                        .first()
                        .and_then(|tok| coord.contexts().get(*tok.data()))
                        .map_or_default(|ctx| ctx.items().to_vec());
                    let executed_branches = collect_executed_branches(coord.view());
                    *finished_outcome =
                        Some(GuardedOutcome::Completed { executed_branches, final_context_items });
                    Ok(true)
                }
                Some(TickOutcome::Stuck(unmatched)) => {
                    *finished_outcome = Some(GuardedOutcome::Stuck { unmatched });
                    Ok(true)
                }
                Some(TickOutcome::Progressed(accepted)) => self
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
                Some(TickOutcome::Blocked(_) | TickOutcome::Idle) => {
                    let kind = maybe_outcome.as_ref().map_or(TickKind::Idle, TickOutcome::kind);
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
            })
    }

    fn maybe_crash_and_recover(
        &self,
        coord: &mut GuardedCoordinator,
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

    /// Execute the guarded-branching scenario with the seeded [`BranchSelection::for_seed`].
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if execution, invariants, or replay confluence fail.
    pub fn run(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
    ) -> Result<GuardedBranchReport, SimError> {
        self.run_selection(seed, profile, BranchSelection::for_seed(seed))
    }

    fn handle_progressed(
        &self,
        coord: &mut GuardedCoordinator,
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
                find_pending_retry(coord.view()).map(|(superseded, evid)| {
                    retry_coord_write(
                        coord,
                        self.capacity,
                        |c| c.retry_job(superseded, evid),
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
        coord: &mut GuardedCoordinator,
        catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ) -> Result<(), SimError> {
        let durable_store = coord.store().clone();
        let durable_contexts = coord.contexts().clone();
        let surviving_worker = coord.worker().clone();
        verify_recovered_coord(
            Coordinator::recover(
                durable_store,
                catalog,
                surviving_worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(self.capacity, CausalFifoRanker),
                durable_contexts,
            ),
            self.capacity,
        )
        .map(|next| {
            *coord = next;
        })
    }

    fn finalize<S: EventLogStore>(
        &self,
        seed: SimSeed,
        selection: BranchSelection,
        stats: GuardedLoopStats,
        coord: &Coordinator<
            String,
            S,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            SimWorker,
            DeterministicEnv,
            CausalFifoRanker,
        >,
        outcome: GuardedOutcome,
    ) -> Result<GuardedBranchReport, SimError> {
        load_snapshot_for_sim(coord.store()).and_then(|snapshot| {
            verify_replay_confluence(
                &snapshot,
                seed.as_u64() ^ 0x2d35_8dcc_aa6c_78a5,
                self.confluence_trials,
            )
            .map_err(SimError::Oracle)
            .map(|conf| GuardedBranchReport {
                seed,
                selection,
                ticks: stats.ticks,
                crashes_recovered: stats.crashes_recovered,
                store_faults_recovered: stats.store_faults_recovered,
                confluence_trials_passed: conf.trials_passed,
                outcome,
            })
        })
    }
}

#[derive(Clone, Copy, Default)]
struct GuardedLoopStats {
    ticks: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
}

type GuardedCoordinator = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn collect_executed_branches(view: ExecutionView<'_>) -> Vec<CapabilityId> {
    let mut executed = BTreeSet::new();
    for accepted in view.event_log().accepted() {
        if let Fact::JobSucceeded { job, .. } = accepted.payload() {
            executed.extend(view.job(*job).map(|rec| rec.capability).filter(|cap| {
                [CAP_GUARD_PATH_ALPHA, CAP_GUARD_PATH_BETA, CAP_GUARD_PATH_GAMMA].contains(cap)
            }));
        }
    }
    executed.into_iter().collect()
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

/// Run [`GuardedBranchingScenario`] for a single `seed` and `profile`.
///
/// # Errors
///
/// Returns [`SimError`] if execution, invariants, or replay confluence fail.
pub fn run_guarded_branching_scenario(
    seed: u64,
    profile: FaultProfile,
) -> Result<GuardedBranchReport, SimError> {
    GuardedBranchingScenario::new().run(SimSeed(seed), profile)
}

#[cfg(test)]
#[path = "../tests/unit/guarded_branching.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/guarded_branching.rs"]
mod proptests;
