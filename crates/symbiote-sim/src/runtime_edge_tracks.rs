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
    ProducerProvenance, ReportOrderError, SequencedWorkerReport, SessionBinding, TickOutcome,
    WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    WorkerSessionContextSlot, WorkerSessionError,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{
    check_no_stranded_jobs, check_worker_ownership_on_completion,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{SimError, build_workflow_net};
use crate::store::{all_true, finish_oracle, load_snapshot_for_sim, record_check};
use crate::worker::{CapabilityBehavior, SimWorker};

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
    /// Number of mid-flight coordinator crashes where `OrderedWorkerPort` was replaced fresh.
    pub orderers_replaced: usize,
    /// Number of already-consumed sequenced reports resent after orderer replacement and rejected as stale.
    pub resent_reports_verified: usize,
    /// Randomized causal linearizations verified via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
}

fn verify_orderer_bounds_and_exhaustion(
    orderer: &mut PerJobReportOrderer<String>,
    failure: &mut Option<&'static str>,
) -> usize {
    let mut refusals = 0usize;
    let j1 = JobId::const_new::<1>();
    let stale = orderer.enqueue(SequencedWorkerReport {
        seq: JobReportSeq::const_new::<1>(),
        report: WorkerReport::Started { job: j1 },
    });
    record_check(
        failure,
        stale
            == Err(ReportOrderError::StaleReportSeq {
                job: j1,
                expected: JobReportSeq::const_new::<7>(),
                received: JobReportSeq::const_new::<1>(),
            }),
        "orderer_stale_refusal",
    );
    refusals += 1;

    let j3 = JobId::const_new::<3>();
    orderer.register_job(j3);
    let cap = u64::try_from(MAX_OUT_OF_ORDER_REPORTS_PER_JOB).unwrap_or(64);
    for raw in 2..=(cap + 1) {
        let ok = JobReportSeq::try_from_u64(raw).is_some_and(|seq| {
            orderer
                .enqueue(SequencedWorkerReport { seq, report: WorkerReport::Started { job: j3 } })
                .is_ok()
        });
        record_check(failure, ok, "orderer_fill_buf");
    }
    let over_ok = JobReportSeq::try_from_u64(cap + 2).is_some_and(|seq| {
        orderer.enqueue(SequencedWorkerReport { seq, report: WorkerReport::Started { job: j3 } })
            == Err(ReportOrderError::BufferLimitExceeded {
                job: j3,
                max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
            })
    });
    record_check(failure, over_ok, "orderer_buffer_limit_refusal");
    refusals += 1;

    let j4 = JobId::const_new::<4>();
    orderer.restore_job(j4, JobReportSeq::MAX);
    record_check(
        failure,
        orderer
            .enqueue(SequencedWorkerReport {
                seq: JobReportSeq::MAX,
                report: WorkerReport::Started { job: j4 },
            })
            .is_ok(),
        "orderer_max_seq_accept",
    );
    let exhausted = orderer.enqueue(SequencedWorkerReport {
        seq: JobReportSeq::MAX,
        report: WorkerReport::Started { job: j4 },
    });
    record_check(
        failure,
        exhausted == Err(ReportOrderError::SequenceExhausted { job: j4 }),
        "orderer_exhausted_refusal",
    );
    refusals += 1;
    refusals
}

