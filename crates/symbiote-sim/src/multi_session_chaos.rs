//! Multi-`Session` concurrent colored `PetriNet` DST chaos scenario.
//!
//! Threads three concurrent `Session`s through one shared fan-out/fan-in
//! `WorkflowNet` under bounded `Capacity`, per-`Session` pause and
//! `SteeringGuidance` isolation, per-`Session` cancellation isolation, explicit
//! monotonic head `Context` updates, mid-flight `Coordinator::recover` crashes,
//! transient `EventLogStore` faults, and causal replay confluence checks.

use symbiote_atlas::{InMemoryPatternCatalog, fan_out_join};
use symbiote_context::ContextStore;
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, ExecutionView, Fact, JobId, JobPhase, SessionId, SessionStatus, SteeringGuidance,
};
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_runtime::{Coordinator, DeterministicEnv, TickKind, TickOutcome};
use symbiote_scheduler::{Capacity, SchedulerPolicy, SessionPriorityRanker};

use crate::fault::FaultProfile;
use crate::oracle::{
    OracleError, check_session_context_invariants, verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, all_true, ensure_oracle, load_snapshot_for_sim,
    retry_coord_write_with_contexts, start_session_with_retries, step_sim_worker_or_halt,
    step_tick_with_store_parity, verify_recovered_coord,
};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Capability identifier for the multi-session fan-out starter `Transition`.
pub const CAP_MS_START: CapabilityId = CapabilityId::const_new::<4101>();
/// Capability identifier for parallel branch A in the multi-session net.
pub const CAP_MS_BRANCH_A: CapabilityId = CapabilityId::const_new::<4102>();
/// Capability identifier for parallel branch B in the multi-session net.
pub const CAP_MS_BRANCH_B: CapabilityId = CapabilityId::const_new::<4103>();
/// Capability identifier for the fan-in join `Transition`.
pub const CAP_MS_JOIN: CapabilityId = CapabilityId::const_new::<4104>();

/// First concurrent `SessionId` (advances, updates head `Context`, and completes).
pub const MULTI_SESSION_ONE: SessionId = SessionId::const_new::<1>();
/// Second concurrent `SessionId` (paused with per-`Session` `SteeringGuidance`, resumed, and completes).
pub const MULTI_SESSION_TWO: SessionId = SessionId::const_new::<2>();
/// Third concurrent `SessionId` (cancelled mid-flight without disturbing sibling `Session`s).
pub const MULTI_SESSION_THREE: SessionId = SessionId::const_new::<3>();

/// Canonical `Context` items for `Session` 1 after completion and explicit head update.
pub const EXPECTED_SESSION_ONE_CONTEXT: [&str; 6] =
    ["goal:s1", "ms-start", "ms-branch-a", "ms-branch-b", "ms-join", "s1-finalized"];

/// Canonical `Context` items for `Session` 2 after completion.
pub const EXPECTED_SESSION_TWO_CONTEXT: [&str; 5] =
    ["goal:s2", "ms-start", "ms-branch-a", "ms-branch-b", "ms-join"];

const MAX_CRASHES_PER_RUN: usize = 8;

type MultiSessionCoordinator = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    SessionPriorityRanker,
>;

/// Observable outcome report produced by one [`MultiSessionChaosScenario`] execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiSessionChaosReport {
    /// Seed driving this deterministic simulation.
    pub seed: SimSeed,
    /// Configured scheduler [`Capacity`].
    pub capacity: Capacity,
    /// Total [`Coordinator::tick`] calls executed.
    pub ticks: usize,
    /// Count of mid-flight crashes recovered via [`Coordinator::recover`].
    pub crashes_recovered: usize,
    /// Count of transient `EventLogStore` faults recovered cleanly.
    pub store_faults_recovered: usize,
    /// Count of randomized causal linearizations verified by replay confluence.
    pub confluence_trials_passed: usize,
    /// Final [`SessionStatus`] of `Session` 1.
    pub session_1_status: SessionStatus,
    /// Final [`SessionStatus`] of `Session` 2.
    pub session_2_status: SessionStatus,
    /// Final [`SessionStatus`] of `Session` 3.
    pub session_3_status: SessionStatus,
    /// Final head `Context` items resolved for `Session` 1.
    pub session_1_head_items: Vec<String>,
    /// Final head `Context` items resolved for `Session` 2.
    pub session_2_head_items: Vec<String>,
    /// Count of `SteeringGuidance` values consumed exclusively by `Session` 2 `Job`s.
    pub session_2_guidance_consumed: usize,
    /// Count of `Session` 3 `Job`s finalized as cancelled or failed-cancelled.
    pub session_3_cancelled_jobs: usize,
}

