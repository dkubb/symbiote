//! Capacity saturation (`Blocked`) and multi-policy differential `Scheduler` DST scenario.

use symbiote_atlas::{InMemoryPatternCatalog, fan_out_join};
use symbiote_context::ContextStore;
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, ExecutionView, Fact, JobId, SessionId};
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_runtime::{Coordinator, DeterministicEnv, EventLogStore, TickKind};
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, Ranker, SchedulerPolicy,
};

use crate::fault::FaultProfile;
use crate::oracle::verify_replay_confluence;
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, SimTickStep, drain_while_some_dyn, drive_ticks_until_done_dyn,
    load_snapshot_for_sim, retry_coord_write, start_session_with_retries,
    step_sim_tick_with_store_parity, step_sim_worker_or_halt, verify_recovered_coord,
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
                let initial_context = sim_context!("goal");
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
                )
                .and_then(|()| {
                    let mut driver_rng = SimRng::from_u64(seed.as_u64() ^ 0xe703_7ed1_a0b4_28db);
                    let mut ticks = 0usize;
                    let mut completed_tokens = Vec::new();

                    drive_ticks_until_done_dyn(&mut ticks, self.max_ticks, &mut |tick_count| {
                        step_policy_tick(
                            &mut coord,
                            &catalog,
                            capacity,
                            ranker,
                            profile,
                            tick_count,
                            &mut driver_rng,
                            &mut stats,
                            &mut completed_tokens,
                        )
                    })
                    .and_then(|()| {
                        stats.ticks = ticks;
                        self.finalize_policy_run(
                            seed,
                            capacity,
                            ranker_kind,
                            &stats,
                            &coord,
                            &completed_tokens,
                        )
                    })
                })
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
            let pair = self
                .run_policy(seed, profile, capacity, CausalFifoRanker, RankerKind::CausalFifo)
                .and_then(|fifo| {
                    self.run_policy(
                        seed,
                        profile,
                        capacity,
                        CapabilityPriorityRanker,
                        RankerKind::CapabilityPriority,
                    )
                    .map(|prio| (fifo, prio))
                })?;
            runs.push(pair.0);
            runs.push(pair.1);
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
        load_snapshot_for_sim(coord.store()).and_then(|snapshot| {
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
    if let Fact::JobSubmitted { job, .. } = fact {
        stats.submitted_capabilities.extend(view.job(*job).map(|rec| rec.capability));
    }
}

fn maybe_crash_and_recover<R: Ranker + Copy>(
    coord: &mut PolicyCoordinator<R>,
    catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: Capacity,
    ranker: R,
    profile: FaultProfile,
    driver_rng: &mut SimRng,
    crashes_recovered: &mut usize,
) -> Result<(), SimError> {
    if *crashes_recovered < MAX_CRASHES_PER_RUN
        && driver_rng.chance_percent(profile.crash_recover_pct.as_u8())
    {
        crash_and_recover(coord, catalog.clone(), capacity, ranker).map(|()| {
            *crashes_recovered += 1;
        })
    } else {
        Ok(())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-tick helper keeps scheduler policy runner concise"
)]
fn step_policy_tick<R: Ranker + Copy>(
    coord: &mut PolicyCoordinator<R>,
    catalog: &InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: Capacity,
    ranker: R,
    profile: FaultProfile,
    tick_count: &mut usize,
    driver_rng: &mut SimRng,
    stats: &mut PolicyStats,
    completed_tokens: &mut Vec<symbiote_kernel::KernelToken>,
) -> Result<bool, SimError> {
    step_sim_tick_with_store_parity(
        coord,
        capacity,
        tick_count,
        &mut stats.store_faults_recovered,
        false,
        None,
    )
    .and_then(|step| {
        let admitted = coord.view().admission_count();
        if admitted > stats.max_admitted_observed {
            stats.max_admitted_observed = admitted;
        }
        match step {
            SimTickStep::Continue => Ok(false),
            SimTickStep::Completed(exit_tokens) => {
                *completed_tokens = exit_tokens;
                Ok(true)
            }
            SimTickStep::Progressed(accepted) => {
                let fact = accepted.payload().clone();
                record_submitted_capability(&fact, coord.view(), stats);
                handle_progressed(
                    coord,
                    &fact,
                    capacity,
                    profile,
                    driver_rng,
                    &mut stats.store_faults_recovered,
                )
                .and_then(|()| {
                    maybe_crash_and_recover(
                        coord,
                        catalog,
                        capacity,
                        ranker,
                        profile,
                        driver_rng,
                        &mut stats.crashes_recovered,
                    )
                    .map(|()| false)
                })
            }
            SimTickStep::Blocked(_, counts) => {
                record_blocked_counts(stats, capacity, counts);
                step_sim_worker_or_halt(coord.worker_mut(), TickKind::Blocked).and_then(|()| {
                    maybe_crash_and_recover(
                        coord,
                        catalog,
                        capacity,
                        ranker,
                        profile,
                        driver_rng,
                        &mut stats.crashes_recovered,
                    )
                    .map(|()| false)
                })
            }
        }
    })
}

fn record_blocked_counts(
    stats: &mut PolicyStats,
    capacity: Capacity,
    counts: Option<symbiote_runtime::BlockedCounts>,
) {
    if let Some(counts) = counts {
        let admitted_count = counts.admitted().as_usize();
        let queued_count = counts.queued().as_usize();
        stats.blocked_ticks += 1;
        if admitted_count == capacity.as_usize() && queued_count > 0 {
            stats.saturated_blocked_ticks += 1;
        }
        if queued_count > stats.max_queued_observed {
            stats.max_queued_observed = queued_count;
        }
    }
}

fn handle_progressed<R: Ranker>(
    coord: &mut PolicyCoordinator<R>,
    fact: &Fact,
    capacity: Capacity,
    profile: FaultProfile,
    driver_rng: &mut SimRng,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    let cancelled = if let Fact::JobRunning { job, .. } = fact
        && driver_rng.chance_percent(profile.cancel_race_pct.as_u8())
    {
        retry_coord_write(coord, capacity, |c| c.request_cancel(*job), store_faults_recovered)
            .map(|_| ())
    } else {
        Ok(())
    };
    cancelled.and_then(|()| {
        drain_while_some_dyn(&mut || {
            find_pending_retry(coord.view()).map(|(superseded, evid)| {
                retry_coord_write(
                    coord,
                    capacity,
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

fn crash_and_recover<R: Ranker + Copy>(
    coord: &mut PolicyCoordinator<R>,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: Capacity,
    ranker: R,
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
            SchedulerPolicy::new(capacity, ranker),
            durable_contexts,
        ),
        capacity,
    )
    .map(|next| {
        *coord = next;
    })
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
#[path = "../tests/unit/scheduler_stress.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/scheduler_stress.rs"]
mod proptests;
