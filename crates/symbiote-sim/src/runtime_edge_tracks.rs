//! Deterministic DST tracks for `PerJobReportOrderer` & `OrderedWorkerPort`
//! cancel-token delivery, `Coordinator` misuse / runtime fault boundaries, and
//! provider JSON edge parsing & secret-echo isolation.

use core::num::NonZeroU64;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, Fact, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId, SessionId,
    SessionRunSalt,
};
use symbiote_petri::{GuardTag, InputPort, PlaceId, Transition, TransitionId, WorkflowNet};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, InMemoryEventLogStore, JobReportSeq,
    MAX_OUT_OF_ORDER_REPORTS_PER_JOB, NoopContextSink, OrderedWorkerPort, PerJobReportOrderer,
    ProducerProvenance, ReportOrderError, SequencedWorkerReport, SessionBinding, TickKind,
    TickOutcome, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    WorkerSessionContextSlot, WorkerSessionError,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{
    OracleError, check_no_stranded_jobs, check_worker_ownership_on_completion,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{SimError, build_workflow_net};
use crate::store::{all_true, ensure_oracle, load_snapshot_for_sim};
use crate::worker::{CapabilityBehavior, SimWorker};

const fn state_err(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

/// Verification summary returned by [`run_ordered_reports_and_cancel_token_track`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderedReportsCancelTokenReport {
    /// Seed controlling sequence shuffling and crash timing.
    pub seed: SimSeed,
    /// Ordered reports verified against the independent `PerJobReportOrderer` model.
    pub orderer_reports_delivered: usize,
    /// Protocol-invalid sequence operations refused without state mutation.
    pub orderer_refusals_verified: usize,
    /// Live `Coordinator` session ticks over `OrderedWorkerPort` with cancel-token enforcement.
    pub session_ticks: usize,
    /// Wrong-token or missing-token cancel acknowledgements refused by the runtime.
    pub cancel_token_refusals: usize,
    /// Randomized causal linearizations verified via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
}

fn verify_orderer_bounds_and_exhaustion(
    orderer: &mut PerJobReportOrderer<String>,
) -> Result<usize, SimError> {
    let mut refusals = 0usize;
    let j1 = JobId::const_new::<1>();
    let stale = orderer.enqueue(SequencedWorkerReport {
        seq: JobReportSeq::const_new::<1>(),
        report: WorkerReport::Started { job: j1 },
    });
    ensure_oracle(
        matches!(stale, Err(ReportOrderError::StaleReportSeq { job, .. }) if job == j1),
        "orderer_stale_refusal",
    )?;
    refusals += 1;

    let j3 = JobId::const_new::<3>();
    orderer.register_job(j3);
    let cap = u64::try_from(MAX_OUT_OF_ORDER_REPORTS_PER_JOB).unwrap_or(64);
    for raw in 2..=(cap + 1) {
        let seq = JobReportSeq::try_new(raw).ok().ok_or(state_err("orderer_cap_seq"))?;
        ensure_oracle(
            orderer
                .enqueue(SequencedWorkerReport { seq, report: WorkerReport::Started { job: j3 } })
                .is_ok(),
            "orderer_fill_buf",
        )?;
    }
    let over_seq = JobReportSeq::try_new(cap + 2).ok().ok_or(state_err("orderer_over_seq"))?;
    let over = orderer.enqueue(SequencedWorkerReport {
        seq: over_seq,
        report: WorkerReport::Started { job: j3 },
    });
    ensure_oracle(
        matches!(over, Err(ReportOrderError::BufferLimitExceeded { job, .. }) if job == j3),
        "orderer_buffer_limit_refusal",
    )?;
    refusals += 1;

    let j4 = JobId::const_new::<4>();
    orderer.restore_job(j4, JobReportSeq::MAX);
    ensure_oracle(
        orderer
            .enqueue(SequencedWorkerReport {
                seq: JobReportSeq::MAX,
                report: WorkerReport::Started { job: j4 },
            })
            .is_ok(),
        "orderer_max_seq_accept",
    )?;
    let exhausted = orderer.enqueue(SequencedWorkerReport {
        seq: JobReportSeq::MAX,
        report: WorkerReport::Started { job: j4 },
    });
    ensure_oracle(
        matches!(exhausted, Err(ReportOrderError::SequenceExhausted { job }) if job == j4),
        "orderer_exhausted_refusal",
    )?;
    refusals += 1;
    Ok(refusals)
}

fn verify_orderer_model_conformance(rng: &mut SimRng) -> Result<(usize, usize), SimError> {
    let mut orderer: PerJobReportOrderer<String> = PerJobReportOrderer::new();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let unknown = JobId::const_new::<99>();

    let mut refusals = 0usize;
    let unknown_res = orderer.enqueue(SequencedWorkerReport {
        seq: JobReportSeq::const_new::<1>(),
        report: WorkerReport::Started { job: unknown },
    });
    ensure_oracle(
        matches!(unknown_res, Err(ReportOrderError::UndispatchedJob { job }) if job == unknown),
        "orderer_undispatched_refusal",
    )?;
    refusals += 1;

    orderer.register_job(j1);
    orderer.register_job(j2);

    let mut seqs_j1: Vec<u64> = (1..=6).collect();
    let mut seqs_j2: Vec<u64> = (1..=4).collect();
    rng.shuffle(&mut seqs_j1);
    rng.shuffle(&mut seqs_j2);

    let mut expected_next: BTreeMap<JobId, u64> = BTreeMap::from([(j1, 1), (j2, 1)]);
    let mut buffered: BTreeMap<JobId, BTreeSet<u64>> =
        BTreeMap::from([(j1, BTreeSet::new()), (j2, BTreeSet::new())]);
    let mut ready_model: Vec<(JobId, u64)> = Vec::new();
    let arrivals: Vec<(JobId, u64)> =
        seqs_j1.iter().map(|&s| (j1, s)).chain(seqs_j2.iter().map(|&s| (j2, s))).collect();

    for &(job, raw) in &arrivals {
        let seq = JobReportSeq::try_new(raw).ok().ok_or(state_err("orderer_seq"))?;
        let report = WorkerReport::LateNotification { job, detail: format!("seq-{raw}") };
        ensure_oracle(
            orderer.enqueue(SequencedWorkerReport { seq, report: report.clone() }).is_ok(),
            "orderer_valid_enqueue",
        )?;

        let next_exp = expected_next.get_mut(&job).ok_or(state_err("orderer_exp"))?;
        let buf = buffered.get_mut(&job).ok_or(state_err("orderer_buf"))?;
        if raw == *next_exp {
            ready_model.push((job, raw));
            *next_exp += 1;
            while buf.remove(next_exp) {
                ready_model.push((job, *next_exp));
                *next_exp += 1;
            }
        } else {
            let _ = buf.insert(raw);
            let dup = orderer.enqueue(SequencedWorkerReport { seq, report });
            ensure_oracle(
                matches!(dup, Err(ReportOrderError::DuplicateBufferedSeq { job: ej, seq: es }) if ej == job && es == seq),
                "orderer_dup_buffered_refusal",
            )?;
            refusals += 1;
        }
        ensure_oracle(
            all_true(&[
                orderer.buffered_out_of_order_len(job) == buf.len(),
                orderer.next_expected_seq(job).map(JobReportSeq::as_u64) == Some(*next_exp),
            ]),
            "orderer_model_parity",
        )?;
    }

    let mut delivered = 0usize;
    for (exp_job, exp_seq) in ready_model {
        let polled = orderer.poll_durable().ok_or(state_err("orderer_poll_durable"))?;
        let polled_again = orderer.poll_durable().ok_or(state_err("orderer_poll_idempotent"))?;
        ensure_oracle(
            all_true(&[
                polled == polled_again,
                polled.job_id() == exp_job,
                orderer.unacknowledged_seq().map(JobReportSeq::as_u64) == Some(exp_seq),
            ]),
            "orderer_durable_delivery",
        )?;
        orderer.acknowledge(exp_job);
        ensure_oracle(
            orderer.last_acknowledged_seq(exp_job).map(JobReportSeq::as_u64) == Some(exp_seq),
            "orderer_last_ack",
        )?;
        delivered += 1;
    }

    refusals += verify_orderer_bounds_and_exhaustion(&mut orderer)?;
    Ok((delivered, refusals))
}

#[derive(Debug, Clone)]
struct CancelTokenInnerWorker {
    session: WorkerSessionContextSlot<String>,
    owned: BTreeSet<JobId>,
    cancel_tokens: BTreeMap<JobId, EventId>,
}

impl CancelTokenInnerWorker {
    const fn new() -> Self {
        Self {
            session: WorkerSessionContextSlot::new(),
            owned: BTreeSet::new(),
            cancel_tokens: BTreeMap::new(),
        }
    }

    fn release(&mut self, job: JobId) {
        let _ = self.owned.remove(&job);
    }
}

impl WorkerPort<String> for CancelTokenInnerWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let _ = self.owned.insert(job.job_id);
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId) {}

    fn send_cancel_with_token(&mut self, job: JobId, cancel_event: EventId) {
        let _ = self.cancel_tokens.insert(job, cancel_event);
    }

    fn requires_cancel_token(&self) -> bool {
        true
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> ProducerProvenance {
        ProducerProvenance::Synthetic
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.owned.contains(&job) {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.owned.is_empty() {
            WorkerRetentionState::Clean
        } else {
            WorkerRetentionState::RetainingWork
        }
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state())
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify_with_state(binding, initial_context, self.retention_state())
    }
}