/// Multi-`Session` concurrent colored `PetriNet` chaos scenario harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiSessionChaosScenario {
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for MultiSessionChaosScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionOneStage {
    Running,
    HeadUpdated,
    Completed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionTwoStage {
    Paused,
    Resumed,
    Completed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionThreeStage {
    Active,
    Cancelled,
}

struct MultiSessionControlStages {
    s1: SessionOneStage,
    s2: SessionTwoStage,
    s3: SessionThreeStage,
}

struct VerifiedMultiSessionOutcome {
    statuses: [SessionStatus; 3],
    session_1_head_items: Vec<String>,
    session_2_head_items: Vec<String>,
    session_2_guidance_consumed: usize,
    session_3_cancelled_jobs: usize,
}

fn build_multi_session_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    fan_out_join(CAP_MS_START, vec![CAP_MS_BRANCH_A, CAP_MS_BRANCH_B], CAP_MS_JOIN).ok()
}

fn build_multi_session_worker(seed: SimSeed, profile: FaultProfile) -> SimWorker {
    let mut worker = SimWorker::new(seed, profile);
    let _ = worker
        .register_capability(CAP_MS_START, CapabilityBehavior::ok("ms-start"))
        .register_capability(CAP_MS_BRANCH_A, CapabilityBehavior::ok("ms-branch-a"))
        .register_capability(CAP_MS_BRANCH_B, CapabilityBehavior::ok("ms-branch-b"))
        .register_capability(CAP_MS_JOIN, CapabilityBehavior::ok("ms-join"));
    worker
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

fn start_three_sessions(
    coord: &mut MultiSessionCoordinator,
    wf: &WorkflowNet<CapabilityId, GuardTag>,
    tag: GuardTag,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    let entries = [
        (MULTI_SESSION_ONE, sim_context!("goal:s1")),
        (MULTI_SESSION_TWO, sim_context!("goal:s2")),
        (MULTI_SESSION_THREE, sim_context!("goal:s3")),
    ];
    entries
        .into_iter()
        .try_for_each(|(session, initial_context)| {
            start_session_with_retries(
                coord,
                session,
                wf.clone(),
                initial_context,
                tag,
                capacity,
                store_faults_recovered,
            )
            .map(drop)
        })
        .and_then(|()| {
            SteeringGuidance::try_new("s2-focus".to_owned())
                .ok()
                .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "s2_guidance" }))
        })
        .and_then(|guidance| {
            retry_coord_write_with_contexts(
                coord,
                capacity,
                |c| c.pause_session_admissions(MULTI_SESSION_TWO),
                store_faults_recovered,
            )
            .and_then(|_| {
                retry_coord_write_with_contexts(
                    coord,
                    capacity,
                    |c| c.inject_session_guidance(MULTI_SESSION_TWO, guidance.clone()),
                    store_faults_recovered,
                )
            })
            .map(drop)
        })
}

fn drain_pending_retries(
    coord: &mut MultiSessionCoordinator,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    match find_pending_retry(coord.view()) {
        Some((superseded, evid)) => retry_coord_write_with_contexts(
            coord,
            capacity,
            |c| c.retry_job(superseded, evid),
            store_faults_recovered,
        )
        .and_then(|_| {
            coord.worker_mut().notify_job_retried(superseded);
            drain_pending_retries(coord, capacity, store_faults_recovered)
        }),
        None => Ok(()),
    }
}

fn drive_multi_session_controls(
    coord: &mut MultiSessionCoordinator,
    capacity: Capacity,
    stages: &mut MultiSessionControlStages,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    drain_pending_retries(coord, capacity, store_faults_recovered)
        .and_then(|()| {
            if all_true(&[
                stages.s3 == SessionThreeStage::Active,
                !coord.view().session_open_jobs(MULTI_SESSION_THREE).is_empty(),
            ]) {
                retry_coord_write_with_contexts(
                    coord,
                    capacity,
                    |c| c.cancel_session(MULTI_SESSION_THREE),
                    store_faults_recovered,
                )
                .map(|_| stages.s3 = SessionThreeStage::Cancelled)
            } else {
                Ok(())
            }
        })
        .and_then(|()| {
            if all_true(&[
                stages.s2 == SessionTwoStage::Paused,
                stages.s3 == SessionThreeStage::Cancelled,
            ]) {
                retry_coord_write_with_contexts(
                    coord,
                    capacity,
                    |c| c.resume_session_admissions(MULTI_SESSION_TWO),
                    store_faults_recovered,
                )
                .map(|_| stages.s2 = SessionTwoStage::Resumed)
            } else {
                Ok(())
            }
        })
        .and_then(|()| drive_completion_controls(coord, capacity, stages, store_faults_recovered))
}

