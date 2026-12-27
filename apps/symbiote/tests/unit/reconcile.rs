use core::str::FromStr;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::Context;
use symbiote_kernel::{CapabilityId, JobId, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{Coordinator, DeterministicEnv, SessionPersistence, WorkerPort as _};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{
    ReconcileResolution, ReconcileWorker, ReconciledJobList, derive_retry_witness_id,
    reconcile_session_jobs,
};
use crate::cli::{
    OutputFormat, ReconcileEvidence, ReconcileOptions, ReconcileTarget, StateDirPath,
};
use crate::session::AppError;
use crate::status::{StatusDisposition, inspect_session_status};

static RECONCILE_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Minimal bindings that `run-plan` publishes before it appends `SessionStarted`.
const MINIMAL_PLAN_BINDINGS: &str =
    r#"{"format_version":2,"filter":"runnable","capacity":1,"bindings":[]}"#;

pub(super) struct TempReconcileDir {
    path: PathBuf,
}

impl TempReconcileDir {
    pub(super) fn new(label: &str) -> io::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = RECONCILE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-reconcile-{label}-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::write(path.join("plan_bindings.json"), MINIMAL_PLAN_BINDINGS)?;
                    return Ok(Self { path });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "failed to allocate temp dir"))
    }

    pub(super) fn state_dir(&self) -> Option<StateDirPath> {
        StateDirPath::try_new(self.path.to_str()?.to_owned()).ok()
    }
}

impl Drop for TempReconcileDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn snapshot_dir_recursive(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Option<()> {
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        if path.is_dir() {
            snapshot_dir_recursive(root, &path, out)?;
        } else {
            let rel = path.strip_prefix(root).ok()?.to_string_lossy().into_owned();
            let bytes = fs::read(&path).ok()?;
            drop(out.insert(rel, bytes));
        }
    }
    Some(())
}

fn snapshot_dir(dir: &Path) -> Option<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    snapshot_dir_recursive(dir, dir, &mut out)?;
    Some(out)
}

pub(super) fn two_parallel_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let t_fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let t_a = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p4],
        CapabilityId::const_new::<2>(),
    )
    .ok()?;
    let t_b = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p5],
        CapabilityId::const_new::<3>(),
    )
    .ok()?;
    let t_join = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
        vec![PlaceId::const_new::<6>()],
        CapabilityId::const_new::<4>(),
    )
    .ok()?;
    let p6 = PlaceId::const_new::<6>();
    WorkflowNet::try_new(
        PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t_fork, t_a, t_b, t_join]).ok()?,
        p1,
        p6,
        Vec::new(),
    )
    .ok()
}

#[derive(Default)]
pub(super) struct ScriptedWorker {
    pub(super) reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
    binding: Option<symbiote_runtime::SessionBinding>,
}

impl symbiote_runtime::WorkerPort<String> for ScriptedWorker {
    fn producer_provenance(
        &self,
        _job: &symbiote_runtime::DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn dispatch(
        &mut self,
        _job: symbiote_runtime::DispatchedJob<String>,
    ) -> Result<(), symbiote_runtime::WorkerError> {
        Ok(())
    }

    fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
        self.poll_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: JobId) {}

    fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        None
    }

    fn job_ownership(&self, _job: JobId) -> symbiote_runtime::WorkerJobOwnership {
        symbiote_runtime::WorkerJobOwnership::Unknown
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

    fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        self.binding
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        symbiote_runtime::WorkerRetentionState::Clean
    }

    fn verify_session_binding(
        &self,
        expected: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        symbiote_runtime::verify_worker_session_binding(
            self.session_binding(),
            self.retention_state(),
            expected,
        )
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.binding = Some(binding);
        Ok(())
    }

    fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
        None
    }

    fn verify_session_binding_with_context(
        &self,
        expected: symbiote_runtime::SessionBinding,
        _expected_initial_context: &symbiote_runtime::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.verify_session_binding(expected)
    }

    fn bind_session_with_context(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
        _initial_context: &symbiote_runtime::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.bind_session(binding)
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

fn seed_two_in_doubt_jobs(state_dir: &StateDirPath) -> Option<()> {
    let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
    let store = persistence.open_event_log().ok()?;
    let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
    let wf = two_parallel_workflow()?;
    let tag = GuardTag::const_new::<1>();

    let mut coord = Coordinator::with_context_sink(
        store,
        InMemoryPatternCatalog::new(),
        ScriptedWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        contexts,
        context_log,
    );
    drop(
        coord
            .start_session(
                SessionId::const_new::<1>(),
                wf,
                Context::try_new(vec!["root".to_owned()]).ok()?,
                tag,
            )
            .ok()?,
    );
    drop(coord.tick().ok()?);
    drop(coord.tick().ok()?);
    let j1 = JobId::const_new::<1>();
    coord.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Started { job: j1 });
    coord.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
        job: j1,
        outcome: tag,
        context_delta: vec!["forked".to_owned()],
        expansion: None,
    });
    for _ in 0..6 {
        drop(coord.tick().ok()?);
    }
    drop(coord.mark_in_doubt(JobId::const_new::<2>()).ok()?);
    drop(coord.mark_in_doubt(JobId::const_new::<3>()).ok()?);
    Some(())
}

mod reconcile_session_jobs {
    use super::*;

    #[test]
    fn reconciles_single_job_and_all_jobs_and_rejects_unreconcilable_without_mutation() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("single-and-all").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let j1 = JobId::const_new::<1>();

            assert_eq!(
                inspect_session_status(&state_dir).ok()?.disposition,
                StatusDisposition::InDoubt
            );