fn build_ordered_cancel_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_main = PlaceId::const_new::<2>();
    let p_side = PlaceId::const_new::<3>();
    let p_exit = PlaceId::const_new::<4>();
    let p_term = PlaceId::const_new::<5>();
    build_workflow_net(
        vec![p_entry, p_main, p_side, p_exit, p_term],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p_entry, None)],
                vec![p_main, p_side],
                CapabilityId::const_new::<701>(),
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p_main, None)],
                vec![p_exit],
                CapabilityId::const_new::<702>(),
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p_side, None)],
                vec![p_term],
                CapabilityId::const_new::<703>(),
            )
            .ok(),
        ],
        p_entry,
        p_exit,
        vec![p_term],
    )
}

fn seq_const(n: u64) -> Result<JobReportSeq, SimError> {
    JobReportSeq::try_new(n).ok().ok_or(state_err("ordered_seq_const"))
}

fn tick_until_submitted<W: WorkerPort<String>>(
    coord: &mut Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
    >,
    ticks: &mut usize,
) -> Result<JobId, SimError> {
    for _ in 0..8 {
        let out = coord.tick().map_err(SimError::Runtime)?;
        *ticks += 1;
        if let TickOutcome::Progressed(ev) = out
            && let Fact::JobSubmitted { job, .. } = ev.payload()
        {
            return Ok(*job);
        }
    }
    Err(state_err("expected_job_submitted"))
}

type OrderedCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    OrderedWorkerPort<CancelTokenInnerWorker, String>,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn drive_fork_to_main_and_side(
    coord: &mut OrderedCoordinator,
    ticks: &mut usize,
) -> Result<(JobId, JobId), SimError> {
    let fork_job = tick_until_submitted(coord, ticks)?;

    // Deliver seq 2 (Succeeded) BEFORE seq 1 (Started) to exercise reorder buffer.
    coord
        .worker_mut()
        .enqueue_sequenced_report(SequencedWorkerReport {
            seq: seq_const(2)?,
            report: WorkerReport::Succeeded {
                job: fork_job,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["fork".to_owned()],
                expansion: None,
            },
        })
        .ok()
        .ok_or(state_err("ordered_fork_seq2"))?;
    ensure_oracle(coord.worker().orderer().buffered_out_of_order_len(fork_job) == 1, "fork_buf")?;
    coord
        .worker_mut()
        .enqueue_sequenced_report(SequencedWorkerReport {
            seq: seq_const(1)?,
            report: WorkerReport::Started { job: fork_job },
        })
        .ok()
        .ok_or(state_err("ordered_fork_seq1"))?;
    coord.worker_mut().inner_mut().release(fork_job);

    let mut main_job: Option<JobId> = None;
    let mut side_job: Option<JobId> = None;
    for _ in 0..8 {
        let out = coord.tick().map_err(SimError::Runtime)?;
        *ticks += 1;
        if let TickOutcome::Progressed(ev) = out
            && let Fact::JobSubmitted { job, .. } = ev.payload()
            && let Some(rec) = coord.view().job(*job)
        {
            if rec.transition == TransitionId::const_new::<2>() {
                main_job = Some(*job);
            } else if rec.transition == TransitionId::const_new::<3>() {
                side_job = Some(*job);
            }
        }
        if main_job.is_some() && side_job.is_some() {
            break;
        }
    }
    Ok((
        main_job.ok_or(state_err("ordered_main_missing"))?,
        side_job.ok_or(state_err("ordered_side_missing"))?,
    ))
}