fn drive_completion_controls(
    coord: &mut MultiSessionCoordinator,
    capacity: Capacity,
    stages: &mut MultiSessionControlStages,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    let s1_head_step = if all_true(&[
        stages.s1 == SessionOneStage::Running,
        coord.view().is_session_ready_to_complete(MULTI_SESSION_ONE),
    ]) {
        coord
            .view()
            .session_head(MULTI_SESSION_ONE)
            .and_then(|head_id| coord.contexts().get(head_id))
            .and_then(|head_ctx| head_ctx.extend(&["s1-finalized".to_owned()]).ok())
            .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "s1_next_ctx" }))
            .and_then(|next_ctx| {
                retry_coord_write_with_contexts(
                    coord,
                    capacity,
                    |c| c.update_session_context(MULTI_SESSION_ONE, next_ctx.clone()),
                    store_faults_recovered,
                )
                .map(|_| stages.s1 = SessionOneStage::HeadUpdated)
            })
    } else {
        Ok(())
    };
    s1_head_step
        .and_then(|()| {
            if all_true(&[
                stages.s1 == SessionOneStage::HeadUpdated,
                coord.view().is_session_ready_to_complete(MULTI_SESSION_ONE),
            ]) {
                retry_coord_write_with_contexts(
                    coord,
                    capacity,
                    |c| c.complete_session(MULTI_SESSION_ONE),
                    store_faults_recovered,
                )
                .map(|_| stages.s1 = SessionOneStage::Completed)
            } else {
                Ok(())
            }
        })
        .and_then(|()| {
            if all_true(&[
                stages.s2 == SessionTwoStage::Resumed,
                coord.view().is_session_ready_to_complete(MULTI_SESSION_TWO),
            ]) {
                retry_coord_write_with_contexts(
                    coord,
                    capacity,
                    |c| c.complete_session(MULTI_SESSION_TWO),
                    store_faults_recovered,
                )
                .map(|_| stages.s2 = SessionTwoStage::Completed)
            } else {
                Ok(())
            }
        })
}

#[derive(Default)]
struct MultiSessionCounters {
    ticks: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
}

fn verify_multi_session_final_state(
    coord: &MultiSessionCoordinator,
) -> Result<VerifiedMultiSessionOutcome, SimError> {
    let view = coord.view();
    check_session_context_invariants(view)
        .map_err(SimError::Oracle)
        .and_then(|()| {
            view.session(MULTI_SESSION_ONE)
                .zip(view.session(MULTI_SESSION_TWO))
                .zip(view.session(MULTI_SESSION_THREE))
                .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "sessions" }))
        })
        .and_then(|((s1, s2), s3)| {
            coord
                .contexts()
                .get(s1.head)
                .map(|ctx| ctx.items().to_vec())
                .zip(coord.contexts().get(s2.head).map(|ctx| ctx.items().to_vec()))
                .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "session_heads" }))
                .and_then(|(s1_items, s2_items)| {
                    verify_final_outcome_details(
                        view,
                        [s1.status, s2.status, s3.status],
                        s1_items,
                        s2_items,
                    )
                })
        })
}

fn verify_final_outcome_details(
    view: ExecutionView<'_>,
    statuses: [SessionStatus; 3],
    s1_items: Vec<String>,
    s2_items: Vec<String>,
) -> Result<VerifiedMultiSessionOutcome, SimError> {
    let expected_s1: Vec<String> =
        EXPECTED_SESSION_ONE_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let expected_s2: Vec<String> =
        EXPECTED_SESSION_TWO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let jobs: Vec<_> = view
        .event_log()
        .accepted()
        .iter()
        .filter_map(|accepted| match accepted.payload() {
            Fact::JobCreated { job, .. } => Some(*job),
            Fact::JobRetried { replacement, .. } => Some(*replacement),
            Fact::SessionStarted { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. } => None,
        })
        .filter_map(|job_id| view.job(job_id))
        .collect();
    let total_guidance_consumed: usize =
        jobs.iter().map(|job| view.job_consumed_guidance(job.job_id).len()).sum();
    let s2_guidance_consumed: usize = jobs
        .iter()
        .filter(|job| job.session_id == MULTI_SESSION_TWO)
        .map(|job| view.job_consumed_guidance(job.job_id).len())
        .sum();
    let s3_cancelled_jobs: usize = jobs
        .iter()
        .filter(|job| {
            all_true(&[
                job.session_id == MULTI_SESSION_THREE,
                matches!(job.phase(), JobPhase::Cancelled | JobPhase::Failed),
            ])
        })
        .count();
    ensure_oracle(
        all_true(&[
            statuses
                == [SessionStatus::Completed, SessionStatus::Completed, SessionStatus::Cancelled],
            s1_items == expected_s1,
            s2_items == expected_s2,
            s2_guidance_consumed == 1,
            total_guidance_consumed == s2_guidance_consumed,
            s3_cancelled_jobs > 0,
        ]),
        "multi_session_final_state",
    )
    .map(|()| VerifiedMultiSessionOutcome {
        statuses,
        session_1_head_items: s1_items,
        session_2_head_items: s2_items,
        session_2_guidance_consumed: s2_guidance_consumed,
        session_3_cancelled_jobs: s3_cancelled_jobs,
    })
}

