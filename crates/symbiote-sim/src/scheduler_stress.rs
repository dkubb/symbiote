//! Capacity saturation (`Blocked`) and multi-policy differential `Scheduler` DST scenario.

use std::collections::BTreeSet;

use symbiote_atlas::{InMemoryPatternCatalog, fan_out_join};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, ExecutionView, Fact, JobId, JobPhase, SessionId};
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogStore, RuntimeError, TickKind, TickOutcome,
};
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, Ranker, SchedulerPolicy,
};

use crate::fault::FaultProfile;
use crate::oracle::{check_step_invariants, check_store_parity, verify_replay_confluence};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Capability identifier for the fan-out starter `Transition`.
pub const CAP_SCHED_START: CapabilityId = CapabilityId::const_new::<301>();
/// Capability identifier for declared branch 4 (lowest `CapabilityId` among parallel branches).
pub const CAP_SCHED_B1: CapabilityId = CapabilityId::const_new::<310>();
/// Capability identifier for declared branch 3.
pub const CAP_SCHED_B2: CapabilityId = CapabilityId::const_new::<320>();
/// Capability identifier for declared branch 2.
pub const CAP_SCHED_B3: CapabilityId = CapabilityId::const_new::<330>();
/// Capability identifier for declared branch 1 (highest `CapabilityId` among parallel branches).
pub const CAP_SCHED_B4: CapabilityId = CapabilityId::const_new::<340>();
/// Capability identifier for the deterministic fan-in join `Transition`.
pub const CAP_SCHED_JOIN: CapabilityId = CapabilityId::const_new::<350>();

/// Exact canonical `Context` produced at root `exit` regardless of `Capacity` or `Ranker`.
pub const EXPECTED_SCHEDULER_CONTEXT: [&str; 7] =
    ["goal", "sched-start", "branch-4", "branch-3", "branch-2", "branch-1", "sched-join"];

/// Standard scheduler [`Capacity`] sweep matrix (`1`, `2`, `4`).
pub const STRESS_CAPACITIES: [Capacity; 3] =
    [Capacity::const_new::<1>(), Capacity::const_new::<2>(), Capacity::const_new::<4>()];

const MAX_CRASHES_PER_RUN: usize = 12;

/// Closed identifier for the built-in `Scheduler` [`Ranker`] evaluated in a differential run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RankerKind {
    /// Uniform priority key breaking ties by `(causal_depth, job_id)`.
    CausalFifo,
    /// Priority key ordered by ascending `CapabilityId`.
    CapabilityPriority,
}

/// Metrics and observable outcome captured for one `(Capacity, RankerKind)` policy run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRunReport {
    /// Configured scheduler [`Capacity`].
    pub capacity: Capacity,
    /// Evaluated [`RankerKind`].
    pub ranker: RankerKind,
    /// Total [`Coordinator::tick`] calls executed.
    pub ticks: usize,
    /// Count of ticks returning `TickOutcome::Blocked`.
    pub blocked_ticks: usize,
    /// Count of `Blocked` ticks where `admitted_count == capacity` and `queued_count > 0`.
    pub saturated_blocked_ticks: usize,
    /// Maximum `admission_count` observed across every tick.
    pub max_admitted_observed: usize,
    /// Maximum `queued_count` observed on any `Blocked` tick.
    pub max_queued_observed: usize,
    /// Count of mid-flight `Coordinator` crashes recovered via [`Coordinator::recover`].
    pub crashes_recovered: usize,
    /// Count of transient `EventLogStore` persistence faults recovered without losing state.
    pub store_faults_recovered: usize,
    /// Count of randomized causal linearizations verified by [`verify_replay_confluence`].
    pub confluence_trials_passed: usize,
    /// Ordered sequence of `CapabilityId`s submitted during the `Session`.
    pub submitted_capabilities: Vec<CapabilityId>,
    /// Final `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
}

/// Differential report comparing all six `(Capacity, RankerKind)` executions for one seed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DifferentialPolicyReport {
    /// Seed shared by every policy run in this differential comparison.
    pub seed: SimSeed,
    /// Individual [`PolicyRunReport`] entries across `(1, 2, 4) x (CausalFifo, CapabilityPriority)`.
    pub runs: Vec<PolicyRunReport>,
}