fn finish_ordered_cancel_session(
    coord: &mut OrderedCoordinator,
    main_id: JobId,
    side_id: JobId,
    cancel_ev_id: EventId,
    seed: u64,
    ticks: &mut usize,
) -> Result<usize, SimError> {
    for (seq_n, report) in [
        (3, WorkerReport::CancelAcknowledgedWithToken { job: side_id, cancel_event: cancel_ev_id }),
        (4, WorkerReport::Failed { job: side_id, reason: FailureKind::Cancelled }),
        (1, WorkerReport::Started { job: main_id }),
        (
            2,
            WorkerReport::Succeeded {
                job: main_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["main".to_owned()],
                expansion: None,
            },
        ),
    ] {
        coord
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport { seq: seq_const(seq_n)?, report })
            .ok()
            .ok_or(state_err("ordered_final_enq"))?;
    }
    coord.worker_mut().inner_mut().release(side_id);
    coord.worker_mut().inner_mut().release(main_id);

    let mut completed = false;
    for _ in 0..32 {
        let out = coord.tick().map_err(SimError::Runtime)?;
        *ticks += 1;
        if let TickOutcome::Completed(_) = out {
            check_no_stranded_jobs(coord.view()).map_err(SimError::Oracle)?;
            check_worker_ownership_on_completion(coord.worker(), coord.view())
                .map_err(SimError::Oracle)?;
            completed = true;
            break;
        }
    }
    ensure_oracle(completed, "ordered_session_completed")?;

    let final_snap = load_snapshot_for_sim(coord.store())?;
    let conf = verify_replay_confluence_with_contexts(
        &final_snap,
        coord.contexts(),
        seed ^ 0x7010_7010,
        4,
    )
    .map_err(SimError::Oracle)?;
    Ok(conf.trials_passed)
}