fn step_multi_session_outcome(
    coord: &mut MultiSessionCoordinator,
    capacity: Capacity,
    profile: FaultProfile,
    crash_rng: &mut SimRng,
    counters: &mut MultiSessionCounters,
    outcome: &TickOutcome,
) -> Result<(), SimError> {
    match outcome {
        TickOutcome::Progressed(_) => {
            if counters.crashes_recovered < MAX_CRASHES_PER_RUN
                && crash_rng.chance_percent(profile.crash_recover_pct.as_u8())
            {
                let durable_store = coord.store().clone();
                let durable_contexts = coord.contexts().clone();
                let surviving_worker = coord.worker().clone();
                verify_recovered_coord(
                    Coordinator::recover(
                        durable_store,
                        InMemoryPatternCatalog::new(),
                        surviving_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(capacity, SessionPriorityRanker),
                        durable_contexts,
                    ),
                    capacity,
                )
                .map(|recovered| {
                    *coord = recovered;
                    counters.crashes_recovered += 1;
                })
            } else {
                Ok(())
            }
        }
        TickOutcome::Blocked(_) => step_sim_worker_or_halt(coord.worker_mut(), TickKind::Blocked),
        TickOutcome::ReportRefused { .. } | TickOutcome::ReportDropped { .. } => Ok(()),
        TickOutcome::Completed(_) | TickOutcome::Idle | TickOutcome::Stuck(_) => {
            Err(SimError::SessionDidNotComplete(TickKind::Stuck))
        }
    }
}

fn drive_multi_session_loop(
    coord: &mut MultiSessionCoordinator,
    capacity: Capacity,
    profile: FaultProfile,
    max_ticks: usize,
    crash_rng: &mut SimRng,
    counters: &mut MultiSessionCounters,
) -> Result<(), SimError> {
    let mut stages = MultiSessionControlStages {
        s1: SessionOneStage::Running,
        s2: SessionTwoStage::Paused,
        s3: SessionThreeStage::Active,
    };

    loop {
        let step_result = drive_multi_session_controls(
            coord,
            capacity,
            &mut stages,
            &mut counters.store_faults_recovered,
        )
        .and_then(|()| {
            if all_true(&[
                stages.s1 == SessionOneStage::Completed,
                stages.s2 == SessionTwoStage::Completed,
                stages.s3 == SessionThreeStage::Cancelled,
                coord.view().session_open_jobs(MULTI_SESSION_THREE).is_empty(),
            ]) {
                return Ok(true);
            }
            if counters.ticks >= max_ticks {
                return Err(SimError::TickBudgetExceeded { limit: max_ticks });
            }
            step_tick_with_store_parity(
                coord,
                capacity,
                &mut counters.ticks,
                &mut counters.store_faults_recovered,
            )
            .and_then(|maybe_outcome| {
                maybe_outcome.map_or(Ok(()), |outcome| {
                    step_multi_session_outcome(
                        coord, capacity, profile, crash_rng, counters, &outcome,
                    )
                })
            })
            .map(|()| false)
        });
        match step_result {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(err) => return Err(err),
        }
    }
}