/// Multi-capacity and multi-ranker differential `Scheduler` stress harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerStressScenario {
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for SchedulerStressScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulerStressScenario {
    /// Construct a [`SchedulerStressScenario`] with `8` confluence trials and `2048` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { confluence_trials: 8, max_ticks: 2048 }
    }

    /// Override the number of randomized causal linearizations verified after each policy run.
    #[inline]
    #[must_use]
    pub const fn with_confluence_trials(mut self, trials: usize) -> Self {
        self.confluence_trials = trials;
        self
    }

    /// Override the maximum tick budget per policy run.
    #[inline]
    #[must_use]
    pub const fn with_max_ticks(mut self, max_ticks: usize) -> Self {
        self.max_ticks = max_ticks;
        self
    }

    /// Build the 4-way fan-out/fan-in `WorkflowNet` with descending branch `CapabilityId`s
    /// so `CausalFifoRanker` and `CapabilityPriorityRanker` choose distinct submission orders.
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        fan_out_join(
            CAP_SCHED_START,
            vec![CAP_SCHED_B4, CAP_SCHED_B3, CAP_SCHED_B2, CAP_SCHED_B1],
            CAP_SCHED_JOIN,
        )
        .ok()
    }

    /// Build a seeded [`SimWorker`] for the 4-way fan-out/fan-in scheduler stress workflow.
    #[must_use]
    pub fn build_worker(seed: SimSeed, profile: FaultProfile) -> SimWorker {
        let mut worker = SimWorker::new(seed, profile);
        let _ = worker
            .register_capability(CAP_SCHED_START, CapabilityBehavior::ok("sched-start"))
            .register_capability(CAP_SCHED_B4, CapabilityBehavior::ok("branch-4"))
            .register_capability(CAP_SCHED_B3, CapabilityBehavior::ok("branch-3"))
            .register_capability(CAP_SCHED_B2, CapabilityBehavior::ok("branch-2"))
            .register_capability(CAP_SCHED_B1, CapabilityBehavior::ok("branch-1"))
            .register_capability(CAP_SCHED_JOIN, CapabilityBehavior::ok("sched-join"));
        worker
    }

    /// Execute the workflow under one explicit `(capacity, ranker)` policy and verify
    /// per-tick admission bounds, `Blocked` saturation tracking, and causal replay confluence.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if runtime execution, step invariants, tick budget,
    /// completion, or replay confluence fail.
    pub fn run_policy<R: Ranker + Copy>(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
        capacity: Capacity,
        ranker: R,
        ranker_kind: RankerKind,
    ) -> Result<PolicyRunReport, SimError> {
        Self::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
            |workflow| {
                let catalog = InMemoryPatternCatalog::new();
                let worker = Self::build_worker(seed, profile);
                let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
                let store = FaultyEventLogStore::new(
                    SimSeed(seed.as_u64() ^ 0x3c6e_f372_fe94_f82b),
                    profile.store_fault_pct,
                );
                let mut coord = Coordinator::new(
                    store,
                    catalog.clone(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(capacity, ranker),
                    ContextStore::new(),
                );
                let mut stats = PolicyStats::default();
                start_session_with_retries(
                    &mut coord,
                    SessionId::const_new::<1>(),
                    workflow,
                    initial_context,
                    GuardTag::const_new::<1>(),
                    capacity,
                    &mut stats.store_faults_recovered,
                )?;

                let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0xe703_7ed1_a0b4_28db);
                let mut cancel_attempted = BTreeSet::new();

                while stats.ticks < self.max_ticks {
                    let Some(outcome) = step_tick_with_store_parity(
                        &mut coord,
                        capacity,
                        &mut stats.ticks,
                        &mut stats.store_faults_recovered,
                    )?
                    else {
                        continue;
                    };
                    let admitted = coord.view().admission_count();
                    if admitted > stats.max_admitted_observed {
                        stats.max_admitted_observed = admitted;
                    }

                    match outcome {
                        TickOutcome::Completed(exit_tokens) => {
                            return self.finalize_policy_run(
                                seed,
                                capacity,
                                ranker_kind,
                                &stats,
                                &coord,
                                &exit_tokens,
                            );
                        }
                        TickOutcome::Progressed(accepted) => {
                            let fact = accepted.payload().clone();
                            record_submitted_capability(&fact, coord.view(), &mut stats);
                            handle_progressed(
                                &mut coord,
                                &fact,
                                capacity,
                                profile,
                                &mut driver_rng,
                                &mut cancel_attempted,
                                &mut stats.store_faults_recovered,
                            )?;
                        }
                        TickOutcome::ReportRefused { .. } => {}
                        TickOutcome::Blocked(counts) => {
                            let admitted_count = counts.admitted().as_usize();
                            let queued_count = counts.queued().as_usize();
                            stats.blocked_ticks += 1;
                            if admitted_count == capacity.as_usize() && queued_count > 0 {
                                stats.saturated_blocked_ticks += 1;
                            }
                            if queued_count > stats.max_queued_observed {
                                stats.max_queued_observed = queued_count;
                            }
                            if !coord.worker().has_pending_work() {
                                return Err(SimError::SessionDidNotComplete(TickKind::Blocked));
                            }
                            let _ = coord.worker_mut().step_delivery();
                        }
                        TickOutcome::Idle | TickOutcome::Stuck(_) => {
                            return Err(SimError::SessionDidNotComplete(outcome.kind()));
                        }
                    }

                    if stats.crashes_recovered < MAX_CRASHES_PER_RUN
                        && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
                    {
                        coord = crash_and_recover(coord, catalog.clone(), capacity, ranker)?;
                        stats.crashes_recovered += 1;
                    }
                }

                Err(SimError::TickBudgetExceeded { limit: self.max_ticks })
            },
        )
    }

    /// Execute the same workflow and `seed` across all six `(Capacity, RankerKind)`
    /// combinations (`1`, `2`, `4` x `CausalFifo`, `CapabilityPriority`).
    ///
    /// # Errors
    ///
    /// Returns the first [`SimError`] encountered on any policy configuration.
    pub fn run_differential(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
    ) -> Result<DifferentialPolicyReport, SimError> {
        let mut runs = Vec::with_capacity(6);
        for capacity in STRESS_CAPACITIES {
            runs.push(self.run_policy(
                seed,
                profile,
                capacity,
                CausalFifoRanker,
                RankerKind::CausalFifo,
            )?);
            runs.push(self.run_policy(
                seed,
                profile,
                capacity,
                CapabilityPriorityRanker,
                RankerKind::CapabilityPriority,
            )?);
        }
        Ok(DifferentialPolicyReport { seed, runs })
    }

    fn finalize_policy_run<S: EventLogStore, R: Ranker>(
        &self,
        seed: SimSeed,
        capacity: Capacity,
        ranker: RankerKind,
        stats: &PolicyStats,
        coord: &Coordinator<
            String,
            S,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            SimWorker,
            DeterministicEnv,
            R,
        >,
        exit_tokens: &[symbiote_kernel::KernelToken],
    ) -> Result<PolicyRunReport, SimError> {
        let snapshot = coord
            .store()
            .load_snapshot()
            .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
        verify_replay_confluence(
            &snapshot,
            seed.as_u64() ^ 0x8ebc_6af0_9c88_c6e3,
            self.confluence_trials,
        )
        .map_err(SimError::Oracle)
        .map(|conf| {
            let final_context_items = exit_tokens
                .first()
                .and_then(|tok| coord.contexts().get(*tok.data()))
                .map_or_default(|ctx| ctx.items().to_vec());
            PolicyRunReport {
                capacity,
                ranker,
                ticks: stats.ticks,
                blocked_ticks: stats.blocked_ticks,
                saturated_blocked_ticks: stats.saturated_blocked_ticks,
                max_admitted_observed: stats.max_admitted_observed,
                max_queued_observed: stats.max_queued_observed,
                crashes_recovered: stats.crashes_recovered,
                store_faults_recovered: stats.store_faults_recovered,
                confluence_trials_passed: conf.trials_passed,
                submitted_capabilities: stats.submitted_capabilities.clone(),
                final_context_items,
            }
        })
    }
}