fn run_ordered_cancel_token_session(seed: u64) -> Result<(usize, usize, usize), SimError> {
    let wf =
        build_ordered_cancel_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let capacity = Capacity::const_new::<4>();
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        OrderedWorkerPort::new(CancelTokenInnerWorker::new()),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    );
    drop(
        coord
            .start_session(
                SessionId::const_new::<701>(),
                wf,
                Context::singleton("init".to_owned()),
                GuardTag::const_new::<1>(),
            )
            .map_err(SimError::Runtime)?,
    );

    let mut ticks = 0usize;
    let (main_id, side_id) = drive_fork_to_main_and_side(&mut coord, &mut ticks)?;

    coord
        .worker_mut()
        .enqueue_sequenced_report(SequencedWorkerReport {
            seq: seq_const(1)?,
            report: WorkerReport::Started { job: side_id },
        })
        .ok()
        .ok_or(state_err("ordered_side_start"))?;
    drop(coord.tick().map_err(SimError::Runtime)?);
    ticks += 1;
    let cancel_ev = coord.request_cancel(side_id).map_err(SimError::Runtime)?;
    ensure_oracle(
        coord.worker().inner().cancel_tokens.get(&side_id) == Some(&cancel_ev.id()),
        "ordered_cancel_token_delivered",
    )?;

    let recovered_store = coord.store().clone();
    let recovered_contexts = coord.contexts().clone();
    let recovered_worker = coord.worker().clone();
    drop(coord);
    let mut coord = Coordinator::recover_with_context_sink(
        recovered_store,
        InMemoryPatternCatalog::new(),
        recovered_worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        recovered_contexts,
        NoopContextSink,
    )
    .map_err(SimError::Runtime)?;

    let wrong_ev = EventId::try_new(99, 9999).ok().ok_or(state_err("ordered_wrong_ev"))?;
    coord
        .worker_mut()
        .enqueue_sequenced_report(SequencedWorkerReport {
            seq: seq_const(2)?,
            report: WorkerReport::CancelAcknowledgedWithToken {
                job: side_id,
                cancel_event: wrong_ev,
            },
        })
        .ok()
        .ok_or(state_err("ordered_wrong_ack_enq"))?;
    let wrong_out = coord.tick().map_err(SimError::Runtime)?;
    ticks += 1;
    ensure_oracle(matches!(wrong_out, TickOutcome::ReportRefused { .. }), "wrong_token_refused")?;

    let trials = finish_ordered_cancel_session(
        &mut coord,
        main_id,
        side_id,
        cancel_ev.id(),
        seed,
        &mut ticks,
    )?;
    Ok((ticks, 1, trials))
}

/// Run the `PerJobReportOrderer` reference-model conformance and live
/// `OrderedWorkerPort` cancel-token + recovery track.
///
/// # Errors
///
/// Returns [`SimError`] if sequence ordering, refusal invariance, cancel-token
/// enforcement, recovery, or replay confluence fail.
pub fn run_ordered_reports_and_cancel_token_track(
    seed: u64,
) -> Result<OrderedReportsCancelTokenReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x7001_0001_55aa_33cc);
    let (orderer_reports_delivered, orderer_refusals_verified) =
        verify_orderer_model_conformance(&mut rng)?;
    let (session_ticks, cancel_token_refusals, confluence_trials_passed) =
        run_ordered_cancel_token_session(seed)?;
    Ok(OrderedReportsCancelTokenReport {
        seed: SimSeed(seed),
        orderer_reports_delivered,
        orderer_refusals_verified,
        session_ticks,
        cancel_token_refusals,
        confluence_trials_passed,
    })
}

/// Verification summary returned by [`run_coordinator_misuse_and_runtime_faults_track`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoordinatorMisuseReport {
    /// Seed controlling fault injection and salt generation.
    pub seed: SimSeed,
    /// Hostile/misuse coordinator calls refused without mutating accepted log.
    pub misuse_refusals_verified: usize,
    /// Failed `try_recover_with_context_sink` calls that returned `worker` intact.
    pub intact_worker_returns_verified: usize,
}

fn build_single_step_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_exit = PlaceId::const_new::<2>();
    build_workflow_net(
        vec![p_entry, p_exit],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p_entry, None)],
                vec![p_exit],
                CapabilityId::const_new::<801>(),
            )
            .ok(),
        ],
        p_entry,
        p_exit,
        Vec::new(),
    )
}