impl MultiSessionChaosScenario {
    /// Construct a [`MultiSessionChaosScenario`] with `8` confluence trials and `2048` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { confluence_trials: 8, max_ticks: 2048 }
    }

    /// Override the number of randomized causal linearizations verified by replay confluence.
    #[inline]
    #[must_use]
    pub const fn with_confluence_trials(mut self, trials: usize) -> Self {
        self.confluence_trials = trials;
        self
    }

    /// Override the maximum tick budget per run.
    #[inline]
    #[must_use]
    pub const fn with_max_ticks(mut self, max_ticks: usize) -> Self {
        self.max_ticks = max_ticks;
        self
    }

    /// Execute three concurrent `Session`s through one shared `WorkflowNet` under `capacity`
    /// and verify isolation, crash recovery, reverse `ContextId` ownership, and replay confluence.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if any runtime, oracle, isolation, or replay-confluence check fails.
    pub fn run_with_capacity(
        &self,
        seed: SimSeed,
        capacity: Capacity,
        profile: FaultProfile,
    ) -> Result<MultiSessionChaosReport, SimError> {
        build_multi_session_workflow()
            .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "multi_session_wf" }))
            .and_then(|wf| {
                let tag = GuardTag::const_new::<1>();
                let store = FaultyEventLogStore::new(
                    SimSeed(seed.as_u64() ^ 0x517c_c1b7_2722_0a95),
                    profile.store_fault_pct,
                );
                let worker = build_multi_session_worker(seed, profile);
                let mut coord = Coordinator::new(
                    store,
                    InMemoryPatternCatalog::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(capacity, SessionPriorityRanker),
                    ContextStore::new(),
                );
                let mut crash_rng = SimRng::from_u64(seed.as_u64() ^ 0x9e37_79b9_7f4a_7c15);
                let mut counters = MultiSessionCounters::default();

                start_three_sessions(
                    &mut coord,
                    &wf,
                    tag,
                    capacity,
                    &mut counters.store_faults_recovered,
                )
                .and_then(|()| {
                    drive_multi_session_loop(
                        &mut coord,
                        capacity,
                        profile,
                        self.max_ticks,
                        &mut crash_rng,
                        &mut counters,
                    )
                })
                .and_then(|()| verify_multi_session_final_state(&coord))
                .and_then(|outcome| {
                    load_snapshot_for_sim(coord.store())
                        .and_then(|snapshot| {
                            verify_replay_confluence_with_contexts(
                                &snapshot,
                                coord.contexts(),
                                seed.as_u64() ^ 0xa076_1d64_78bd_642f,
                                self.confluence_trials,
                            )
                            .map_err(SimError::Oracle)
                        })
                        .map(|confluence| MultiSessionChaosReport {
                            seed,
                            capacity,
                            ticks: counters.ticks,
                            crashes_recovered: counters.crashes_recovered,
                            store_faults_recovered: counters.store_faults_recovered,
                            confluence_trials_passed: confluence.trials_passed,
                            session_1_status: outcome.statuses[0],
                            session_2_status: outcome.statuses[1],
                            session_3_status: outcome.statuses[2],
                            session_1_head_items: outcome.session_1_head_items,
                            session_2_head_items: outcome.session_2_head_items,
                            session_2_guidance_consumed: outcome.session_2_guidance_consumed,
                            session_3_cancelled_jobs: outcome.session_3_cancelled_jobs,
                        })
                })
            })
    }

    /// Execute the multi-`Session` chaos scenario under both `Capacity(1)` and `Capacity(4)`
    /// and verify identical final session statuses and head `Context`s across capacities.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if either capacity run fails or their observable final outputs diverge.
    pub fn run(
        &self,
        seed: SimSeed,
        profile: FaultProfile,
    ) -> Result<[MultiSessionChaosReport; 2], SimError> {
        self.run_with_capacity(seed, Capacity::const_new::<1>(), profile).and_then(|cap1| {
            self.run_with_capacity(seed, Capacity::const_new::<4>(), profile).and_then(|cap4| {
                ensure_oracle(
                    all_true(&[
                        cap1.session_1_head_items == cap4.session_1_head_items,
                        cap1.session_2_head_items == cap4.session_2_head_items,
                        cap1.session_1_status == cap4.session_1_status,
                        cap1.session_2_status == cap4.session_2_status,
                        cap1.session_3_status == cap4.session_3_status,
                    ]),
                    "multi_session_capacity_parity",
                )
                .map(|()| [cap1, cap4])
            })
        })
    }
}

/// Convenience entry point running [`MultiSessionChaosScenario::new`] under `Capacity(1)` and `Capacity(4)`.
///
/// # Errors
///
/// Returns [`SimError`] if any multi-`Session` isolation, crash recovery, or confluence check fails.
pub fn run_multi_session_chaos_scenario(
    seed: SimSeed,
    profile: FaultProfile,
) -> Result<[MultiSessionChaosReport; 2], SimError> {
    MultiSessionChaosScenario::new().run(seed, profile)
}

#[cfg(test)]
#[path = "../tests/unit/multi_session_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/multi_session_chaos.rs"]
mod proptests;