type PolicyCoordinator<R> = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    R,
>;

#[derive(Default)]
struct PolicyStats {
    ticks: usize,
    blocked_ticks: usize,
    saturated_blocked_ticks: usize,
    max_admitted_observed: usize,
    max_queued_observed: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
    submitted_capabilities: Vec<CapabilityId>,
}

fn record_submitted_capability(fact: &Fact, view: ExecutionView<'_>, stats: &mut PolicyStats) {
    if let Fact::JobSubmitted { job, .. } = fact
        && let Some(rec) = view.job(*job)
    {
        stats.submitted_capabilities.push(rec.capability);
    }
}

fn handle_progressed<R: Ranker>(
    coord: &mut PolicyCoordinator<R>,
    fact: &Fact,
    capacity: Capacity,
    profile: FaultProfile,
    driver_rng: &mut SimRng,
    cancel_attempted: &mut BTreeSet<JobId>,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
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
        check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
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
        check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
        check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
    }
    Ok(())
}

fn crash_and_recover<R: Ranker + Copy>(
    coord: PolicyCoordinator<R>,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: Capacity,
    ranker: R,
) -> Result<PolicyCoordinator<R>, SimError> {
    let durable_store = coord.store().clone();
    let durable_contexts = coord.contexts().clone();
    let surviving_worker = coord.worker().clone();
    drop(coord);
    let recovered = Coordinator::recover(
        durable_store,
        catalog,
        surviving_worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, ranker),
        durable_contexts,
    )
    .map_err(SimError::Runtime)?;
    check_step_invariants(&recovered.view(), capacity).map_err(SimError::Oracle)?;
    check_store_parity(&recovered.view(), recovered.store()).map_err(SimError::Oracle)?;
    Ok(recovered)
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