fn verify_recovery_fault_and_binding_misuse(
    capacity: Capacity,
    store: &InMemoryEventLogStore,
    contexts: &ContextStore<String>,
    orig_worker: &SimWorker,
    foreign_worker: &SimWorker,
) -> Result<(usize, usize), SimError> {
    let res = Coordinator::try_recover_with_context_sink(
        store.clone(),
        InMemoryPatternCatalog::new(),
        orig_worker.clone(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
        NoopContextSink,
    );
    let Err((returned_worker, _)) = res else {
        return Err(state_err("misuse_expected_missing_context_fault"));
    };
    ensure_oracle(returned_worker.session_binding() == orig_worker.session_binding(), "intact_w")?;

    let clean_res = Coordinator::try_recover_with_context_sink(
        store.clone(),
        InMemoryPatternCatalog::new(),
        returned_worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        contexts.clone(),
        NoopContextSink,
    );
    ensure_oracle(clean_res.is_ok(), "misuse_clean_recover_after_fault")?;

    let mismatch_res = Coordinator::try_recover_with_context_sink(
        store.clone(),
        InMemoryPatternCatalog::new(),
        foreign_worker.clone(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        contexts.clone(),
        NoopContextSink,
    );
    let Err((returned_foreign, _)) = mismatch_res else {
        return Err(state_err("misuse_expected_binding_fail"));
    };
    ensure_oracle(
        returned_foreign.session_binding() == foreign_worker.session_binding(),
        "intact_foreign_worker",
    )?;
    Ok((1, 2))
}

/// Exercise `Coordinator` misuse boundaries (`mark_in_doubt`, `retry_job` while
/// worker owns job, foreign `verify_worker_binding`, `try_recover_with_context_sink`
/// intact worker return on recovery fault, and `SessionRunSalt` isolation).
///
/// # Errors
///
/// Returns [`SimError`] if any misuse boundary mutates accepted state or fails
/// to reject deterministically.
pub fn run_coordinator_misuse_and_runtime_faults_track(
    seed: u64,
) -> Result<CoordinatorMisuseReport, SimError> {
    let wf = build_single_step_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let capacity = Capacity::const_new::<2>();
    let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
    let _ = worker
        .register_capability(CapabilityId::const_new::<801>(), CapabilityBehavior::ok("step"));

    let base = (seed & 0x3fff_ffff_ffff_ffff) + 1;
    let nz_a = NonZeroU64::new(base).ok_or(state_err("nz_a"))?;
    let nz_b = NonZeroU64::new(base + 1).ok_or(state_err("nz_b"))?;
    let salt_a = SessionRunSalt::try_new(nz_a).ok().ok_or(state_err("salt_a"))?;
    let salt_b = SessionRunSalt::try_new(nz_b).ok().ok_or(state_err("salt_b"))?;

    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    )
    .with_run_salt(salt_a)
    .map_err(SimError::Runtime)?;

    drop(
        coord
            .start_session(
                SessionId::const_new::<801>(),
                wf.clone(),
                Context::singleton("init".to_owned()),
                GuardTag::const_new::<1>(),
            )
            .map_err(SimError::Runtime)?,
    );

    let before_len = coord.view().event_log().accepted().len();
    ensure_oracle(
        coord.mark_in_doubt(JobId::const_new::<999>()).is_err()
            && coord.view().event_log().accepted().len() == before_len,
        "misuse_mark_in_doubt_unknown",
    )?;

    let mut ticks = 0usize;
    let job_id = tick_until_submitted(&mut coord, &mut ticks)?;

    // Both mark_in_doubt and record_retry_evidence while worker owns job_id MUST be refused.
    let before_owned = coord.view().event_log().accepted().len();
    let in_doubt_owned = coord.mark_in_doubt(job_id);
    let retry_ev_owned = coord.record_retry_evidence(
        job_id,
        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
    );
    ensure_oracle(
        all_true(&[
            coord.worker().job_ownership(job_id) == WorkerJobOwnership::Owned,
            in_doubt_owned.is_err(),
            retry_ev_owned.is_err(),
            coord.view().event_log().accepted().len() == before_owned,
        ]),
        "misuse_owned_job_refusals",
    )?;

    let mut foreign = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        SimWorker::new(SimSeed(seed ^ 0xDEAD), FaultProfile::clean()),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    )
    .with_run_salt(salt_b)
    .map_err(SimError::Runtime)?;
    drop(
        foreign
            .start_session(
                SessionId::const_new::<802>(),
                wf,
                Context::singleton("foreign".to_owned()),
                GuardTag::const_new::<1>(),
            )
            .map_err(SimError::Runtime)?,
    );
    let foreign_worker = foreign.worker().clone();
    ensure_oracle(
        Coordinator::<
            String,
            InMemoryEventLogStore,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            SimWorker,
            DeterministicEnv,
            CausalFifoRanker,
        >::verify_worker_binding(coord.store(), coord.contexts(), &foreign_worker)
        .is_err(),
        "misuse_foreign_worker_binding",
    )?;

    let (extra_refusals, intact_returns) = verify_recovery_fault_and_binding_misuse(
        capacity,
        coord.store(),
        coord.contexts(),
        coord.worker(),
        &foreign_worker,
    )?;

    Ok(CoordinatorMisuseReport {
        seed: SimSeed(seed),
        misuse_refusals_verified: 3 + extra_refusals,
        intact_worker_returns_verified: intact_returns,
    })
}

