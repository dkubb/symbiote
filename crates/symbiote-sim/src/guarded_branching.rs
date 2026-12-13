//! Dynamic guarded conflict branching, `Control` vs. `Dependency` port isolation, and `Stuck` diagnosis DST scenario.

use std::collections::BTreeSet;

use symbiote_atlas::{InMemoryPatternCatalog, guarded_branch};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, ExecutionView, Fact, JobId, JobPhase, SessionId, UnmatchedDataToken,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogStore, RuntimeError, TickKind, TickOutcome,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{check_step_invariants, check_store_parity, verify_replay_confluence};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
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
        let branch_wf = guarded_branch(
            CAP_GUARD_ROUTER,
            vec![
                (TAG_PATH_ALPHA, CAP_GUARD_PATH_ALPHA),
                (TAG_PATH_BETA, CAP_GUARD_PATH_BETA),
                (TAG_PATH_GAMMA, CAP_GUARD_PATH_GAMMA),
            ],
            Some(CAP_GUARD_MERGE),
        )
        .ok()?;

        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();

        let t_entry = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CAP_GUARD_ENTRY,
        )
        .ok()?;
        let t_dep = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CAP_GUARD_DEP_WORK,
        )
        .ok()?;
        let t_guarded = Transition::try_composite(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p5],
            branch_wf,
        )
        .ok()?;
        let t_sink = Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, None), InputPort::control(p5, Some(TAG_CONTROL_ALLOW))],
            vec![p6],
            CAP_GUARD_SINK,
        )
        .ok()?;

        let net = PetriNet::try_new(
            vec![p1, p2, p3, p4, p5, p6],
            vec![t_entry, t_dep, t_guarded, t_sink],
        )
        .ok()?;
        WorkflowNet::try_new(net, p1, p6, Vec::new()).ok()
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
        let workflow =
            Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
        let catalog = InMemoryPatternCatalog::new();
        let worker = Self::build_worker(seed, profile, selection);
        let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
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
        )?;

        let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0xa076_1d64_78bd_642f);
        let mut cancel_attempted = BTreeSet::new();

        while stats.ticks < self.max_ticks {
            let Some(outcome) = step_tick_with_store_parity(
                &mut coord,
                self.capacity,
                &mut stats.ticks,
                &mut stats.store_faults_recovered,
            )?
            else {
                continue;
            };

            match outcome {
                TickOutcome::Completed(exit_tokens) => {
                    let final_context_items = exit_tokens
                        .first()
                        .and_then(|tok| coord.contexts().get(*tok.data()))
                        .map_or_default(|ctx| ctx.items().to_vec());
                    let executed_branches = collect_executed_branches(coord.view());
                    return self.finalize(
                        seed,
                        selection,
                        stats,
                        &coord,
                        GuardedOutcome::Completed { executed_branches, final_context_items },
                    );
                }
                TickOutcome::Stuck(unmatched) => {
                    return self.finalize(
                        seed,
                        selection,
                        stats,
                        &coord,
                        GuardedOutcome::Stuck { unmatched },
                    );
                }
                TickOutcome::Progressed(accepted) => {
                    self.handle_progressed(
                        &mut coord,
                        &accepted.payload().clone(),
                        profile,
                        &mut driver_rng,
                        &mut cancel_attempted,
                        &mut stats.store_faults_recovered,
                    )?;
                }
                TickOutcome::ReportRefused { .. } => {}
                TickOutcome::Blocked(_) | TickOutcome::Idle => {
                    if !coord.worker().has_pending_work() {
                        return Err(SimError::SessionDidNotComplete(outcome.kind()));
                    }
                    let _ = coord.worker_mut().step_delivery();
                }
            }

            if stats.crashes_recovered < MAX_CRASHES_PER_RUN
                && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
            {
                coord = self.crash_and_recover(coord, catalog.clone())?;
                stats.crashes_recovered += 1;
            }
        }

        Err(SimError::TickBudgetExceeded { limit: self.max_ticks })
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
        while let Some((superseded, evid)) = find_pending_retry(coord.view()) {
            drop(retry_store_write(
                coord,
                |c| c.retry_job(superseded, evid),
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
        coord: GuardedCoordinator,
        catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ) -> Result<GuardedCoordinator, SimError> {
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
        let snapshot = coord
            .store()
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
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
        if let Fact::JobSucceeded { job, .. } = accepted.payload()
            && let Some(rec) = view.job(*job)
            && [CAP_GUARD_PATH_ALPHA, CAP_GUARD_PATH_BETA, CAP_GUARD_PATH_GAMMA]
                .contains(&rec.capability)
        {
            let _ = executed.insert(rec.capability);
        }
    }
    executed.into_iter().collect()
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
mod tests {
    use symbiote_scheduler::Capacity;

    use super::{
        BranchSelection, CAP_GUARD_PATH_ALPHA, CAP_GUARD_PATH_BETA, CAP_GUARD_PATH_GAMMA,
        EXPECTED_GUARDED_CONTEXT, GuardedBranchingScenario, GuardedOutcome, TAG_CONTROL_ALLOW,
        TAG_CONTROL_DENY, TAG_PATH_ALPHA, TAG_PATH_BETA, TAG_PATH_GAMMA, TAG_PATH_UNMATCHED,
        run_guarded_branching_scenario,
    };
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;
    use crate::scenario::SimError;

    fn expected_context() -> Vec<String> {
        EXPECTED_GUARDED_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
    }

    mod branch_selection {
        use super::*;

        #[test]
        fn maps_seed_modulo_and_tags_for_all_five_modes() {
            let cases = [
                (
                    0u64,
                    BranchSelection::Alpha,
                    TAG_PATH_ALPHA,
                    TAG_CONTROL_ALLOW,
                    Some(CAP_GUARD_PATH_ALPHA),
                ),
                (
                    1,
                    BranchSelection::Beta,
                    TAG_PATH_BETA,
                    TAG_CONTROL_ALLOW,
                    Some(CAP_GUARD_PATH_BETA),
                ),
                (
                    2,
                    BranchSelection::Gamma,
                    TAG_PATH_GAMMA,
                    TAG_CONTROL_ALLOW,
                    Some(CAP_GUARD_PATH_GAMMA),
                ),
                (3, BranchSelection::UnmatchedRouter, TAG_PATH_UNMATCHED, TAG_CONTROL_ALLOW, None),
                (
                    4,
                    BranchSelection::UnmatchedControl,
                    TAG_PATH_ALPHA,
                    TAG_CONTROL_DENY,
                    Some(CAP_GUARD_PATH_ALPHA),
                ),
            ];
            for (raw, sel, router_tag, merge_tag, branch_cap) in cases {
                assert_eq!(BranchSelection::for_seed(SimSeed(raw)), sel);
                assert_eq!(sel.router_tag(), router_tag);
                assert_eq!(sel.merge_tag(), merge_tag);
                assert_eq!(sel.expected_branch_capability(), branch_cap);
            }
        }
    }

    mod guarded_branching_scenario {
        use super::*;

        #[test]
        fn matched_paths_enforce_control_isolation_and_unmatched_paths_report_stuck() {
            let scenario = GuardedBranchingScenario::default()
                .with_capacity(Capacity::const_new::<4>())
                .with_confluence_trials(8)
                .with_max_ticks(2048);

            for (seed, selection, expected_cap) in [
                (10u64, BranchSelection::Alpha, CAP_GUARD_PATH_ALPHA),
                (11, BranchSelection::Beta, CAP_GUARD_PATH_BETA),
                (12, BranchSelection::Gamma, CAP_GUARD_PATH_GAMMA),
            ] {
                let rep = scenario.run_selection(SimSeed(seed), FaultProfile::chaos(), selection);
                assert_eq!(
                    rep.map(|r| {
                        assert_eq!(r.selection, selection);
                        assert_eq!(r.confluence_trials_passed, 8);
                        assert_eq!(
                            r.outcome,
                            GuardedOutcome::Completed {
                                executed_branches: vec![expected_cap],
                                final_context_items: expected_context(),
                            }
                        );
                    }),
                    Ok(())
                );
            }

            // Unmatched router GuardTag triggers TickOutcome::Stuck (never Idle).
            let stuck_router = scenario.run_selection(
                SimSeed(13),
                FaultProfile::chaos(),
                BranchSelection::UnmatchedRouter,
            );
            assert_eq!(
                stuck_router.map(|r| {
                    assert_eq!(r.confluence_trials_passed, 8);
                    let matched = matches!(
                        &r.outcome,
                        GuardedOutcome::Stuck { unmatched }
                            if unmatched.len() == 1 && *unmatched[0].token.tag() == TAG_PATH_UNMATCHED
                    );
                    assert!(matched);
                }),
                Ok(())
            );

            // Unmatched downstream Control port GuardTag also triggers TickOutcome::Stuck.
            let stuck_control = scenario.run_selection(
                SimSeed(14),
                FaultProfile::chaos(),
                BranchSelection::UnmatchedControl,
            );
            assert_eq!(
                stuck_control.map(|r| {
                    assert_eq!(r.confluence_trials_passed, 8);
                    let matched = matches!(
                        &r.outcome,
                        GuardedOutcome::Stuck { unmatched }
                            if unmatched.len() == 1 && *unmatched[0].token.tag() == TAG_CONTROL_DENY
                    );
                    assert!(matched);
                }),
                Ok(())
            );

            // Tick budget enforcement.
            let budget = scenario.with_max_ticks(2).run(SimSeed(0), FaultProfile::clean());
            assert_eq!(budget, Err(SimError::TickBudgetExceeded { limit: 2 }));
        }

        #[test]
        fn finalize_propagates_snapshot_load_error() {
            use symbiote_atlas::InMemoryPatternCatalog;
            use symbiote_context::ContextStore;
            use symbiote_event_log::{Accepted, EventId};
            use symbiote_kernel::Fact;
            use symbiote_runtime::{
                Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, RuntimeError,
                StoreError,
            };
            use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

            use super::super::GuardedLoopStats;
            use crate::worker::SimWorker;

            struct FailingSnapshotStore;

            impl EventLogStore for FailingSnapshotStore {
                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    Err(StoreError::Backend("guarded snapshot read failed".to_owned()))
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
            let res = GuardedBranchingScenario::new().finalize(
                SimSeed(1),
                BranchSelection::Alpha,
                GuardedLoopStats { ticks: 1, ..GuardedLoopStats::default() },
                &coord,
                GuardedOutcome::Stuck { unmatched: Vec::new() },
            );
            assert_eq!(
                res,
                Err(SimError::Runtime(RuntimeError::Store(StoreError::Backend(
                    "guarded snapshot read failed".to_owned(),
                ))))
            );
        }
    }

    mod run_guarded_branching_scenario {
        use super::*;

        #[test]
        fn exercises_all_five_selections_across_twenty_five_chaos_seeds() {
            let mut completed = 0usize;
            let mut stuck = 0usize;
            for seed in 0u64..25 {
                let report = run_guarded_branching_scenario(seed, FaultProfile::chaos());
                assert_eq!(
                    report.map(|rep| match rep.outcome {
                        GuardedOutcome::Completed { executed_branches, final_context_items } => {
                            assert_eq!(executed_branches.len(), 1);
                            assert_eq!(final_context_items, expected_context());
                            completed += 1;
                        }
                        GuardedOutcome::Stuck { unmatched } => {
                            assert_eq!(unmatched.len(), 1);
                            stuck += 1;
                        }
                    }),
                    Ok(())
                );
            }
            assert_eq!(completed, 15);
            assert_eq!(stuck, 10);
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{
        BranchSelection, EXPECTED_GUARDED_CONTEXT, GuardedBranchingScenario, GuardedOutcome,
        TAG_CONTROL_DENY, TAG_PATH_UNMATCHED,
    };
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod guarded_branching_scenario {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(15))]

            #[test]
            fn any_seed_under_chaos_completes_isolated_or_diagnoses_stuck_deterministically(
                seed in any::<u64>(),
            ) {
                let first = GuardedBranchingScenario::new()
                    .with_confluence_trials(4)
                    .run(SimSeed(seed), FaultProfile::chaos());
                let second = GuardedBranchingScenario::new()
                    .with_confluence_trials(4)
                    .run(SimSeed(seed), FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
                if let Ok(rep) = first {
                    match rep.selection {
                        BranchSelection::Alpha
                        | BranchSelection::Beta
                        | BranchSelection::Gamma => {
                            let expected: Vec<String> = EXPECTED_GUARDED_CONTEXT
                                .iter()
                                .map(|s| (*s).to_owned())
                                .collect();
                            let expected_cap = rep.selection.expected_branch_capability();
                            let ok = matches!(
                                &rep.outcome,
                                GuardedOutcome::Completed { executed_branches, final_context_items }
                                    if *final_context_items == expected
                                        && expected_cap.is_some_and(|c| executed_branches == &[c])
                            );
                            prop_assert!(ok);
                        }
                        BranchSelection::UnmatchedRouter => {
                            let ok = matches!(
                                &rep.outcome,
                                GuardedOutcome::Stuck { unmatched }
                                    if unmatched.len() == 1
                                        && *unmatched[0].token.tag() == TAG_PATH_UNMATCHED
                            );
                            prop_assert!(ok);
                        }
                        BranchSelection::UnmatchedControl => {
                            let ok = matches!(
                                &rep.outcome,
                                GuardedOutcome::Stuck { unmatched }
                                    if unmatched.len() == 1
                                        && *unmatched[0].token.tag() == TAG_CONTROL_DENY
                            );
                            prop_assert!(ok);
                        }
                    }
                }
            }
        }
    }
}