            // Refusing reconcile on already-succeeded job 1 leaves state_dir byte-for-byte unchanged.
            let before_refusal = snapshot_dir(&tmp.path)?;
            let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
            let bad_job = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(j1),
                evidence: ev.clone(),
                format: OutputFormat::Json,
            });
            assert!(matches!(bad_job, Err(AppError::InvalidConfig { field: "job", .. })));
            assert_eq!(snapshot_dir(&tmp.path)?, before_refusal);

            // Reconcile only job 2: replacement job queued, job 3 still InDoubt.
            let one = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(JobId::const_new::<2>()),
                evidence: ev.clone(),
                format: OutputFormat::Json,
            })
            .ok()?;
            assert_eq!(one.reconciled_jobs.len(), 1);
            assert_eq!(one.reconciled_jobs[0].original_job, JobId::const_new::<2>());
            assert_eq!(one.remaining_in_doubt.into_inner(), 1);

            // Reconcile --all clears remaining job 3.
            let rest = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::All,
                evidence: ev.clone(),
                format: OutputFormat::Text,
            })
            .ok()?;
            assert_eq!(rest.reconciled_jobs.len(), 1);
            assert_eq!(rest.reconciled_jobs[0].original_job, JobId::const_new::<3>());
            assert_eq!(rest.remaining_in_doubt.into_inner(), 0);
            assert_eq!(rest.disposition, StatusDisposition::Active);

            // Calling --all again with zero in-doubt jobs fails closed without mutating files.
            let after_all = snapshot_dir(&tmp.path)?;
            assert!(matches!(
                reconcile_session_jobs(&ReconcileOptions {
                    state_dir,
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Text,
                }),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            assert_eq!(snapshot_dir(&tmp.path)?, after_all);

            // Witness derivation is deterministic and non-zero; list bounds enforced.
            let w1 = derive_retry_witness_id(SessionId::const_new::<1>(), j1, &ev);
            let w2 = derive_retry_witness_id(SessionId::const_new::<1>(), j1, &ev);
            assert_eq!(w1, w2);
            let dead = ReconcileEvidence::from_str("dead").ok()?;
            let exited = ReconcileEvidence::from_str("process exited").ok()?;
            let w_dead = derive_retry_witness_id(SessionId::const_new::<1>(), j1, &dead);
            let w_exited = derive_retry_witness_id(SessionId::const_new::<1>(), j1, &exited);
            assert_ne!(w_dead, symbiote_kernel::RetryWitnessId::const_new::<1>());
            assert_ne!(w_exited, symbiote_kernel::RetryWitnessId::const_new::<1>());
            assert_ne!(w_dead, w_exited);
            assert!(ReconciledJobList::try_new(Vec::new()).is_ok());
            let mut rw = ReconcileWorker::default();
            assert!(rw.poll_report().is_none());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_requires_matching_witness_kind_and_current_in_doubt_transition() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("evidence-matching").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let session_id = SessionId::const_new::<1>();

            let ev_a = ReconcileEvidence::from_str("operator evidence A").ok()?;
            let ev_b = ReconcileEvidence::from_str("operator evidence B").ok()?;
            let witness_a = derive_retry_witness_id(session_id, j2, &ev_a);
            let witness_b = derive_retry_witness_id(session_id, j2, &ev_b);
            let witness_j3 = derive_retry_witness_id(session_id, j3, &ev_b);

            // Seed stale explicit-policy evidence A and wrong-kind typed-semantics evidence B on j2,
            // plus an earlier-transition evidence B on j3 that later reconciles back to Running.
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let store = persistence.open_event_log().ok()?;
            let (ctx_log, ctxs) = persistence.open_context_log::<String>().ok()?;
            let mut coord = Coordinator::recover_with_context_sink(
                store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            )
            .ok()?;
            let stale_a_id = coord
                .record_retry_evidence(
                    j2,
                    symbiote_kernel::RetrySafetyEvidence::explicit_policy(witness_a),
                )
                .ok()?
                .id();
            let wrong_kind_id = coord
                .record_retry_evidence(
                    j2,
                    symbiote_kernel::RetrySafetyEvidence::typed_semantics(witness_b),
                )
                .ok()?
                .id();
            let old_j3_ev_id = coord
                .record_retry_evidence(
                    j3,
                    symbiote_kernel::RetrySafetyEvidence::explicit_policy(witness_j3),
                )
                .ok()?
                .id();
            coord
                .worker_mut()
                .reports
                .push_back(symbiote_runtime::WorkerReport::Reconciled { job: j3 });
            drop(coord.tick().ok()?);
            assert_eq!(coord.view().job(j3)?.phase(), symbiote_kernel::JobPhase::Running);
            drop(coord);

            // Reconciling j2 with evidence B must record fresh explicit_policy(witness_b),
            // ignoring stale_a_id and wrong_kind_id!
            let rec_j2 = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(j2),
                evidence: ev_b.clone(),
                format: OutputFormat::Json,
            })
            .ok()?;
            assert_eq!(rec_j2.reconciled_jobs.len(), 1);
            let ReconcileResolution::Retried { evidence_event: used_j2_ev, .. } =
                rec_j2.reconciled_jobs[0].resolution
            else {
                return None;
            };
            assert_ne!(used_j2_ev, stale_a_id);
            assert_ne!(used_j2_ev, wrong_kind_id);

            // Reconciling j3 (which returned to Running after old_j3_ev_id) must record fresh
            // evidence linked to the NEW JobInDoubt transition instead of reusing old_j3_ev_id!
            let rec_j3 = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(j3),
                evidence: ev_b,
                format: OutputFormat::Json,
            })
            .ok()?;
            assert_eq!(rec_j3.reconciled_jobs.len(), 1);
            let ReconcileResolution::Retried { evidence_event: used_j3_ev, .. } =
                rec_j3.reconciled_jobs[0].resolution
            else {
                return None;
            };
            assert_ne!(used_j3_ev, old_j3_ev_id);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_rejects_exhausted_retry_evidence_cap_without_mutating_state_dir() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("evidence-cap").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let j2 = JobId::const_new::<2>();

            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let store = persistence.open_event_log().ok()?;
            let (ctx_log, ctxs) = persistence.open_context_log::<String>().ok()?;
            let mut coord = Coordinator::recover_with_context_sink(
                store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            )
            .ok()?;
            for idx in 1..=u64::try_from(symbiote_kernel::MAX_RETRY_EVIDENCE_PER_JOB).ok()? {
                let w = symbiote_kernel::RetryWitnessId::try_from_u64(idx)?;
                drop(
                    coord
                        .record_retry_evidence(
                            j2,
                            symbiote_kernel::RetrySafetyEvidence::typed_semantics(w),
                        )
                        .ok()?,
                );
            }
            drop(coord);

            let before = snapshot_dir(&tmp.path)?;
            let ev = ReconcileEvidence::from_str("fresh non-matching evidence").ok()?;
            let res = reconcile_session_jobs(&ReconcileOptions {
                state_dir,
                target: ReconcileTarget::All,
                evidence: ev,
                format: OutputFormat::Json,
            });
            assert!(matches!(
                res,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(
                    symbiote_kernel::KernelError::RetryEvidenceLimitExceeded { job, .. }
                ))) if job == j2
            ));
            assert_eq!(snapshot_dir(&tmp.path)?, before);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_prechecks_event_log_capacity_before_mutating_state_dir() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("capacity-precheck").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let j2 = JobId::const_new::<2>();
            let current_len = inspect_session_status(&state_dir).ok()?.accepted_events.as_usize();
            let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
            let before = snapshot_dir(&tmp.path)?;

            // 1. Single InDoubt job requires 2 events (evidence + retry): 1 remaining slot must fail unchanged.
            let single_res = super::super::reconcile_session_jobs_with_max_events(
                &ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::Job(j2),
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                },
                symbiote_event_log::EventCapacity::try_from_usize(current_len + 1)?,
            );
            assert!(matches!(
                single_res,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::EventLogCapacityExceeded))
            ));
            assert_eq!(snapshot_dir(&tmp.path)?, before);

            // 2. `--all` over 2 InDoubt jobs requires 4 events: 3 remaining slots must fail unchanged.
            let all_res = super::super::reconcile_session_jobs_with_max_events(
                &ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                },
                symbiote_event_log::EventCapacity::try_from_usize(current_len + 3)?,
            );
            assert!(matches!(
                all_res,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::EventLogCapacityExceeded))
            ));
            assert_eq!(snapshot_dir(&tmp.path)?, before);

            // 3. Exact required headroom (4 remaining slots) succeeds cleanly.
            let exact = super::super::reconcile_session_jobs_with_max_events(
                &ReconcileOptions {
                    state_dir,
                    target: ReconcileTarget::All,
                    evidence: ev,
                    format: OutputFormat::Json,
                },
                symbiote_event_log::EventCapacity::try_from_usize(current_len + 4)?,
            )
            .ok()?;
            assert_eq!(exact.reconciled_jobs.len(), 2);
            assert_eq!(exact.remaining_in_doubt.into_inner(), 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_resolves_cancel_requested_in_doubt_and_running_jobs_via_cancelled() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("cancel-requested").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();

            // Leave j2 as (InDoubt, cancel_requested=true) and bring j3 back to (Running, cancel_requested=true).
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let store = persistence.open_event_log().ok()?;
            let (ctx_log, ctxs) = persistence.open_context_log::<String>().ok()?;
            let mut coord = Coordinator::recover_with_context_sink(
                store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            )
            .ok()?;
            coord
                .worker_mut()
                .reports
                .push_back(symbiote_runtime::WorkerReport::Reconciled { job: j2 });
            coord
                .worker_mut()
                .reports
                .push_back(symbiote_runtime::WorkerReport::Reconciled { job: j3 });
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            drop(coord.request_cancel(j2).ok()?);
            drop(coord.mark_in_doubt(j2).ok()?);
            drop(coord.request_cancel(j3).ok()?);
            assert_eq!(coord.view().job(j2)?.phase(), symbiote_kernel::JobPhase::InDoubt);
            assert_eq!(coord.view().job(j3)?.phase(), symbiote_kernel::JobPhase::Running);
            drop(coord);

            let ev = ReconcileEvidence::from_str("verified cancelled worker exited").ok()?;
            let current_len = inspect_session_status(&state_dir).ok()?.accepted_events.as_usize();
            let before = snapshot_dir(&tmp.path)?;

            // Total needed for --all: j2 needs 1 (JobCancelled), j3 needs 2 (JobInDoubt + JobCancelled) = 3.
            // With only 2 slots left, refused call must leave state_dir byte-for-byte unchanged!
            let tight = super::super::reconcile_session_jobs_with_max_events(
                &ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                },
                symbiote_event_log::EventCapacity::try_from_usize(current_len + 2)?,
            );
            assert!(matches!(
                tight,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::EventLogCapacityExceeded))
            ));
            assert_eq!(snapshot_dir(&tmp.path)?, before);

            // With full headroom, --all resolves both cancel-requested jobs cleanly to Cancelled!
            let summary = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::All,
                evidence: ev,
                format: OutputFormat::Json,
            })
            .ok()?;
            assert_eq!(summary.reconciled_jobs.len(), 2);
            assert!(matches!(
                summary.reconciled_jobs[0].resolution,
                ReconcileResolution::Cancelled { .. }
            ));
            assert!(matches!(
                summary.reconciled_jobs[1].resolution,
                ReconcileResolution::Cancelled { .. }
            ));
            assert_eq!(summary.remaining_in_doubt.into_inner(), 0);
            let post = inspect_session_status(&state_dir).ok()?;
            assert_eq!(post.admission_count.into_inner(), 0);
            assert_eq!(
                post.jobs.iter().find(|j| j.job_id == j2)?.phase,
                symbiote_kernel::JobPhase::Cancelled
            );
            assert_eq!(
                post.jobs.iter().find(|j| j.job_id == j3)?.phase,
                symbiote_kernel::JobPhase::Cancelled
            );

            // Verify both text and JSON formatting render cancelled resolutions cleanly.
            let text = crate::format::format_reconcile_summary(&summary, OutputFormat::Text);
            assert!(text.contains("resolution=cancelled"));
            let json_str = crate::format::format_reconcile_summary(&summary, OutputFormat::Json);
            let parsed: serde_json::Value = serde_json::from_str(&json_str).ok()?;
            assert_eq!(parsed["reconciled_jobs"][0]["resolution"], "cancelled");
            assert!(parsed["reconciled_jobs"][0]["cancelled_event"].is_string());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn refused_reconcile_on_locked_context_log_preserves_torn_event_log_bytes() {
        use std::io::Write as _;

        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("locked-no-trunc").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;

            // Append a torn trailing line to event_log.jsonl and hold an exclusive lock on contexts.jsonl.
            let mut ev_file =
                fs::OpenOptions::new().append(true).open(tmp.path.join("event_log.jsonl")).ok()?;
            ev_file.write_all(b"{\"kind\":\"accepted\",\"torn_tail").ok()?;
            drop(ev_file);
            let before = snapshot_dir(&tmp.path)?;

            let ctx_lock = fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(tmp.path.join("contexts.jsonl"))
                .ok()?;
            ctx_lock.try_lock().ok()?;

            let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
            let res = reconcile_session_jobs(&ReconcileOptions {
                state_dir,
                target: ReconcileTarget::All,
                evidence: ev,
                format: OutputFormat::Json,
            });
            assert!(matches!(
                res,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::LockHeld
                )))
            ));
            drop(ctx_lock.unlock());
            drop(ctx_lock);
            assert_eq!(snapshot_dir(&tmp.path)?, before);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_preflights_event_id_exhaustion_without_partial_writes() {
        use symbiote_event_log::EventId;
        use symbiote_runtime::{COORDINATOR_PRODUCER, EnvError, EventLogStore as _, RuntimeError};

        let checked = (|| -> Option<()> {
            let tmp_ev = TempReconcileDir::new("event-id-exhausted").ok()?;
            let state_ev = tmp_ev.state_dir()?;
            seed_two_in_doubt_jobs(&state_ev)?;
            let persistence = SessionPersistence::open(state_ev.as_str()).ok()?;
            let mut store = persistence.open_event_log().ok()?;
            let penultimate = EventId::try_new(1, 9_223_372_036_854_775_806).ok()?;
            store.persist_rejected(penultimate, "pin near sequence limit").ok()?;
            drop(store);

            let before_ev = snapshot_dir(&tmp_ev.path)?;
            let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
            let res_ev = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_ev,
                target: ReconcileTarget::Job(JobId::const_new::<2>()),
                evidence: ev,
                format: OutputFormat::Json,
            });
            assert!(matches!(
                res_ev,
                Err(AppError::Runtime(RuntimeError::Env(EnvError::EventSeqExhausted(producer))))
                    if producer == COORDINATOR_PRODUCER
            ));
            assert_eq!(snapshot_dir(&tmp_ev.path)?, before_ev);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_preflights_replacement_job_id_exhaustion_without_partial_writes() {
        use symbiote_kernel::{RevisionId, ScopeInstanceId};
        use symbiote_runtime::{EnvError, RuntimeError};

        let checked = (|| -> Option<()> {
            let tmp_job = TempReconcileDir::new("job-id-exhausted").ok()?;
            let state_job = tmp_job.state_dir()?;
            let p_job = SessionPersistence::open(state_job.as_str()).ok()?;
            let s_job = p_job.open_event_log().ok()?;
            let (ctx_log, ctxs) = p_job.open_context_log::<String>().ok()?;
            let wf = two_parallel_workflow()?;
            let tag = GuardTag::const_new::<1>();
            let j_fork = JobId::const_new::<9_223_372_036_854_775_804>();
            let j_a = JobId::const_new::<9_223_372_036_854_775_805>();
            let j_b = JobId::const_new::<9_223_372_036_854_775_806>();
            let mut coord = Coordinator::with_context_sink(
                s_job,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::with_initial_ids(
                    j_fork,
                    ScopeInstanceId::const_new::<2>(),
                    RevisionId::const_new::<2>(),
                ),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::try_new(vec!["root".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            coord
                .worker_mut()
                .reports
                .push_back(symbiote_runtime::WorkerReport::Started { job: j_fork });
            coord.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
                job: j_fork,
                outcome: tag,
                context_delta: vec!["forked".to_owned()],
                expansion: None,
            });
            for _ in 0..6 {
                drop(coord.tick().ok()?);
            }
            drop(coord.mark_in_doubt(j_a).ok()?);
            drop(coord.mark_in_doubt(j_b).ok()?);
            drop(coord);

            let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
            let before_all = snapshot_dir(&tmp_job.path)?;
            let res_all = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_job.clone(),
                target: ReconcileTarget::All,
                evidence: ev.clone(),
                format: OutputFormat::Json,
            });
            assert!(matches!(
                res_all,
                Err(AppError::Runtime(RuntimeError::Env(EnvError::JobIdExhausted)))
            ));
            assert_eq!(snapshot_dir(&tmp_job.path)?, before_all);

            let one = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_job.clone(),
                target: ReconcileTarget::Job(j_a),
                evidence: ev.clone(),
                format: OutputFormat::Json,
            })
            .ok()?;
            assert!(matches!(
                one.reconciled_jobs[0].resolution,
                ReconcileResolution::Retried { replacement_job, .. }
                    if replacement_job == JobId::const_new::<9_223_372_036_854_775_807>()
            ));

            let before_last = snapshot_dir(&tmp_job.path)?;
            let res_last = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_job,
                target: ReconcileTarget::Job(j_b),
                evidence: ev,
                format: OutputFormat::Json,
            });
            assert!(matches!(
                res_last,
                Err(AppError::Runtime(RuntimeError::Env(EnvError::JobIdExhausted)))
            ));
            assert_eq!(snapshot_dir(&tmp_job.path)?, before_last);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_counts_remaining_orphaned_submitted_and_running_siblings_under_lock() {
        let checked = (|| -> Option<()> {
            let ev = ReconcileEvidence::from_str("verified worker exited").ok()?;
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let tag = GuardTag::const_new::<1>();

            for start_j3_running in [false, true] {
                let label = if start_j3_running {
                    "remaining-orphaned-running"
                } else {
                    "remaining-orphaned-submitted"
                };
                let tmp = TempReconcileDir::new(label).ok()?;
                let state_dir = tmp.state_dir()?;
                let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
                let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
                let wf = two_parallel_workflow()?;
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::try_new(vec!["root".to_owned()]).ok()?,
                            tag,
                        )
                        .ok()?,
                );
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                coord
                    .worker_mut()
                    .reports
                    .push_back(symbiote_runtime::WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["forked".to_owned()],
                    expansion: None,
                });
                for _ in 0..6 {
                    drop(coord.tick().ok()?);
                }
                if start_j3_running {
                    coord
                        .worker_mut()
                        .reports
                        .push_back(symbiote_runtime::WorkerReport::Started { job: j3 });
                    drop(coord.tick().ok()?);
                }
                // Leave j3 orphaned in Submitted/Running (NOT explicitly marked InDoubt).
                drop(coord);

                let first = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::Job(j2),
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                })
                .ok()?;
                assert_eq!(first.reconciled_jobs.len(), 1);
                assert_eq!(first.reconciled_jobs[0].original_job, j2);
                assert_eq!(first.remaining_in_doubt.into_inner(), 1);
                assert_eq!(first.disposition, StatusDisposition::InDoubt);

                let second = reconcile_session_jobs(&ReconcileOptions {
                    state_dir,
                    target: ReconcileTarget::Job(j3),
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                })
                .ok()?;
                assert_eq!(second.reconciled_jobs.len(), 1);
                assert_eq!(second.reconciled_jobs[0].original_job, j3);
                assert_eq!(second.remaining_in_doubt.into_inner(), 0);
                assert_eq!(second.disposition, StatusDisposition::Active);
                assert!(ReconciledJobList::default().is_empty());
                assert_eq!(second.reconciled_jobs.clone(), second.reconciled_jobs);
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_reconcile_worker_evidence_reuse_and_missing_target_errors() {
        use symbiote_context::EffectiveInput;
        use symbiote_kernel::{ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId};
        use symbiote_runtime::{
            DispatchedJob, ProducerProvenance, SessionBinding, SessionOriginDigest, WorkerError,
            WorkerSessionError,
        };

        let checked = (|| -> Option<()> {
            let mut rw = ReconcileWorker::default();
            let job_spec = DispatchedJob {
                job_id: JobId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            };
            assert!(matches!(rw.dispatch(job_spec.clone()), Err(WorkerError::DispatchRejected(_))));
            assert_eq!(rw.producer_provenance(&job_spec), ProducerProvenance::Synthetic);
            let b1 = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"origin-1"),
            );
            let b2 = SessionBinding::new(
                SessionId::const_new::<2>(),
                SessionOriginDigest::from_bytes(b"origin-2"),
            );
            assert_eq!(rw.bind_session(b1), Ok(()));
            assert_eq!(rw.bind_session(b1), Ok(()));
            assert_eq!(rw.bind_session(b2), Err(WorkerSessionError::AlreadyBound(b1)));

            assert_eq!(RetryWitnessId::from_masked_u64(0), RetryWitnessId::const_new::<1>());
            assert_eq!(
                RetryWitnessId::from_masked_u64(0x8000_0000_0000_0000),
                RetryWitnessId::const_new::<1>()
            );

            let tmp_reuse = TempReconcileDir::new("evidence-reuse").ok()?;
            let reuse_dir = tmp_reuse.state_dir()?;
            seed_two_in_doubt_jobs(&reuse_dir)?;
            let j2 = JobId::const_new::<2>();
            let ev = ReconcileEvidence::from_str("confirmed worker dead").ok()?;
            let expected_witness = derive_retry_witness_id(SessionId::const_new::<1>(), j2, &ev);
            let expected_safety = RetrySafetyEvidence::explicit_policy(expected_witness);
            let pre_recorded_id = {
                let p = SessionPersistence::open(reuse_dir.as_str()).ok()?;
                let (s, c_log, ctxs) = p.open_session_logs::<String>().ok()?;
                let mut coord = Coordinator::recover_with_context_sink(
                    s,
                    InMemoryPatternCatalog::new(),
                    ReconcileWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    c_log,
                )
                .ok()?;
                coord.record_retry_evidence(j2, expected_safety).ok()?.id()
            };
            let reused = reconcile_session_jobs(&ReconcileOptions {
                state_dir: reuse_dir.clone(),
                target: ReconcileTarget::Job(j2),
                evidence: ev.clone(),
                format: OutputFormat::Json,
            })
            .ok()?;
            assert_eq!(reused.reconciled_jobs.len(), 1);
            assert!(matches!(
                reused.reconciled_jobs[0].resolution,
                ReconcileResolution::Retried { evidence_event, .. } if evidence_event == pre_recorded_id
            ));

            let missing_job = reconcile_session_jobs(&ReconcileOptions {
                state_dir: reuse_dir,
                target: ReconcileTarget::Job(JobId::const_new::<999>()),
                evidence: ev,
                format: OutputFormat::Json,
            });
            assert!(matches!(missing_job, Err(AppError::InvalidConfig { field: "job", .. })));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_rejects_unstarted_and_damaged_missing_event_log_dirs() {
        let checked = (|| -> Option<()> {
            let ev = ReconcileEvidence::from_str("confirmed worker dead").ok()?;
            let tmp_empty = TempReconcileDir::new("missing-ev-log").ok()?;
            let empty_dir = tmp_empty.state_dir()?;
            let opts = ReconcileOptions {
                state_dir: empty_dir,
                target: ReconcileTarget::All,
                evidence: ev,
                format: OutputFormat::Text,
            };

            // Missing event_log.jsonl beside plan_bindings.json fails closed as store damage.
            assert!(matches!(
                reconcile_session_jobs(&opts),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::Io {
                        op: symbiote_runtime::StoreIoOp::OpenFile,
                        kind: symbiote_runtime::StoreIoErrorKind::NotFound,
                    }
                )))
            ));

            // Removing plan_bindings.json leaves a truly empty unstarted directory.
            fs::remove_file(tmp_empty.path.join("plan_bindings.json")).ok()?;
            assert!(matches!(
                reconcile_session_jobs(&opts),
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("cannot reconcile empty state directory")
                        && detail.contains("zero persisted events")
            ));

            // Empty contexts.jsonl alone also stays classified as an unstarted directory.
            fs::write(tmp_empty.path.join("contexts.jsonl"), b"").ok()?;
            assert!(matches!(
                reconcile_session_jobs(&opts),
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("cannot reconcile empty state directory")
                        && detail.contains("zero persisted events")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_missing_empty_unstarted_and_conflicting_reconcile_state_dirs() {
        use symbiote_event_log::EventId;
        use symbiote_runtime::{EventLogSnapshot, EventLogStore as _, RuntimeError};

        let checked = (|| -> Option<()> {
            let ev = ReconcileEvidence::from_str("confirmed worker dead").ok()?;
            let missing_dir = StateDirPath::from_str(&format!(
                "{}/symbiote-reconcile-nonexistent-{}",
                std::env::temp_dir().display(),
                std::process::id()
            ))
            .ok()?;
            assert!(matches!(
                reconcile_session_jobs(&ReconcileOptions {
                    state_dir: missing_dir,
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Text,
                }),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            let tmp_empty = TempReconcileDir::new("empty-dir").ok()?;
            let empty_dir = tmp_empty.state_dir()?;
            let p_empty = SessionPersistence::open(empty_dir.as_str()).ok()?;
            fs::write(p_empty.event_log_path(), b"").ok()?;
            assert!(matches!(
                reconcile_session_jobs(&ReconcileOptions {
                    state_dir: empty_dir.clone(),
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Text,
                }),
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("cannot reconcile empty state directory")
                        && detail.contains("zero persisted events")
            ));

            {
                let mut ev_store = p_empty.open_event_log().ok()?;
                ev_store
                    .persist_rejected(EventId::try_new(1, 50).ok()?, "unstarted refusal")
                    .ok()?;
            }
            assert!(matches!(
                reconcile_session_jobs(&ReconcileOptions {
                    state_dir: empty_dir.clone(),
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Text,
                }),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            let tmp_conf = TempReconcileDir::new("snapshot-conflict").ok()?;
            let conf_dir = tmp_conf.state_dir()?;
            seed_two_in_doubt_jobs(&conf_dir)?;
            let p_conf = SessionPersistence::open(conf_dir.as_str()).ok()?;
            let snap = p_conf.load_readonly_event_log_snapshot().ok()?;
            let first_id = snap.accepted.first()?.id();
            let tmp_rej_line = TempReconcileDir::new("rej-line").ok()?;
            let p_line = SessionPersistence::open(tmp_rej_line.state_dir()?.as_str()).ok()?;
            let mut line_store = p_line.open_event_log().ok()?;
            line_store.persist_rejected(first_id, "conflict").ok()?;
            drop(line_store);
            let rej_line = fs::read_to_string(p_line.event_log_path()).ok()?;
            let mut raw_log = fs::read_to_string(p_conf.event_log_path()).ok()?;
            raw_log.push_str(&rej_line);
            fs::write(p_conf.event_log_path(), raw_log).ok()?;
            assert!(matches!(
                reconcile_session_jobs(&ReconcileOptions {
                    state_dir: conf_dir,
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Text,
                }),
                Err(AppError::Runtime(RuntimeError::Store(_)))
            ));

            let conflict_snap =
                EventLogSnapshot { accepted: snap.accepted, rejected: vec![first_id] };
            assert_eq!(
                super::super::validate_reconcile_event_snapshot(
                    &ReconcileOptions {
                        state_dir: empty_dir,
                        target: ReconcileTarget::All,
                        evidence: ev,
                        format: OutputFormat::Text,
                    },
                    &conflict_snap,
                )
                .err(),
                Some(AppError::Runtime(RuntimeError::SnapshotConflict(first_id)))
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_reconcile_helper_error_paths_and_missing_job_planners() {
        use symbiote_context::ContextStore;
        use symbiote_event_log::EventId;
        use symbiote_kernel::{ExecutionState, Fact};
        use symbiote_runtime::EventLogSnapshot;

        let checked = (|| -> Option<()> {
            let tmp_empty = TempReconcileDir::new("helper-empty").ok()?;
            let empty_dir = tmp_empty.state_dir()?;
            let ev = ReconcileEvidence::from_str("confirmed worker dead").ok()?;
            let j2 = JobId::const_new::<2>();

            let locked_err = super::super::LockedReconcileError::from(AppError::MissingConfig("x"));
            assert_eq!(locked_err.0, AppError::MissingConfig("x"));

            let wrong_fact = Fact::JobInDoubt { job: j2, causes: vec![] };
            assert!(matches!(
                super::super::extract_replacement_job(j2, &wrong_fact),
                Err(AppError::InvalidConfig { field: "job", .. })
            ));

            let dummy_entry = super::super::ReconciledJobEntry {
                original_job: j2,
                resolution: ReconcileResolution::Cancelled {
                    cancelled_event: EventId::try_new(1, 1).ok()?,
                },
            };
            assert!(matches!(
                super::super::checked_reconciled_job_list(vec![
                    dummy_entry;
                    crate::status::MAX_STATUS_JOBS + 1
                ]),
                Err(AppError::InvalidConfig { field: "reconciled_jobs", .. })
            ));

            let empty_opts = ReconcileOptions {
                state_dir: empty_dir,
                target: ReconcileTarget::All,
                evidence: ev.clone(),
                format: OutputFormat::Text,
            };
            assert!(matches!(
                super::super::validate_reconcile_snapshot(
                    &empty_opts,
                    Path::new(empty_opts.state_dir.as_str()),
                    &EventLogSnapshot::default(),
                    &ContextStore::new(),
                    symbiote_event_log::EventCapacity::const_new::<16>(),
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            let empty_state = ExecutionState::new();
            assert!(
                super::super::validate_retry_evidence_headroom(
                    empty_state.view(),
                    SessionId::const_new::<1>(),
                    &[JobId::const_new::<99>()],
                    &ev,
                )
                .is_ok()
            );
            let empty_budget = super::super::required_reconcile_resources(
                empty_state.view(),
                SessionId::const_new::<1>(),
                &[JobId::const_new::<99>()],
                &ev,
            );
            assert_eq!(empty_budget.events, 0);
            assert_eq!(empty_budget.replacement_jobs, 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_corrupt_or_missing_versioned_capacity_plan_bindings_without_mutation() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("corrupt-bindings").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let ev = ReconcileEvidence::from_str("confirmed worker dead").ok()?;
            let bindings_path = tmp.path.join("plan_bindings.json");

            for (payload, expected_field) in [
                (r#"{"format_version":2,"filter":"runnable","bindings":[]}"#, "capacity"),
                (r#"{"format_version":2,"filter":"runnable","capacity":2"#, "state_dir"),
            ] {
                fs::write(&bindings_path, payload).ok()?;
                let before = snapshot_dir(&tmp.path)?;
                let err = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::All,
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                });
                assert!(matches!(
                    err,
                    Err(AppError::InvalidConfig { field, .. }) if field == expected_field
                ));
                assert_eq!(snapshot_dir(&tmp.path)?, before);
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod reconciled_job_list {
    use symbiote_event_log::EventId;

    use super::*;

    fn sample_entry(job_raw: u64) -> Option<super::super::ReconciledJobEntry> {
        Some(super::super::ReconciledJobEntry {
            original_job: JobId::try_from_u64(job_raw)?,
            resolution: ReconcileResolution::Cancelled {
                cancelled_event: EventId::try_new(1, job_raw).ok()?,
            },
        })
    }

    mod try_new {
        use super::*;

        #[test]
        fn accepts_bounded_items_and_rejects_overflow() {
            let checked = (|| -> Option<()> {
                let entry = sample_entry(1)?;
                let ok = ReconciledJobList::try_new(vec![entry]).ok()?;
                assert_eq!(ok.len(), 1);
                let err =
                    ReconciledJobList::try_new(vec![entry; crate::status::MAX_STATUS_JOBS + 1]);
                assert!(err.is_err());
                if let Err(e) = err {
                    assert_eq!(e.actual(), crate::status::MAX_STATUS_JOBS + 1);
                    assert_eq!(e.max(), crate::status::MAX_STATUS_JOBS);
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod as_slice {
        use super::*;

        #[test]
        fn returns_exact_wrapped_entries() {
            let checked = (|| -> Option<()> {
                let e1 = sample_entry(1)?;
                let e2 = sample_entry(2)?;
                let list = ReconciledJobList::try_new(vec![e1, e2]).ok()?;
                assert_eq!(list.as_slice(), &[e1, e2]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod deref {
        use super::*;

        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method module layout for Deref::deref"
        )]
        mod deref {
            use super::*;

            #[test]
            fn derefs_to_underlying_slice() {
                let checked = (|| -> Option<()> {
                    let e1 = sample_entry(1)?;
                    let list = ReconciledJobList::try_new(vec![e1]).ok()?;
                    let slice: &[crate::reconcile::ReconciledJobEntry] = &list;
                    assert_eq!(slice, &[e1]);
                    let empty_list = ReconciledJobList::default();
                    let empty_slice: &[crate::reconcile::ReconciledJobEntry] = &empty_list;
                    assert_eq!(empty_slice, &[]);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }
}

mod reconcile_rationale_provenance {
    use super::*;

    #[test]
    fn persists_rationale_for_retried_and_cancelled_jobs_and_refuses_corrupt_provenance_readonly() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("rationale-prov").ok()?;
            let state_dir = tmp.state_dir()?;
            let session_id = SessionId::const_new::<1>();
            seed_two_in_doubt_jobs(&state_dir)?;
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let ev_retry = ReconcileEvidence::from_str("operator confirmed worker exited").ok()?;
            let summary_retry = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(j2),
                evidence: ev_retry.clone(),
                format: OutputFormat::Text,
            })
            .ok()?;
            assert_eq!(summary_retry.reconciled_jobs.len(), 1);

            let status = crate::status::inspect_session_status(&state_dir).ok()?;
            let job2_status = status.jobs.iter().find(|j| j.job_id == j2)?;
            let expected_witness = derive_retry_witness_id(session_id, j2, &ev_retry);
            assert_eq!(job2_status.reconciliations.len(), 1);
            assert!(matches!(
                &job2_status.reconciliations[0],
                crate::provenance::ReconcileRationaleProvenance::Resolved {
                    witness_id: Some(w),
                    rationale,
                    ..
                } if *w == expected_witness && rationale == &ev_retry
            ));

            // Corrupt provenance.jsonl refuses reconcile read-only without mutating state_dir.
            let prov_path = tmp.path.join(crate::provenance::PROVENANCE_LOG_FILE_NAME);
            let backup = fs::read(&prov_path).ok()?;
            fs::write(&prov_path, b"corrupt-json\n").ok()?;
            let before = snapshot_dir(&tmp.path)?;
            let refused = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(j3),
                evidence: ev_retry,
                format: OutputFormat::Text,
            });
            assert!(matches!(refused, Err(AppError::InvalidConfig { field: "provenance", .. })));
            assert_eq!(snapshot_dir(&tmp.path)?, before);
            fs::write(&prov_path, backup).ok()?;

            // Cancel-requested job persists rationale with witness_id: None.
            let cancel_tmp = TempReconcileDir::new("rationale-cancel").ok()?;
            let cancel_dir = cancel_tmp.state_dir()?;
            seed_two_in_doubt_jobs(&cancel_dir)?;
            let persistence = SessionPersistence::open(cancel_dir.as_str()).ok()?;
            let (ev_store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
            let mut coord = Coordinator::recover_with_context_sink(
                ev_store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            )
            .ok()?;
            coord
                .worker_mut()
                .reports
                .push_back(symbiote_runtime::WorkerReport::Reconciled { job: j2 });
            drop(coord.tick().ok()?);
            drop(coord.request_cancel(j2).ok()?);
            drop(coord.mark_in_doubt(j2).ok()?);
            drop(coord);

            let ev_cancel =
                ReconcileEvidence::from_str("operator confirmed cancelled worker stopped").ok()?;
            let cancel_summary = reconcile_session_jobs(&ReconcileOptions {
                state_dir: cancel_dir.clone(),
                target: ReconcileTarget::Job(j2),
                evidence: ev_cancel.clone(),
                format: OutputFormat::Text,
            })
            .ok()?;
            assert!(matches!(
                cancel_summary.reconciled_jobs[0].resolution,
                ReconcileResolution::Cancelled { .. }
            ));
            let cancel_status = crate::status::inspect_session_status(&cancel_dir).ok()?;
            let jc_status = cancel_status.jobs.iter().find(|j| j.job_id == j2)?;
            assert_eq!(jc_status.reconciliations.len(), 1);
            assert!(matches!(
                &jc_status.reconciliations[0],
                crate::provenance::ReconcileRationaleProvenance::Resolved {
                    witness_id: None,
                    rationale,
                    ..
                } if rationale == &ev_cancel
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn validate_reconcile_helpers_propagate_all_error_branches() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("validate-helpers-errors").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let ev = ReconcileEvidence::from_str("operator confirmed worker exited").ok()?;
            let opts = ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::All,
                evidence: ev.clone(),
                format: OutputFormat::Json,
            };

            let readonly = SessionPersistence::open_readonly(state_dir.as_str()).ok()?;
            let snap = readonly.load_readonly_event_log_snapshot().ok()?;
            let ctxs = readonly.load_readonly_contexts::<String>().ok()?;

            // 1. Corrupt event replay in validate_reconcile_event_snapshot (duplicate SessionStarted).
            let mut bad_snap = snap.clone();
            if let Some(first) = snap.accepted.first().cloned() {
                bad_snap.accepted.push(first);
            }
            assert!(super::super::validate_reconcile_event_snapshot(&opts, &bad_snap).is_err());

            // 2. Context replay failure with empty ContextStore.
            let (state, session_id) =
                super::super::validate_reconcile_event_snapshot(&opts, &snap).ok()?;
            let empty_ctxs = symbiote_context::ContextStore::<String>::new();
            let cap1024 = symbiote_event_log::EventCapacity::const_new::<1024>();
            let cap1 = symbiote_event_log::EventCapacity::const_new::<1>();
            assert!(
                super::super::validate_reconcile_contexts_and_targets(
                    &opts,
                    &tmp.path,
                    &state,
                    session_id,
                    &snap,
                    &empty_ctxs,
                    cap1024,
                )
                .is_err()
            );

            // 3. Corrupt plan_bindings.json.
            let bindings_path = tmp.path.join("plan_bindings.json");
            fs::write(&bindings_path, b"not-json").ok()?;
            assert!(
                super::super::validate_reconcile_contexts_and_targets(
                    &opts, &tmp.path, &state, session_id, &snap, &ctxs, cap1024,
                )
                .is_err()
            );
            fs::remove_file(&bindings_path).ok()?;

            // 4. Corrupt provenance.jsonl.
            let prov_path = tmp.path.join(crate::provenance::PROVENANCE_LOG_FILE_NAME);
            fs::write(&prov_path, b"bad-prov\n").ok()?;
            assert!(
                super::super::validate_reconcile_contexts_and_targets(
                    &opts, &tmp.path, &state, session_id, &snap, &ctxs, cap1024,
                )
                .is_err()
            );
            fs::remove_file(&prov_path).ok()?;

            // 5. Missing target job and insufficient max_events capacity.
            let bad_target = ReconcileOptions {
                target: ReconcileTarget::Job(JobId::const_new::<99>()),
                ..opts.clone()
            };
            assert!(
                super::super::validate_reconcile_contexts_and_targets(
                    &bad_target,
                    &tmp.path,
                    &state,
                    session_id,
                    &snap,
                    &ctxs,
                    cap1024,
                )
                .is_err()
            );
            assert!(
                super::super::validate_reconcile_contexts_and_targets(
                    &opts, &tmp.path, &state, session_id, &snap, &ctxs, cap1,
                )
                .is_err()
            );

            // 6. Corrupt contexts.jsonl refuses validate_reconcile_readonly cleanly.
            let ctx_path = tmp.path.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);
            fs::write(&ctx_path, b"corrupt-context\n").ok()?;
            assert!(reconcile_session_jobs(&opts).is_err());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_worker_implements_all_required_worker_port_methods_cleanly() {
        use symbiote_context::{Context, EffectiveInput};
        use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID, SessionId};
        use symbiote_petri::TransitionId;
        use symbiote_runtime::{
            CancelSignal, DispatchedJob, JobDeadlineTarget, JobReportCursor, JobReportSeq,
            ProducerProvenance, SessionBinding, SessionOriginDigest, WorkerJobOwnership,
            WorkerPort, WorkerRetentionState,
        };

        let mut worker = super::super::ReconcileWorker::default();
        let job_id = JobId::const_new::<1>();
        let job = DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: None,
        };
        assert_eq!(worker.producer_provenance(&job), ProducerProvenance::Synthetic);
        assert!(worker.dispatch(job).is_err());
        worker.send_cancel(job_id, CancelSignal::FenceRetired);
        assert_eq!(worker.poll_report(), None);
        assert_eq!(worker.poll_durable_report(), None);
        assert_eq!(worker.poll_sequenced_report(), None);
        worker.acknowledge_report(job_id);
        assert_eq!(worker.unacknowledged_report(), None);
        assert_eq!(worker.unacknowledged_report_seq(), None);
        assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Unknown);
        assert_eq!(
            worker.next_job_deadline(JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
            }),
            None
        );
        assert_eq!(worker.current_epoch_millis(), None);
        assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
        assert_eq!(worker.session_binding(), None);
        assert_eq!(worker.session_initial_context(), None);

        let binding =
            SessionBinding::new(SessionId::const_new::<1>(), SessionOriginDigest::from_bytes(b"r"));
        let ctx = Context::empty();
        assert_eq!(worker.verify_session_binding(binding), Ok(()));
        assert_eq!(worker.verify_session_binding_with_context(binding, &ctx), Ok(()));
        assert_eq!(worker.bind_session(binding), Ok(()));
        assert_eq!(worker.bind_session_with_context(binding, &ctx), Ok(()));
        assert_eq!(worker.session_binding(), Some(binding));
        assert_eq!(worker.session_initial_context(), Some(&ctx));
        worker.restore_job_report_cursor(job_id, JobReportCursor::Next(JobReportSeq::INITIAL));
        worker.deliver_steering_guidance(job_id, &[]);
    }

    #[test]
    fn reconcile_error_paths_cover_non_in_doubt_lookup_and_unhealthy_artifact_dir() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("reconcile-error-paths").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let j1 = JobId::const_new::<1>();
            let session_id = SessionId::const_new::<1>();
            let ev = ReconcileEvidence::from_str("operator check").ok()?;
            let witness = derive_retry_witness_id(session_id, j1, &ev);
            let expected_safety = symbiote_kernel::RetrySafetyEvidence::explicit_policy(witness);

            // find_matching_evidence_for_current_in_doubt returns None for a non-InDoubt job (j1 is Succeeded).
            let persistence = SessionPersistence::open_readonly(state_dir.as_str()).ok()?;
            let snapshot = persistence.load_readonly_event_log_snapshot().ok()?;
            let state = symbiote_kernel::ExecutionState::replay(&snapshot.accepted).ok()?;
            assert_eq!(
                super::super::find_matching_evidence_for_current_in_doubt(
                    state.view(),
                    j1,
                    expected_safety,
                ),
                None
            );

            // Corrupt artifacts path into a regular file: validate_reconcile_readonly fails closed.
            let artifacts_path = Path::new(state_dir.as_str()).join("artifacts");
            drop(std::fs::remove_dir_all(&artifacts_path));
            std::fs::write(&artifacts_path, b"not-a-directory").ok()?;
            let res = reconcile_session_jobs(&ReconcileOptions {
                state_dir,
                target: ReconcileTarget::All,
                evidence: ev,
                format: OutputFormat::Json,
            });
            assert!(matches!(
                res,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_fails_closed_without_writing_when_plan_bindings_is_missing() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("reconcile-missing-bindings").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            fs::remove_file(tmp.path.join("plan_bindings.json")).ok()?;
            let before = snapshot_dir(&tmp.path)?;
            let ev = ReconcileEvidence::from_str("operator check").ok()?;
            let res = reconcile_session_jobs(&ReconcileOptions {
                state_dir,
                target: ReconcileTarget::All,
                evidence: ev,
                format: OutputFormat::Json,
            });
            assert!(matches!(
                res,
                Err(AppError::InvalidConfig { field: "state_dir", detail })
                    if detail.contains("without persisted `plan_bindings.json`")
            ));
            assert_eq!(snapshot_dir(&tmp.path)?, before);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_truncates_torn_trailing_provenance_line_before_appending_rationale() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("reconcile-torn-provenance").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let prov_path = tmp.path.join(crate::provenance::PROVENANCE_LOG_FILE_NAME);
            fs::write(&prov_path, b"{\"format_version\":1,\"kind\":\"reconcile").ok()?;

            let before = crate::status::inspect_session_status(&state_dir).ok()?;
            assert_eq!(
                before.provenance_log_tail_health,
                crate::status::ProvenanceLogTailHealth::TornTrailingLine
            );

            let ev = ReconcileEvidence::from_str("operator confirmed torn tail safe").ok()?;
            let summary = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::All,
                evidence: ev.clone(),
                format: OutputFormat::Json,
            })
            .ok()?;
            assert_eq!(summary.reconciled_jobs.len(), 2);

            let after = crate::status::inspect_session_status(&state_dir).ok()?;
            assert_eq!(
                after.provenance_log_tail_health,
                crate::status::ProvenanceLogTailHealth::Clean
            );
            let resolved_count = after
                .jobs
                .iter()
                .flat_map(|j| j.reconciliations.iter())
                .filter(|rec| {
                    matches!(
                        rec,
                        crate::provenance::ReconcileRationaleProvenance::Resolved {
                            rationale, ..
                        } if rationale == &ev
                    )
                })
                .count();
            assert_eq!(resolved_count, 2);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_succeeds_in_second_doubt_after_exhausting_budget_in_first_doubt() {
        use symbiote_kernel::{MAX_RETRY_EVIDENCE_PER_JOB, RetrySafetyEvidence, RetryWitnessId};
        use symbiote_runtime::WorkerReport;

        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("second-doubt-budget").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let j2 = JobId::const_new::<2>();
            {
                let p = SessionPersistence::open(state_dir.as_str()).ok()?;
                let (store, ctx_log, ctxs) = p.open_session_logs::<String>().ok()?;
                let mut coord = Coordinator::recover_with_context_sink(
                    store,
                    InMemoryPatternCatalog::new(),
                    ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                )
                .ok()?;
                for idx in 1..=u64::try_from(MAX_RETRY_EVIDENCE_PER_JOB).ok()? {
                    let ev =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(idx)?);
                    drop(coord.record_retry_evidence(j2, ev).ok()?);
                }
            }

            // While doubt 1 is at 16 evidence records, reconcile refuses new evidence fail-closed.
            let ev = ReconcileEvidence::from_str("confirmed worker dead in second doubt").ok()?;
            assert!(matches!(
                reconcile_session_jobs(&ReconcileOptions {
                    state_dir: state_dir.clone(),
                    target: ReconcileTarget::Job(j2),
                    evidence: ev.clone(),
                    format: OutputFormat::Json,
                }),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(
                    symbiote_kernel::KernelError::RetryEvidenceLimitExceeded { job, .. }
                ))) if job == j2
            ));

            // Reconciling back to Running and entering doubt 2 resets the per-doubt budget.
            {
                let p = SessionPersistence::open(state_dir.as_str()).ok()?;
                let (store, ctx_log, ctxs) = p.open_session_logs::<String>().ok()?;
                let mut coord = Coordinator::recover_with_context_sink(
                    store,
                    InMemoryPatternCatalog::new(),
                    ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                )
                .ok()?;
                coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j2 });
                drop(coord.tick().ok()?);
                assert_eq!(coord.view().job(j2)?.phase(), symbiote_kernel::JobPhase::Running);
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j2 });
                drop(coord.tick().ok()?);
                assert_eq!(coord.view().job(j2)?.phase(), symbiote_kernel::JobPhase::InDoubt);
            }

            let out = reconcile_session_jobs(&ReconcileOptions {
                state_dir,
                target: ReconcileTarget::Job(j2),
                evidence: ev,
                format: OutputFormat::Json,
            })
            .ok()?;
            assert_eq!(out.reconciled_jobs.len(), 1);
            assert!(matches!(
                out.reconciled_jobs[0].resolution,
                ReconcileResolution::Retried { .. }
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn validate_reconcile_snapshot_rejects_unstarted_corrupt_missing_exhausted_and_tight_capacity()
    {
        use symbiote_context::ContextStore;
        use symbiote_event_log::{EventCapacity, EventId};
        use symbiote_kernel::{MAX_RETRY_EVIDENCE_PER_JOB, RetrySafetyEvidence, RetryWitnessId};
        use symbiote_runtime::{EventLogSnapshot, EventLogStore as _};

        use crate::reconcile::validate_reconcile_snapshot;

        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("validate-snapshot-errors").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let ev = ReconcileEvidence::from_str("operator validation check").ok()?;
            let opts = |target| ReconcileOptions {
                state_dir: state_dir.clone(),
                target,
                evidence: ev.clone(),
                format: OutputFormat::Json,
            };
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();

            // 1. Unstarted snapshot (non-empty via rejected ID, zero accepted events).
            let unstarted = EventLogSnapshot {
                accepted: Vec::new(),
                rejected: vec![EventId::try_new(1, 1).ok()?],
            };
            assert!(matches!(
                validate_reconcile_snapshot(
                    &opts(ReconcileTarget::All),
                    &tmp.path,
                    &unstarted,
                    &ContextStore::new(),
                    EventCapacity::MAX,
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            // Fill j2's current doubt episode with 16 retry evidence records.
            {
                let p = SessionPersistence::open(state_dir.as_str()).ok()?;
                let (store, ctx_log, ctxs) = p.open_session_logs::<String>().ok()?;
                let mut coord = Coordinator::recover_with_context_sink(
                    store,
                    InMemoryPatternCatalog::new(),
                    ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                )
                .ok()?;
                for idx in 1..=u64::try_from(MAX_RETRY_EVIDENCE_PER_JOB).ok()? {
                    let safety =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(idx)?);
                    drop(coord.record_retry_evidence(j2, safety).ok()?);
                }
            }
            let p = SessionPersistence::open(state_dir.as_str()).ok()?;
            let (store, _ctx_log, ctxs) = p.open_session_logs::<String>().ok()?;
            let snapshot = store.load_snapshot().ok()?;
            drop(store);

            // 2. Unknown target job rejected inside locked validation.
            assert!(matches!(
                validate_reconcile_snapshot(
                    &opts(ReconcileTarget::Job(JobId::const_new::<9999>())),
                    &tmp.path,
                    &snapshot,
                    &ctxs,
                    EventCapacity::MAX,
                ),
                Err(AppError::InvalidConfig { field: "job", .. })
            ));

            // 3. Exhausted current-doubt retry evidence headroom rejected inside locked validation.
            assert!(matches!(
                validate_reconcile_snapshot(
                    &opts(ReconcileTarget::Job(j2)),
                    &tmp.path,
                    &snapshot,
                    &ctxs,
                    EventCapacity::MAX,
                ),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(
                    symbiote_kernel::KernelError::RetryEvidenceLimitExceeded { job, .. }
                ))) if job == j2
            ));

            // 4. Tight event capacity rejected for j3 (which still has retry headroom).
            assert!(matches!(
                validate_reconcile_snapshot(
                    &opts(ReconcileTarget::Job(j3)),
                    &tmp.path,
                    &snapshot,
                    &ctxs,
                    EventCapacity::const_new::<1>(),
                ),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::EventLogCapacityExceeded))
            ));

            // 5. Corrupt provenance log rejected inside locked validation.
            fs::write(tmp.path.join("provenance.jsonl"), "{not-valid-json\n").ok()?;
            let bad_prov = validate_reconcile_snapshot(
                &opts(ReconcileTarget::Job(j3)),
                &tmp.path,
                &snapshot,
                &ctxs,
                EventCapacity::MAX,
            );
            assert!(bad_prov.is_err());

            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn validate_reconcile_snapshot_rejects_missing_job_artifact_under_lock() {
        use symbiote_event_log::EventCapacity;
        use symbiote_runtime::EventLogStore as _;

        use crate::reconcile::validate_reconcile_snapshot;

        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("validate-snapshot-missing-art").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let ev = ReconcileEvidence::from_str("operator validation check").ok()?;
            let j3 = JobId::const_new::<3>();
            let opts = ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(j3),
                evidence: ev,
                format: OutputFormat::Json,
            };
            let p = SessionPersistence::open(state_dir.as_str()).ok()?;
            let (store, _ctx_log, ctxs) = p.open_session_logs::<String>().ok()?;
            let snapshot = store.load_snapshot().ok()?;
            drop(store);

            let missing_digest =
                symbiote_kernel::ArtifactDigest::from_bytes(b"missing-rec-art").ok()?;
            crate::provenance::record_reconcile_rationale_provenance(
                &tmp.path,
                j3,
                None,
                &missing_digest,
            )
            .ok()?;
            let res =
                validate_reconcile_snapshot(&opts, &tmp.path, &snapshot, &ctxs, EventCapacity::MAX);
            assert!(
                matches!(
                    res,
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("cannot reconcile with an unavailable reconciliation rationale artifact")
                ),
                "{res:?}"
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_refuses_damaged_job_artifacts_readonly_before_locking_and_without_writing() {
        let checked = (|| -> Option<()> {
            let tmp = TempReconcileDir::new("damaged-artifacts-refuse").ok()?;
            let state_dir = tmp.state_dir()?;
            seed_two_in_doubt_jobs(&state_dir)?;
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let ev = ReconcileEvidence::from_str("operator confirmed worker exited").ok()?;

            // First reconcile j2 cleanly so a persisted reconciliation rationale artifact exists.
            let first = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(j2),
                evidence: ev.clone(),
                format: OutputFormat::Json,
            })
            .ok()?;
            assert_eq!(first.reconciled_jobs.len(), 1);
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.disposition,
                StatusDisposition::InDoubt
            );

            // Tamper with the persisted reconciliation rationale artifact on disk.
            let artifacts_dir = tmp.path.join("artifacts");
            let mut tampered_any = false;
            for entry in fs::read_dir(&artifacts_dir).ok()? {
                let path = entry.ok()?.path();
                if path.is_file() {
                    fs::write(&path, b"corrupted-rationale-bytes").ok()?;
                    tampered_any = true;
                }
            }
            assert!(tampered_any);
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.disposition,
                StatusDisposition::Corrupt
            );

            let before = snapshot_dir(&tmp.path)?;
            let res = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target: ReconcileTarget::Job(j3),
                evidence: ev.clone(),
                format: OutputFormat::Json,
            });
            assert!(
                matches!(
                    res,
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("cannot reconcile with an unavailable reconciliation rationale artifact")
                ),
                "{res:?}"
            );
            assert_eq!(snapshot_dir(&tmp.path)?, before);

            // Even while contexts.jsonl is exclusively locked, read-only pre-validation refuses
            // the corrupt artifact before attempting to acquire writer locks (never LockHeld).
            let ctx_lock = fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(tmp.path.join("contexts.jsonl"))
                .ok()?;
            ctx_lock.try_lock().ok()?;
            let locked_res = reconcile_session_jobs(&ReconcileOptions {
                state_dir,
                target: ReconcileTarget::Job(j3),
                evidence: ev,
                format: OutputFormat::Json,
            });
            drop(ctx_lock.unlock());
            drop(ctx_lock);
            assert!(
                matches!(
                    locked_res,
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("cannot reconcile with an unavailable reconciliation rationale artifact")
                ),
                "{locked_res:?}"
            );
            assert_eq!(snapshot_dir(&tmp.path)?, before);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