/// Run [`SchedulerStressScenario::run_differential`] for a single `seed` and `profile`.
///
/// # Errors
///
/// Returns [`SimError`] if any capacity or ranker policy violates invariants or confluence.
pub fn run_scheduler_stress_scenario(
    seed: u64,
    profile: FaultProfile,
) -> Result<DifferentialPolicyReport, SimError> {
    SchedulerStressScenario::new().run_differential(SimSeed(seed), profile)
}

#[cfg(test)]
mod tests {
    use symbiote_scheduler::{Capacity, CausalFifoRanker};

    use super::{
        CAP_SCHED_B1, CAP_SCHED_B2, CAP_SCHED_B3, CAP_SCHED_B4, CAP_SCHED_JOIN, CAP_SCHED_START,
        EXPECTED_SCHEDULER_CONTEXT, RankerKind, SchedulerStressScenario,
        run_scheduler_stress_scenario,
    };
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;
    use crate::scenario::SimError;

    fn expected_context() -> Vec<String> {
        EXPECTED_SCHEDULER_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
    }

    mod scheduler_stress_scenario {
        use super::*;

        #[test]
        fn clean_differential_proves_ranker_order_capacity_saturation_and_context_invariance() {
            let scenario =
                SchedulerStressScenario::default().with_confluence_trials(8).with_max_ticks(2048);
            let report = scenario.run_differential(SimSeed(1), FaultProfile::clean());
            assert_eq!(
                report.map(|diff| {
                    assert_eq!(diff.runs.len(), 6);
                    for run in &diff.runs {
                        assert!(run.max_admitted_observed <= run.capacity.as_usize());
                        assert_eq!(run.max_admitted_observed, run.capacity.as_usize());
                        assert!(run.blocked_ticks > 0);
                        assert_eq!(run.final_context_items, expected_context());
                        assert_eq!(run.confluence_trials_passed, 8);
                        if run.capacity.as_usize() < 4 {
                            assert!(run.saturated_blocked_ticks > 0);
                            assert!(run.max_queued_observed >= 4 - run.capacity.as_usize());
                        }
                    }

                    // Capacity = 1 cleanly separates CausalFifo vs CapabilityPriority submission order.
                    assert_eq!(
                        diff.runs[0].submitted_capabilities,
                        vec![
                            CAP_SCHED_START,
                            CAP_SCHED_B4,
                            CAP_SCHED_B3,
                            CAP_SCHED_B2,
                            CAP_SCHED_B1,
                            CAP_SCHED_JOIN,
                        ]
                    );
                    assert_eq!(
                        diff.runs[1].submitted_capabilities,
                        vec![
                            CAP_SCHED_START,
                            CAP_SCHED_B1,
                            CAP_SCHED_B2,
                            CAP_SCHED_B3,
                            CAP_SCHED_B4,
                            CAP_SCHED_JOIN,
                        ]
                    );
                }),
                Ok(())
            );

            // Tick budget enforcement.
            let budget = scenario.with_max_ticks(2).run_policy(
                SimSeed(1),
                FaultProfile::clean(),
                Capacity::const_new::<1>(),
                CausalFifoRanker,
                RankerKind::CausalFifo,
            );
            assert_eq!(budget, Err(SimError::TickBudgetExceeded { limit: 2 }));
        }