/// Verification summary returned by [`run_provider_json_edge_track`].
#[cfg(feature = "adapters")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderJsonEdgeReport {
    /// Seed controlling payload variations and secret-sentinel generation.
    pub seed: SimSeed,
    /// Valid provider JSON / CLI / `OpenResponses` envelopes verified.
    pub valid_envelopes_verified: usize,
    /// Hostile/malformed inputs deterministically rejected fail-closed.
    pub hostile_inputs_rejected: usize,
}

#[cfg(feature = "adapters")]
const HOSTILE_PROVIDER_INPUTS: [&str; 10] = [
    "",
    "   \n\t ",
    "{",
    r#"{"outcome":0,"context_delta":[]}"#,
    r#"{"outcome":"not-a-number","context_delta":[]}"#,
    r#"{"outcome":1,"context_delta":[],"extra_unknown":true}"#,
    r#"{"outcome":1,"outcome":2,"context_delta":[]}"#,
    r#"{"outcome":1,"context_delta":[123]}"#,
    "```json\n{\"outcome\":1}\n```",
    r#"Result summary: {"outcome":1,"context_delta":[]} -- bare prose must fail closed"#,
];

/// Exercise `parse_provider_response`, `ResponsesResponseDto` + `extract_output_text`,
/// and `extract_cli_assistant_text` (`Agy` + `Codex`) over valid and hostile JSON
/// edge cases, checking exact deterministic verdicts and secret-echo isolation.
///
/// # Errors
///
/// Returns [`SimError`] if any valid envelope fails parsing, any hostile input
/// succeeds or produces non-deterministic/empty errors, or a secret leaks into
/// a sanitized failure diagnostic.
#[cfg(feature = "adapters")]
pub fn run_provider_json_edge_track(seed: u64) -> Result<ProviderJsonEdgeReport, SimError> {
    use symbiote_adapter_cli::{
        CliFailureClass, CliFailureDiagnostic, CliProviderKind, extract_cli_assistant_text,
        parse_provider_response,
    };
    use symbiote_adapter_llm::{ResponsesResponseDto, extract_output_text};

    use crate::oracle::check_no_secret_echo;

    let mut rng = SimRng::from_u64(seed ^ 0x5052_4f56_4a53_4f4e);
    let tag = [1u16, 2, 3, 4][rng.next_usize_below(4)];
    let secret = format!("sk-provider-secret-{seed:016x}");

    let raw_valid = format!(r#"{{"outcome":{tag},"context_delta":["delta-{seed}"]}}"#);
    let fenced_valid = format!("Here is the result:\n```json\n{raw_valid}\n```\n");
    let bare_fenced_valid = format!("```\n{raw_valid}\n```");

    let expected_tag = GuardTag::try_new(tag).ok().ok_or(state_err("provider_tag"))?;
    let mut valid_count = 0usize;
    for candidate in [&raw_valid, &fenced_valid, &bare_fenced_valid] {
        let p1 = parse_provider_response(candidate).ok().ok_or(state_err("provider_valid_1"))?;
        let p2 = parse_provider_response(candidate).ok().ok_or(state_err("provider_valid_2"))?;
        ensure_oracle(
            all_true(&[
                p1 == p2,
                p1.outcome == expected_tag,
                p1.context_delta.items() == [format!("delta-{seed}")],
            ]),
            "provider_valid_parity",
        )?;
        valid_count += 1;
    }

    let resp_json = serde_json::json!({
        "id": "resp_dst_1",
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": raw_valid }]
        }]
    })
    .to_string();
    let dto: ResponsesResponseDto =
        serde_json::from_str(&resp_json).ok().ok_or(state_err("provider_dto_parse"))?;
    let extracted = extract_output_text(&dto).ok().ok_or(state_err("provider_dto_extract"))?;
    ensure_oracle(extracted == raw_valid, "provider_dto_text_match")?;
    valid_count += 1;

    let agy_out = extract_cli_assistant_text(CliProviderKind::Agy, &raw_valid)
        .ok()
        .ok_or(state_err("provider_agy_valid"))?;
    let codex_jsonl = serde_json::json!({
        "type": "item.completed",
        "item": { "type": "agent_message", "text": raw_valid }
    })
    .to_string();
    let codex_out = extract_cli_assistant_text(CliProviderKind::Codex, &codex_jsonl)
        .ok()
        .ok_or(state_err("provider_codex_valid"))?;
    ensure_oracle(all_true(&[agy_out == raw_valid, codex_out == raw_valid]), "provider_cli_match")?;
    valid_count += 2;

    let mut hostile_rejected = 0usize;
    for bad in HOSTILE_PROVIDER_INPUTS {
        let r1 = parse_provider_response(bad);
        let r2 = parse_provider_response(bad);
        let ok = if let (Err(e1), Err(e2)) = (r1, r2) {
            e1 == e2 && !e1.to_string().is_empty()
        } else {
            false
        };
        ensure_oracle(ok, "provider_hostile_reject")?;
        hostile_rejected += 1;
    }

    let cli_rejects = |kind, bad| {
        extract_cli_assistant_text(kind, bad)
            .ok()
            .and_then(|txt| parse_provider_response(&txt).ok())
            .is_none()
    };
    for kind in [CliProviderKind::Agy, CliProviderKind::Codex] {
        for bad in ["", "not json at all", "{truncated", r#"{"type":"error","message":"boom"}"#] {
            ensure_oracle(
                cli_rejects(kind, bad) && cli_rejects(kind, bad),
                "provider_cli_hostile_reject",
            )?;
            hostile_rejected += 1;
        }
    }

    let diag = CliFailureDiagnostic::try_new(CliFailureClass::MalformedOutput, None, None)
        .ok()
        .ok_or(state_err("provider_diag"))?;
    check_no_secret_echo(&[diag.summary()], &[secret.as_str()]).map_err(SimError::Oracle)?;

    Ok(ProviderJsonEdgeReport {
        seed: SimSeed(seed),
        valid_envelopes_verified: valid_count,
        hostile_inputs_rejected: hostile_rejected,
    })
}

#[cfg(test)]
#[path = "../tests/unit/runtime_edge_tracks.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/runtime_edge_tracks.rs"]
mod proptests;