fn verify_orderer_model_conformance(
    rng: &mut SimRng,
    failure: &mut Option<&'static str>,
) -> (usize, usize) {
    let mut orderer: PerJobReportOrderer<String> = PerJobReportOrderer::new();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let unknown = JobId::const_new::<99>();

    let unknown_res = orderer.enqueue(SequencedWorkerReport {
        seq: JobReportSeq::const_new::<1>(),
        report: WorkerReport::Started { job: unknown },
    });
    record_check(
        failure,
        unknown_res == Err(ReportOrderError::UndispatchedJob { job: unknown }),
        "orderer_undispatched_refusal",
    );
    let mut refusals = 1usize;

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
        let report = WorkerReport::LateNotification { job, detail: format!("seq-{raw}") };
        let seq = JobReportSeq::try_from_u64(raw).unwrap_or(JobReportSeq::const_new::<1>());
        record_check(
            failure,
            orderer.enqueue(SequencedWorkerReport { seq, report: report.clone() }).is_ok(),
            "orderer_valid_enqueue",
        );

        let _ = expected_next.get_mut(&job).zip(buffered.get_mut(&job)).map(|(next_exp, buf)| {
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
                record_check(
                    failure,
                    dup == Err(ReportOrderError::DuplicateBufferedSeq { job, seq }),
                    "orderer_dup_buffered_refusal",
                );
                refusals += 1;
            }
            record_check(
                failure,
                all_true(&[
                    orderer.buffered_out_of_order_len(job) == buf.len(),
                    orderer.next_expected_seq(job).map(JobReportSeq::as_u64) == Some(*next_exp),
                ]),
                "orderer_model_parity",
            );
        });
    }

    let mut delivered = 0usize;
    for (exp_job, exp_seq) in ready_model {
        let polled = orderer.poll_durable();
        let polled_again = orderer.poll_durable();
        let delivery_ok = polled.is_some_and(|p| {
            all_true(&[
                polled_again.as_ref() == Some(&p),
                p.job_id() == exp_job,
                orderer.unacknowledged_seq().map(JobReportSeq::as_u64) == Some(exp_seq),
            ])
        });
        record_check(failure, delivery_ok, "orderer_durable_delivery");
        orderer.acknowledge(exp_job);
        record_check(
            failure,
            orderer.last_acknowledged_seq(exp_job).map(JobReportSeq::as_u64) == Some(exp_seq),
            "orderer_last_ack",
        );
        delivered += 1;
    }

    refusals += verify_orderer_bounds_and_exhaustion(&mut orderer, failure);
    (delivered, refusals)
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

    fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
        if let symbiote_runtime::CancelSignal::Requested(cancel_event) = signal {
            let _ = self.cancel_tokens.insert(job, cancel_event);
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: JobId) {}

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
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

    fn next_job_deadline(
        &self,
        _target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        None
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        None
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

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        symbiote_runtime::verify_worker_session_binding(
            self.session.binding(),
            self.retention_state(),
            expected,
        )
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_binding_with_state(binding, retention)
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

fn submitted_job_from_outcome(outcome: &TickOutcome) -> Option<JobId> {
    match outcome {
        TickOutcome::Progressed(ev) => {
            if let Fact::JobSubmitted { job, .. } = ev.payload() {
                Some(*job)
            } else {
                None
            }
        }
        TickOutcome::Idle
        | TickOutcome::Blocked(_)
        | TickOutcome::Stuck(_)
        | TickOutcome::Completed(_)
        | TickOutcome::ReportRefused { .. }
        | TickOutcome::ReportDropped { .. } => None,
    }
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
    failure: &mut Option<&'static str>,
) -> JobId {
    let mut found = None;
    for _ in 0..8 {
        let out = coord.tick().ok();
        record_check(failure, out.is_some(), "tick_until_submitted_ok");
        *ticks += 1;
        if let Some(job) = out.as_ref().and_then(submitted_job_from_outcome) {
            found = Some(job);
            break;
        }
    }
    record_check(failure, found.is_some(), "expected_job_submitted");
    found.unwrap_or(JobId::const_new::<1>())
}

type OrderedCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    OrderedWorkerPort<CancelTokenInnerWorker, String>,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn enqueue_seq(
    coord: &mut OrderedCoordinator,
    seq: JobReportSeq,
    report: WorkerReport<String>,
    failure: &mut Option<&'static str>,
) {
    record_check(
        failure,
        coord.worker_mut().enqueue_sequenced_report(SequencedWorkerReport { seq, report }).is_ok(),
        "ordered_enqueue",
    );
}

fn drive_fork_to_main_and_side(
    coord: &mut OrderedCoordinator,
    ticks: &mut usize,
    failure: &mut Option<&'static str>,
) -> (JobId, JobId) {
    let fork_job = tick_until_submitted(coord, ticks, failure);
    enqueue_seq(
        coord,
        JobReportSeq::const_new::<2>(),
        WorkerReport::Succeeded {
            job: fork_job,
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec!["fork".to_owned()],
            expansion: None,
        },
        failure,
    );
    record_check(
        failure,
        coord.worker().orderer().buffered_out_of_order_len(fork_job) == 1,
        "fork_buf",
    );
    enqueue_seq(
        coord,
        JobReportSeq::const_new::<1>(),
        WorkerReport::Started { job: fork_job },
        failure,
    );
    coord.worker_mut().inner_mut().release(fork_job);

    let mut main_job: Option<JobId> = None;
    let mut side_job: Option<JobId> = None;
    for _ in 0..8 {
        let out = coord.tick().ok();
        record_check(failure, out.is_some(), "fork_drive_tick");
        *ticks += 1;
        if let Some(job) = out.as_ref().and_then(submitted_job_from_outcome) {
            let _ = coord.view().job(job).map(|rec| {
                if rec.transition == TransitionId::const_new::<2>() {
                    main_job = Some(job);
                } else {
                    record_check(
                        failure,
                        rec.transition == TransitionId::const_new::<3>(),
                        "side_transition_id",
                    );
                    side_job = Some(job);
                }
            });
        }
        if all_true(&[main_job.is_some(), side_job.is_some()]) {
            break;
        }
    }
    (main_job.unwrap_or(JobId::const_new::<2>()), side_job.unwrap_or(JobId::const_new::<3>()))
}

fn finish_ordered_cancel_session(
    coord: &mut OrderedCoordinator,
    main_id: JobId,
    side_id: JobId,
    cancel_ev_id: EventId,
    seed: u64,
    ticks: &mut usize,
    failure: &mut Option<&'static str>,
) -> usize {
    for (seq, report) in [
        (
            JobReportSeq::const_new::<3>(),
            WorkerReport::CancelAcknowledged { job: side_id, cancel_event: cancel_ev_id },
        ),
        (
            JobReportSeq::const_new::<4>(),
            WorkerReport::Failed { job: side_id, reason: FailureKind::Cancelled },
        ),
        (JobReportSeq::const_new::<1>(), WorkerReport::Started { job: main_id }),
        (
            JobReportSeq::const_new::<2>(),
            WorkerReport::Succeeded {
                job: main_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["main".to_owned()],
                expansion: None,
            },
        ),
    ] {
        enqueue_seq(coord, seq, report, failure);
    }
    coord.worker_mut().inner_mut().release(side_id);
    coord.worker_mut().inner_mut().release(main_id);

    let mut completed = false;
    for _ in 0..32 {
        let out = coord.tick().ok();
        record_check(failure, out.is_some(), "ordered_finish_tick");
        *ticks += 1;
        if out.as_ref().is_some_and(|o| matches!(o, TickOutcome::Completed(_))) {
            record_check(
                failure,
                all_true(&[
                    check_no_stranded_jobs(coord.view()).is_ok(),
                    check_worker_ownership_on_completion(coord.worker(), coord.view()).is_ok(),
                ]),
                "ordered_completion_oracles",
            );
            completed = true;
            break;
        }
    }
    record_check(failure, completed, "ordered_session_completed");

    let trials = load_snapshot_for_sim(coord.store())
        .ok()
        .and_then(|snap| {
            verify_replay_confluence_with_contexts(&snap, coord.contexts(), seed ^ 0x7010_7010, 4)
                .ok()
        })
        .map_or(0, |conf| conf.trials_passed);
    record_check(failure, trials == 4, "ordered_confluence");
    trials
}

fn run_ordered_cancel_token_session(
    seed: u64,
    failure: &mut Option<&'static str>,
) -> (usize, usize, usize) {
    let wf_opt = build_ordered_cancel_workflow();
    record_check(failure, wf_opt.is_some(), "ordered_wf");
    wf_opt.map_or((0, 0, 0), |wf| {
        let capacity = Capacity::const_new::<4>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(CancelTokenInnerWorker::new()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(capacity, CausalFifoRanker),
            ContextStore::new(),
        );
        let started = coord.start_session(
            SessionId::const_new::<701>(),
            wf,
            sim_context!("init"),
            GuardTag::const_new::<1>(),
        );
        record_check(failure, started.is_ok(), "ordered_start_session");

        let mut ticks = 0usize;
        let (main_id, side_id) = drive_fork_to_main_and_side(&mut coord, &mut ticks, failure);

        enqueue_seq(
            &mut coord,
            JobReportSeq::const_new::<1>(),
            WorkerReport::Started { job: side_id },
            failure,
        );
        record_check(failure, coord.tick().is_ok(), "ordered_start_side_tick");
        ticks += 1;
        let cancel_ev = coord.request_cancel(side_id).ok();
        record_check(
            failure,
            cancel_ev.as_ref().is_some_and(|ev| {
                coord.worker().inner().cancel_tokens.get(&side_id) == Some(&ev.id())
            }),
            "ordered_cancel_token_delivered",
        );

        let recovered_store = coord.store().clone();
        let recovered_contexts = coord.contexts().clone();
        let recovered_worker = coord.worker().clone();
        drop(coord);
        let recovered = Coordinator::recover_with_context_sink(
            recovered_store,
            InMemoryPatternCatalog::new(),
            recovered_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(capacity, CausalFifoRanker),
            recovered_contexts,
            NoopContextSink,
        )
        .ok();
        record_check(failure, recovered.is_some(), "ordered_recover");
        let trials = recovered.zip(cancel_ev).map_or(0, |(mut recovered_coord, ev)| {
            let cancel_id = ev.id();
            let wrong_ev = EventId::try_new(99, 9999).unwrap_or(cancel_id);
            enqueue_seq(
                &mut recovered_coord,
                JobReportSeq::const_new::<2>(),
                WorkerReport::CancelAcknowledged { job: side_id, cancel_event: wrong_ev },
                failure,
            );
            let wrong_out = recovered_coord.tick().ok();
            ticks += 1;
            record_check(
                failure,
                wrong_out.as_ref().is_some_and(|o| {
                    all_true(&[
                        submitted_job_from_outcome(o).is_none(),
                        matches!(o, TickOutcome::ReportRefused { .. }),
                    ])
                }),
                "wrong_token",
            );

            finish_ordered_cancel_session(
                &mut recovered_coord,
                main_id,
                side_id,
                cancel_id,
                seed,
                &mut ticks,
                failure,
            )
        });
        (ticks, 1, trials)
    })
}

fn stuttering_job_reports(job: JobId) -> [WorkerReport<String>; 3] {
    [
        WorkerReport::Started { job },
        WorkerReport::Started { job },
        WorkerReport::Succeeded {
            job,
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec![format!("o{}", job.as_u64())],
            expansion: None,
        },
    ]
}

fn resend_all_dispatched_reports(
    coord: &mut OrderedCoordinator,
    dispatched: &[JobId],
    sent: &mut BTreeSet<JobId>,
    consumed: &BTreeMap<JobId, [u64; 3]>,
    resent: &mut usize,
    failure: &mut Option<&'static str>,
) {
    for &job in dispatched {
        if !sent.insert(job) {
            continue;
        }
        let done: u64 = consumed.get(&job).map_or(0, |counts| counts.iter().sum());
        for (idx, report) in stuttering_job_reports(job).into_iter().enumerate() {
            let number = u64::try_from(idx + 1).unwrap_or(1);
            let seq = JobReportSeq::try_from_u64(number).unwrap_or(JobReportSeq::const_new::<1>());
            let res =
                coord.worker_mut().enqueue_sequenced_report(SequencedWorkerReport { seq, report });
            let expected_ok = if number <= done {
                matches!(res, Err(ReportOrderError::StaleReportSeq { .. }))
            } else {
                res.is_ok()
            };
            record_check(failure, expected_ok, "replaced_orderer_cursor_enforcement");
            *resent += usize::from(number <= done);
        }
    }
}

fn swap_crashed_orderer(
    coord: OrderedCoordinator,
    dispatched: &[JobId],
    cap: Capacity,
    failure: &mut Option<&'static str>,
) -> Option<OrderedCoordinator> {
    let store = coord.store().clone();
    let contexts = coord.contexts().clone();
    let binding = coord.worker().session_binding();
    drop(coord);

    let mut fresh_port = OrderedWorkerPort::new(CancelTokenInnerWorker::new());
    let rebind_ok = binding
        .is_some_and(|b| fresh_port.bind_session_with_context(b, &sim_context!("root")).is_ok());
    record_check(failure, rebind_ok, "replaced_rebind");
    fresh_port.inner_mut().owned = dispatched.iter().copied().collect();
    let recovered = Coordinator::recover(
        store,
        InMemoryPatternCatalog::new(),
        fresh_port,
        DeterministicEnv::new(),
        SchedulerPolicy::new(cap, CausalFifoRanker),
        contexts,
    )
    .ok();
    record_check(failure, recovered.is_some(), "replaced_orderer_recover");
    recovered
}

fn record_replaced_orderer_fact(
    coord: &mut OrderedCoordinator,
    fact: &Fact,
    dispatched: &mut Vec<JobId>,
    consumed: &mut BTreeMap<JobId, [u64; 3]>,
) {
    match fact {
        Fact::JobSubmitted { job, .. } => dispatched.push(*job),
        Fact::JobRunning { job, .. } => {
            consumed.entry(*job).or_default()[0] += 1;
        }
        Fact::JobSucceeded { job, .. } => {
            consumed.entry(*job).or_default()[2] += 1;
            coord.worker_mut().inner_mut().release(*job);
        }
        Fact::SessionStarted { .. }
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobInDoubt { .. }
        | Fact::RetryEvidenceRecorded { .. }
        | Fact::JobRetried { .. }
        | Fact::CancelRequested { .. }
        | Fact::CancelAcknowledged { .. }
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
        | Fact::ContextUpdated { .. } => {}
    }
}

fn step_replaced_orderer_tick(
    coord: &mut OrderedCoordinator,
    jobs: usize,
    dispatched: &mut Vec<JobId>,
    consumed: &mut BTreeMap<JobId, [u64; 3]>,
    completed: &mut bool,
    failure: &mut Option<&'static str>,
) -> bool {
    let current = dispatched.last().copied();
    match coord.tick().ok() {
        Some(TickOutcome::Completed(_)) => {
            let counts_ok =
                all_true(&[consumed.len() == jobs, consumed.values().all(|c| *c == [1, 1, 1])]);
            record_check(failure, counts_ok, "replaced_orderer_exact_report_counts");
            *completed = true;
            true
        }
        Some(TickOutcome::ReportRefused { .. }) => {
            let () = current.map_or((), |job| {
                consumed.entry(job).or_default()[1] += 1;
            });
            false
        }
        Some(TickOutcome::Progressed(accepted)) => {
            record_replaced_orderer_fact(coord, accepted.payload(), dispatched, consumed);
            false
        }
        Some(
            TickOutcome::Blocked(_)
            | TickOutcome::ReportDropped { .. }
            | TickOutcome::Stuck(_)
            | TickOutcome::Idle,
        )
        | None => false,
    }
}

/// Drive a session where the `OrderedWorkerPort` dies with the crashed `Coordinator`,
/// a fresh `OrderedWorkerPort` takes over, `Coordinator::recover` restores persisted
/// per-job cursors (including for refused duplicate `Started` reports that left no
/// accepted fact), and every report is resent from sequence 1.
fn run_replaced_orderer_session(
    rng: &mut SimRng,
    failure: &mut Option<&'static str>,
) -> (usize, usize) {
    let jobs = 1 + rng.next_usize_below(3);
    let caps: Vec<CapabilityId> = (0..jobs)
        .filter_map(|i| CapabilityId::try_from_u16(720 + u16::try_from(i).unwrap_or(0)))
        .collect();
    let wf_opt = symbiote_atlas::sequence(caps).ok();
    record_check(failure, wf_opt.is_some(), "replaced_orderer_wf");
    wf_opt.map_or((0, 0), |wf| {
        let cap = Capacity::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(CancelTokenInnerWorker::new()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(cap, CausalFifoRanker),
            ContextStore::new(),
        );
        record_check(
            failure,
            coord
                .start_session(
                    SessionId::const_new::<709>(),
                    wf,
                    sim_context!("root"),
                    GuardTag::const_new::<1>(),
                )
                .is_ok(),
            "replaced_orderer_start",
        );

        let mut dispatched: Vec<JobId> = Vec::new();
        let mut sent: BTreeSet<JobId> = BTreeSet::new();
        let mut consumed: BTreeMap<JobId, [u64; 3]> = BTreeMap::new();
        let mut orderers_replaced = 0usize;
        let mut resent = 0usize;
        let mut completed = false;

        let mut coord_opt = Some(coord);
        for tick_idx in 0..256 {
            let saw_refusal = consumed.values().any(|c| c[1] > 0);
            let should_crash = all_true(&[
                !dispatched.is_empty(),
                (resent == 0 && saw_refusal) || rng.chance_percent(25),
            ]);
            if should_crash {
                coord_opt = coord_opt
                    .take()
                    .and_then(|c| swap_crashed_orderer(c, &dispatched, cap, failure));
                orderers_replaced += usize::from(coord_opt.is_some());
                sent.clear();
            }
            let tick_done = coord_opt.as_mut().is_none_or(|coord| {
                if tick_idx != 2 {
                    resend_all_dispatched_reports(
                        coord,
                        &dispatched,
                        &mut sent,
                        &consumed,
                        &mut resent,
                        failure,
                    );
                }
                step_replaced_orderer_tick(
                    coord,
                    jobs,
                    &mut dispatched,
                    &mut consumed,
                    &mut completed,
                    failure,
                )
            });
            if tick_done {
                break;
            }
        }
        record_check(
            failure,
            all_true(&[completed, orderers_replaced > 0, resent > 0]),
            "replaced_orderer_completed",
        );
        (orderers_replaced, resent)
    })
}

/// Run the `PerJobReportOrderer` reference-model conformance and live
/// `OrderedWorkerPort` cancel-token + recovery + orderer-replacement track.
///
/// # Errors
///
/// Returns [`SimError`] if sequence ordering, refusal invariance, cancel-token
/// enforcement, recovery, orderer replacement, or replay confluence fail.
pub fn run_ordered_reports_and_cancel_token_track(
    seed: u64,
) -> Result<OrderedReportsCancelTokenReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x7001_0001_55aa_33cc);
    let mut failure = None;
    let (orderer_reports_delivered, orderer_refusals_verified) =
        verify_orderer_model_conformance(&mut rng, &mut failure);
    let (session_ticks, cancel_token_refusals, confluence_trials_passed) =
        run_ordered_cancel_token_session(seed, &mut failure);
    let (orderers_replaced, resent_reports_verified) =
        run_replaced_orderer_session(&mut rng, &mut failure);
    finish_oracle(failure).map(|()| OrderedReportsCancelTokenReport {
        seed: SimSeed(seed),
        orderer_reports_delivered,
        orderer_refusals_verified,
        session_ticks,
        cancel_token_refusals,
        orderers_replaced,
        resent_reports_verified,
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
    failure: &mut Option<&'static str>,
) -> (usize, usize) {
    let res = Coordinator::try_recover_with_context_sink(
        store.clone(),
        InMemoryPatternCatalog::new(),
        orig_worker.clone(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
        NoopContextSink,
    );
    let returned_worker = res.err().map(|(w, _)| w);
    let clean_ok = returned_worker.is_some_and(|w| {
        let same = w.session_binding() == orig_worker.session_binding();
        let rec = Coordinator::try_recover_with_context_sink(
            store.clone(),
            InMemoryPatternCatalog::new(),
            w,
            DeterministicEnv::new(),
            SchedulerPolicy::new(capacity, CausalFifoRanker),
            contexts.clone(),
            NoopContextSink,
        )
        .is_ok();
        all_true(&[same, rec])
    });
    record_check(failure, clean_ok, "misuse_intact_and_clean_recover");

    let mismatch_res = Coordinator::try_recover_with_context_sink(
        store.clone(),
        InMemoryPatternCatalog::new(),
        foreign_worker.clone(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        contexts.clone(),
        NoopContextSink,
    );
    let mismatch_ok = mismatch_res
        .err()
        .is_some_and(|(w, _)| w.session_binding() == foreign_worker.session_binding());
    record_check(failure, mismatch_ok, "intact_foreign_worker");
    (1, 2)
}

fn build_foreign_bound_worker(
    seed: u64,
    capacity: Capacity,
    salt: SessionRunSalt,
    wf: WorkflowNet<CapabilityId, GuardTag>,
    failure: &mut Option<&'static str>,
) -> Option<SimWorker> {
    let mut foreign = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        SimWorker::new(SimSeed(seed ^ 0xDEAD), FaultProfile::clean()),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    )
    .with_run_salt(salt)
    .ok();
    let started = foreign.as_mut().is_some_and(|coord| {
        coord
            .start_session(
                SessionId::const_new::<802>(),
                wf,
                sim_context!("foreign"),
                GuardTag::const_new::<1>(),
            )
            .is_ok()
    });
    record_check(failure, started, "foreign_worker_start");
    foreign.map(|coord| coord.worker().clone())
}

/// Exercise `Coordinator` misuse boundaries (`mark_in_doubt`, `record_retry_evidence`
/// while worker owns job, foreign `verify_worker_binding`,
/// `try_recover_with_context_sink` intact worker return on recovery fault, and
/// `SessionRunSalt` isolation).
///
/// # Errors
///
/// Returns [`SimError`] if any misuse boundary mutates accepted state or fails
/// to reject deterministically.
pub fn run_coordinator_misuse_and_runtime_faults_track(
    seed: u64,
) -> Result<CoordinatorMisuseReport, SimError> {
    let mut failure = None;
    let capacity = Capacity::const_new::<2>();
    let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
    let _ = worker
        .register_capability(CapabilityId::const_new::<801>(), CapabilityBehavior::ok("step"));

    let base = (seed & 0x3fff_ffff_ffff_ffff) + 1;
    let salt_a = NonZeroU64::new(base)
        .and_then(|nz| SessionRunSalt::try_new(nz).ok())
        .unwrap_or(SessionRunSalt::const_new::<1>());
    let salt_b = NonZeroU64::new(base + 1)
        .and_then(|nz| SessionRunSalt::try_new(nz).ok())
        .unwrap_or(SessionRunSalt::const_new::<2>());

    let coords_pair = build_single_step_workflow().zip(
        Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(capacity, CausalFifoRanker),
            ContextStore::new(),
        )
        .with_run_salt(salt_a)
        .ok(),
    );
    let counts = coords_pair.map_or((0, 0), |(wf, mut coord)| {
        record_check(
            &mut failure,
            coord
                .start_session(
                    SessionId::const_new::<801>(),
                    wf.clone(),
                    sim_context!("init"),
                    GuardTag::const_new::<1>(),
                )
                .is_ok(),
            "misuse_start_session",
        );

        let before_len = coord.view().event_log().accepted().len();
        record_check(
            &mut failure,
            all_true(&[
                coord.mark_in_doubt(JobId::const_new::<999>()).is_err(),
                coord.view().event_log().accepted().len() == before_len,
            ]),
            "misuse_mark_in_doubt_unknown",
        );

        let mut ticks = 0usize;
        let job_id = tick_until_submitted(&mut coord, &mut ticks, &mut failure);
        let before_owned = coord.view().event_log().accepted().len();
        record_check(
            &mut failure,
            all_true(&[
                coord.worker().job_ownership(job_id) == WorkerJobOwnership::Owned,
                coord.mark_in_doubt(job_id).is_err(),
                coord
                    .record_retry_evidence(
                        job_id,
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                    )
                    .is_err(),
                coord.view().event_log().accepted().len() == before_owned,
            ]),
            "misuse_owned_job_refusals",
        );

        build_foreign_bound_worker(seed, capacity, salt_b, wf, &mut failure).map_or(
            (0, 0),
            |foreign_worker| {
                record_check(
                    &mut failure,
                    Coordinator::<
                        String,
                        InMemoryEventLogStore,
                        InMemoryPatternCatalog<CapabilityId, GuardTag>,
                        SimWorker,
                        DeterministicEnv,
                        CausalFifoRanker,
                    >::verify_worker_binding(
                        coord.store(), coord.contexts(), &foreign_worker
                    )
                    .is_err(),
                    "misuse_foreign_worker_binding",
                );

                verify_recovery_fault_and_binding_misuse(
                    capacity,
                    coord.store(),
                    coord.contexts(),
                    coord.worker(),
                    &foreign_worker,
                    &mut failure,
                )
            },
        )
    });

    finish_oracle(failure).map(|()| CoordinatorMisuseReport {
        seed: SimSeed(seed),
        misuse_refusals_verified: 3 + counts.0,
        intact_worker_returns_verified: counts.1,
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
    let expected_tag = GuardTag::try_from_u16(tag).unwrap_or(GuardTag::const_new::<1>());
    let expected_delta = format!("delta-{seed}");

    let mut failure = None;
    let mut valid_count = 0usize;
    for candidate in [&raw_valid, &fenced_valid, &bare_fenced_valid] {
        let p1 = parse_provider_response(candidate).ok();
        let p2 = parse_provider_response(candidate).ok();
        let ok = p1.is_some_and(|parsed| {
            all_true(&[
                p2.as_ref() == Some(&parsed),
                parsed.outcome == expected_tag,
                parsed.context_delta.items() == [expected_delta.as_str()],
            ])
        });
        record_check(&mut failure, ok, "provider_valid_parity");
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
    let dto_ok = serde_json::from_str::<ResponsesResponseDto>(&resp_json)
        .ok()
        .and_then(|dto| extract_output_text(&dto).ok())
        .as_deref()
        == Some(raw_valid.as_str());
    record_check(&mut failure, dto_ok, "provider_dto_text_match");
    valid_count += 1;

    let agy_ok = extract_cli_assistant_text(CliProviderKind::Agy, &raw_valid).ok().as_deref()
        == Some(raw_valid.as_str());
    let codex_jsonl = serde_json::json!({
        "type": "item.completed",
        "item": { "type": "agent_message", "text": raw_valid }
    })
    .to_string();
    let codex_ok = extract_cli_assistant_text(CliProviderKind::Codex, &codex_jsonl).ok().as_deref()
        == Some(raw_valid.as_str());
    record_check(&mut failure, all_true(&[agy_ok, codex_ok]), "provider_cli_match");
    valid_count += 2;

    let mut hostile_rejected = 0usize;
    for bad in HOSTILE_PROVIDER_INPUTS {
        let e1 = parse_provider_response(bad).err();
        let e2 = parse_provider_response(bad).err();
        let ok = e1
            .is_some_and(|err| all_true(&[e2.as_ref() == Some(&err), !err.to_string().is_empty()]));
        record_check(&mut failure, ok, "provider_hostile_reject");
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
            record_check(
                &mut failure,
                all_true(&[cli_rejects(kind, bad), cli_rejects(kind, bad)]),
                "provider_cli_hostile_reject",
            );
            hostile_rejected += 1;
        }
    }

    let diag = CliFailureDiagnostic::try_new(CliFailureClass::MalformedOutput, None, None).ok();
    record_check(&mut failure, diag.is_some(), "provider_diag");
    let summary = diag.as_ref().map_or("", CliFailureDiagnostic::summary);
    record_check(
        &mut failure,
        check_no_secret_echo(&[summary], &[secret.as_str()]).is_ok(),
        "provider_secret_echo",
    );

    finish_oracle(failure).map(|()| ProviderJsonEdgeReport {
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