        #[test]
        fn finalize_policy_run_propagates_snapshot_load_error() {
            use symbiote_atlas::InMemoryPatternCatalog;
            use symbiote_context::ContextStore;
            use symbiote_event_log::{Accepted, EventId};
            use symbiote_kernel::Fact;
            use symbiote_runtime::{
                Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, RuntimeError,
                StoreError,
            };
            use symbiote_scheduler::SchedulerPolicy;

            use super::super::PolicyStats;
            use crate::worker::SimWorker;

            struct FailingSnapshotStore;

            impl EventLogStore for FailingSnapshotStore {
                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    Err(StoreError::Backend("scheduler snapshot read failed".to_owned()))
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
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            let res = SchedulerStressScenario::new().finalize_policy_run(
                SimSeed(1),
                Capacity::const_new::<1>(),
                RankerKind::CausalFifo,
                &PolicyStats::default(),
                &coord,
                &[],
            );
            assert_eq!(
                res,
                Err(SimError::Runtime(RuntimeError::Store(StoreError::Backend(
                    "scheduler snapshot read failed".to_owned(),
                ))))
            );
        }
    }

    mod run_scheduler_stress_scenario {
        use super::*;

        #[test]
        fn chaos_differential_preserves_bounds_and_canonical_context_across_twenty_seeds() {
            for seed in 1u64..=20 {
                let report = run_scheduler_stress_scenario(seed, FaultProfile::chaos());
                assert_eq!(
                    report.map(|diff| {
                        assert_eq!(diff.runs.len(), 6);
                        for run in &diff.runs {
                            assert!(run.max_admitted_observed <= run.capacity.as_usize());
                            assert!(run.blocked_ticks > 0);
                            assert_eq!(run.final_context_items, expected_context());
                            assert_eq!(run.confluence_trials_passed, 8);
                            if run.capacity.as_usize() < 4 {
                                assert!(run.saturated_blocked_ticks > 0);
                            }
                        }
                    }),
                    Ok(())
                );
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{EXPECTED_SCHEDULER_CONTEXT, SchedulerStressScenario};
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod scheduler_stress_scenario {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(10))]

            #[test]
            fn any_seed_under_chaos_is_context_and_confluence_invariant_across_all_policies(
                seed in any::<u64>(),
            ) {
                let first = SchedulerStressScenario::new()
                    .with_confluence_trials(4)
                    .run_differential(SimSeed(seed), FaultProfile::chaos());
                let second = SchedulerStressScenario::new()
                    .with_confluence_trials(4)
                    .run_differential(SimSeed(seed), FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
                if let Ok(diff) = first {
                    let expected: Vec<String> =
                        EXPECTED_SCHEDULER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    prop_assert_eq!(diff.runs.len(), 6);
                    for run in &diff.runs {
                        prop_assert!(run.max_admitted_observed <= run.capacity.as_usize());
                        prop_assert_eq!(&run.final_context_items, &expected);
                        prop_assert_eq!(run.confluence_trials_passed, 4);
                    }
                }
            }
        }
    }
}
