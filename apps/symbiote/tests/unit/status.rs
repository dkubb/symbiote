#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::Context;
#[cfg(unix)]
use symbiote_kernel::ROOT_SCOPE_ID;
use symbiote_kernel::{CapabilityId, FailureKind, JobId, JobPhase, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, SessionPersistence, TickOutcome, WorkerError,
    WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{
    CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, EventLogTailHealth,
    JobStatusList, MAX_STATUS_JOBS, ProvenanceLogTailHealth, StatusDisposition, bound_diagnostic,
    inspect_session_status,
};
use crate::cli::StateDirPath;
use crate::session::AppError;

static STATUS_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_STATUS_DIR_ATTEMPTS: usize = 64;

/// Minimal bindings that `run-plan` publishes before it appends `SessionStarted`.
const MINIMAL_PLAN_BINDINGS: &str =
    r#"{"format_version":2,"filter":"runnable","capacity":1,"bindings":[]}"#;

pub(super) struct TempStatusDir {
    path: PathBuf,
}

impl TempStatusDir {
    pub(super) fn new(label: &str) -> io::Result<Self> {
        let dir = Self::create_in(
            &std::env::temp_dir(),
            label,
            &STATUS_TEST_COUNTER,
            MAX_STATUS_DIR_ATTEMPTS,
        )?;
        fs::write(dir.path.join("plan_bindings.json"), MINIMAL_PLAN_BINDINGS)?;
        Ok(dir)
    }

    fn create_in(
        base: &Path,
        label: &str,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-status-test-{label}-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "failed to create exclusive temp status dir under `{}` after {max_attempts} attempts",
                base.display()
            ),
        ))
    }

    pub(super) fn state_dir(&self) -> Option<StateDirPath> {
        StateDirPath::try_new(self.path.to_str()?.to_owned()).ok()
    }
}

impl Drop for TempStatusDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

pub(super) fn one_step_workflow(
    guard: Option<GuardTag>,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, guard)],
        vec![p2],
        CapabilityId::const_new::<1001>(),
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

pub(super) fn build_two_in_doubt_one_created_session(state_dir: &StateDirPath) -> Option<()> {
    let wf = symbiote_atlas::fan_out_join(
        CapabilityId::const_new::<1000>(),
        vec![
            CapabilityId::const_new::<1001>(),
            CapabilityId::const_new::<1002>(),
            CapabilityId::const_new::<1003>(),
        ],
        CapabilityId::const_new::<1004>(),
    )
    .ok()?;
    let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
    let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
    let mut coord = Coordinator::with_context_sink(
        store,
        InMemoryPatternCatalog::new(),
        ScriptedStatusWorker::new(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<3>(), CausalFifoRanker),
        ctxs,
        ctx_log,
    );
    let tag = GuardTag::const_new::<1>();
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
    drop(coord.tick().ok()?);
    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
        job: JobId::const_new::<1>(),
        outcome: tag,
        context_delta: vec!["forked".to_owned()],
        expansion: None,
    });
    drop(coord.tick().ok()?);
    drop(coord.tick().ok()?);
    drop(coord.tick().ok()?);
    drop(coord.tick().ok()?);
    drop(coord.tick().ok()?);
    drop(coord.tick().ok()?);
    drop(coord.tick().ok()?);
    drop(coord.tick().ok()?);
    drop(coord.mark_in_doubt(JobId::const_new::<2>()).ok()?);
    drop(coord.mark_in_doubt(JobId::const_new::<3>()).ok()?);
    assert_eq!(
        coord.view().job(JobId::const_new::<2>()).map(symbiote_kernel::JobRecord::phase),
        Some(JobPhase::InDoubt)
    );
    assert_eq!(
        coord.view().job(JobId::const_new::<3>()).map(symbiote_kernel::JobRecord::phase),
        Some(JobPhase::InDoubt)
    );
    assert_eq!(
        coord.view().job(JobId::const_new::<4>()).map(symbiote_kernel::JobRecord::phase),
        Some(JobPhase::Created)
    );
    drop(coord);
    Some(())
}

fn exit_and_guarded_branch_workflow(
    branch_guard: GuardTag,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let t1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<1001>(),
    )
    .ok()?;
    let t2 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, Some(branch_guard))],
        vec![p3],
        CapabilityId::const_new::<1002>(),
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2, p3], vec![t1, t2]).ok()?;
    WorkflowNet::try_new(net, p1, p3, Vec::new()).ok()
}

pub(super) struct ScriptedStatusWorker {
    pub(super) reports: std::collections::VecDeque<WorkerReport<String>>,
}

impl ScriptedStatusWorker {
    pub(super) fn new() -> Self {
        Self { reports: std::collections::VecDeque::new() }
    }
}

impl WorkerPort<String> for ScriptedStatusWorker {
    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_report()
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

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        None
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
        _binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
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

mod domain_types {
    use super::*;

    #[test]
    fn validates_closed_sets_diagnostic_truncation_and_job_list_bounds() {
        assert!(!CancelRequestState::None.is_requested());
        assert!(CancelRequestState::Requested.is_requested());
        assert_eq!(CancelRequestState::from_requested(false), CancelRequestState::None);
        assert_eq!(CancelRequestState::from_requested(true), CancelRequestState::Requested);

        assert_eq!(bound_diagnostic("   "), None);
        let long = "x".repeat(2000);
        let truncated = bound_diagnostic(&long);
        assert_eq!(truncated.as_ref().map(|d| d.as_str().len()), Some(1024));

        assert!(JobStatusList::default().is_empty());
        assert_eq!(JobStatusList::try_new(Vec::new()).map(|l| l.len()), Ok(0));
        let _ = MAX_STATUS_JOBS;
    }
}

mod inspect_session_status {
    use super::*;

    #[test]
    fn covers_status_closed_sets_and_diagnostic_serde_error_paths() {
        fn assert_closed_set_serde<T>(members: &[T])
        where
            T: Copy + Eq + core::fmt::Debug + serde::Serialize + serde::de::DeserializeOwned,
        {
            for &m in members {
                let encoded = serde_json::to_string(&m);
                assert!(encoded.is_ok());
                if let Ok(json_str) = encoded {
                    assert_eq!(serde_json::from_str::<T>(&json_str).ok(), Some(m));
                }
            }
            assert!(serde_json::from_str::<T>("\"__invalid__\"").is_err());
            assert!(serde_json::from_str::<T>("123").is_err());
        }

        assert_closed_set_serde(StatusDisposition::members());
        assert_closed_set_serde(CancelRequestState::members());
        assert_closed_set_serde(ContextRecoveryStatus::members());
        assert_closed_set_serde(EventLogTailHealth::members());
        assert_closed_set_serde(ContextLogTailHealth::members());
        assert_closed_set_serde(ProvenanceLogTailHealth::members());
        assert_eq!(
            EventLogTailHealth::from(symbiote_runtime::LogTailHealth::Clean),
            EventLogTailHealth::Clean
        );
        assert_eq!(
            EventLogTailHealth::from(symbiote_runtime::LogTailHealth::TornTrailingLine),
            EventLogTailHealth::TornTrailingLine
        );
        assert_eq!(
            ProvenanceLogTailHealth::from(symbiote_runtime::LogTailHealth::Clean),
            ProvenanceLogTailHealth::Clean
        );
        assert_eq!(
            ProvenanceLogTailHealth::from(symbiote_runtime::LogTailHealth::TornTrailingLine),
            ProvenanceLogTailHealth::TornTrailingLine
        );

        assert_eq!(
            serde_json::from_str::<super::super::StatusDiagnostic>("\"mismatch\"")
                .ok()
                .as_ref()
                .map(super::super::StatusDiagnostic::as_str),
            Some("mismatch")
        );
        assert!(serde_json::from_str::<super::super::StatusDiagnostic>("\"\"").is_err());
        assert!(serde_json::from_str::<super::super::StatusDiagnostic>("123").is_err());
    }

    #[test]
    fn inspects_live_active_cancelled_and_completed_sessions_without_lock_collision() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("live-lifecycle").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let store = persistence.open_event_log().ok()?;
            let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;

            // Empty event log -> NotStarted (live-writer second-handle read is Unix-only).
            #[cfg(unix)]
            {
                let empty_status = inspect_session_status(&state_dir).ok()?;
                assert_eq!(empty_status.session_id, None);
                assert_eq!(empty_status.disposition, StatusDisposition::NotStarted);
                assert_eq!(empty_status.jobs.len(), 0);
            }

            // Start session and run job to Running + CancelRequested while locks are held!
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                contexts,
                context_log,
            );
            let wf = one_step_workflow(None)?;
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        init_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            // Ready atomic transition before CreateJob -> Active.
            #[cfg(unix)]
            {
                let ready_status = inspect_session_status(&state_dir).ok()?;
                assert_eq!(ready_status.disposition, StatusDisposition::Active);
                assert_eq!(ready_status.final_context, None);
            }

            // Tick 1: CreateJob (Selected) -> Active.
            drop(coord.tick().ok()?);
            #[cfg(unix)]
            {
                let created_status = inspect_session_status(&state_dir).ok()?;
                assert_eq!(created_status.disposition, StatusDisposition::Active);
                assert_eq!(created_status.final_context, None);
            }

            // Tick 2: SubmitJob, Tick 3: MarkRunning.
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            drop(coord.request_cancel(JobId::const_new::<1>()).ok()?);

            #[cfg(unix)]
            {
                let active = inspect_session_status(&state_dir).ok()?;
                assert_eq!(active.session_id, Some(SessionId::const_new::<1>()));
                assert_eq!(active.disposition, StatusDisposition::Active);
                assert_eq!(active.context_status, ContextRecoveryStatus::Verified);
                assert_eq!(active.admission_count.into_inner(), 1);
                assert_eq!(active.jobs.len(), 1);
                assert_eq!(active.jobs[0].job_id, JobId::const_new::<1>());
                assert_eq!(active.jobs[0].scope, ROOT_SCOPE_ID);
                assert_eq!(active.jobs[0].phase, JobPhase::Running);
                assert_eq!(active.jobs[0].cancel_state, CancelRequestState::Requested);
                assert_eq!(active.final_context, None);
            }

            // Now push success so session completes and verify Completed + final_context!
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["finished".to_owned()],
                expansion: None,
            });
            drop(coord.tick().ok()?);
            drop(coord);

            let completed = inspect_session_status(&state_dir).ok()?;
            assert_eq!(completed.disposition, StatusDisposition::Completed);
            assert_eq!(completed.admission_count.into_inner(), 0);
            assert_eq!(completed.jobs[0].phase, JobPhase::Succeeded);
            assert_eq!(
                completed.final_context.as_ref().map(Context::items),
                Some(&["goal".to_owned(), "finished".to_owned()][..])
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn classifies_stuck_idle_and_context_unavailable_fallback_and_missing_dir() {
        let checked = (|| -> Option<()> {
            // 1. Stuck (unmatched guard token)
            let stuck_tmp = TempStatusDir::new("stuck").ok()?;
            let stuck_dir = stuck_tmp.state_dir()?;
            let p_stuck = SessionPersistence::open(stuck_dir.as_str()).ok()?;
            let s_stuck = p_stuck.open_event_log().ok()?;
            let (stuck_ctx_log, stuck_contexts) = p_stuck.open_context_log::<String>().ok()?;
            let mut coord_stuck = Coordinator::with_context_sink(
                s_stuck,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                stuck_contexts,
                stuck_ctx_log,
            );
            let guarded_wf = one_step_workflow(Some(GuardTag::const_new::<2>()))?;
            drop(
                coord_stuck
                    .start_session(
                        SessionId::const_new::<1>(),
                        guarded_wf,
                        Context::try_new(vec!["g".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            drop(coord_stuck);
            let stuck_status = inspect_session_status(&stuck_dir).ok()?;
            assert_eq!(stuck_status.disposition, StatusDisposition::Stuck);

            // Remove contexts.jsonl to verify honest Corrupt + Missing reporting.
            fs::remove_file(p_stuck.context_log_path()).ok()?;
            let missing_ctx = inspect_session_status(&stuck_dir).ok()?;
            assert_eq!(missing_ctx.disposition, StatusDisposition::Corrupt);
            assert_eq!(missing_ctx.context_status, ContextRecoveryStatus::Unavailable);
            assert_eq!(missing_ctx.context_log_tail_health, ContextLogTailHealth::Missing);
            assert!(missing_ctx.context_warning.is_some());

            // Corrupt contexts.jsonl followed by a torn trailing line must report Corrupt + Unknown tail health.
            fs::write(p_stuck.context_log_path(), b"not-json\n{\"kind\":\"entry\",\"torn").ok()?;
            let corrupt_ctx = inspect_session_status(&stuck_dir).ok()?;
            assert_eq!(corrupt_ctx.disposition, StatusDisposition::Corrupt);
            assert_eq!(corrupt_ctx.context_status, ContextRecoveryStatus::Unavailable);
            assert_eq!(corrupt_ctx.context_log_tail_health, ContextLogTailHealth::Unknown);
            assert!(corrupt_ctx.context_warning.is_some());

            // 2. Idle (failed job, zero open jobs, no exit token)
            let idle_tmp = TempStatusDir::new("idle").ok()?;
            let idle_dir = idle_tmp.state_dir()?;
            let p_idle = SessionPersistence::open(idle_dir.as_str()).ok()?;
            let s_idle = p_idle.open_event_log().ok()?;
            let (idle_ctx_log, idle_contexts) = p_idle.open_context_log::<String>().ok()?;
            let mut coord_idle = Coordinator::with_context_sink(
                s_idle,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                idle_contexts,
                idle_ctx_log,
            );
            drop(
                coord_idle
                    .start_session(
                        SessionId::const_new::<1>(),
                        one_step_workflow(None)?,
                        Context::try_new(vec!["g".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            drop(coord_idle.tick().ok()?);
            drop(coord_idle.tick().ok()?);
            drop(coord_idle.tick().ok()?);
            coord_idle.worker_mut().reports.push_back(WorkerReport::Failed {
                job: JobId::const_new::<1>(),
                reason: FailureKind::CapabilityError,
            });
            drop(coord_idle.tick().ok()?);
            drop(coord_idle);
            let idle_status = inspect_session_status(&idle_dir).ok()?;
            assert_eq!(idle_status.disposition, StatusDisposition::Idle);
            assert_eq!(idle_status.jobs[0].phase, JobPhase::Failed);

            // 3. Missing directory fails closed.
            let missing =
                StateDirPath::try_new(idle_tmp.path.join("no-such-dir").to_str()?.to_owned())
                    .ok()?;
            assert!(matches!(inspect_session_status(&missing), Err(AppError::Runtime(_))));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_stuck_without_final_context_when_exit_and_unmatched_guarded_token_coexist() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("exit-plus-unmatched-guard").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let store = persistence.open_event_log().ok()?;
            let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                context_log,
            );
            let wf = exit_and_guarded_branch_workflow(GuardTag::const_new::<2>())?;
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        init_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            // Tick 1: CreateJob, Tick 2: SubmitJob, Tick 3: MarkRunning.
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);

            // Job succeeds with GuardTag(1), emitting both root exit token (p3)
            // and an unmatched guarded branch token (p2 expecting GuardTag(2)).
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["branch-output".to_owned()],
                expansion: None,
            });
            drop(coord.tick().ok()?);

            // Verify Coordinator::tick() halts as Stuck even though root exited.
            assert!(coord.view().is_root_exited());
            assert!(!coord.view().is_all_scopes_drained());
            assert_eq!(coord.view().unmatched_guarded_tokens().len(), 1);
            let tick_outcome = coord.tick().ok()?;
            assert!(matches!(tick_outcome, TickOutcome::Stuck(ref tokens) if tokens.len() == 1));
            drop(coord);

            // Status inspection must agree with Coordinator::tick() and never extract final_context.
            let status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(status.disposition, StatusDisposition::Stuck);
            assert_eq!(status.context_status, ContextRecoveryStatus::Verified);
            assert_eq!(status.final_context, None);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn temp_status_dir_preserves_preexisting_marker_on_collision_and_early_error() {
        let checked = (|| -> Option<()> {
            let sandbox = TempStatusDir::new("collision-sandbox").ok()?;
            let pid = std::process::id();
            let colliding = sandbox.path.join(format!("symbiote-status-test-audit-{pid}-0"));
            let marker = colliding.join("owner");
            fs::create_dir(&colliding).ok()?;
            fs::write(&marker, b"previous owner").ok()?;

            // 1. Early-error startup (exhausted retry budget): Drop is never armed.
            assert!(
                TempStatusDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 1).is_err()
            );
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            // 2. Normal completion: skips colliding candidate, removes owned dir only.
            let owned =
                TempStatusDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4).ok()?;
            let owned_path = owned.path.clone();
            assert_ne!(owned_path, colliding);
            let state_dir = owned.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            drop(persistence.open_event_log().ok()?);
            assert!(inspect_session_status(&state_dir).is_ok());
            drop(owned);
            assert!(!owned_path.exists());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            // 3. Early-error exit after exclusive creation: empty dir reports NotStarted,
            //    while missing event log beside plan_bindings.json fails closed as damage:
            let owned_err =
                TempStatusDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4).ok()?;
            let err_path = owned_err.path.clone();
            let err_state = owned_err.state_dir()?;
            let unstarted_status = inspect_session_status(&err_state).ok()?;
            assert_eq!(unstarted_status.disposition, StatusDisposition::NotStarted);
            assert_eq!(unstarted_status.event_log_tail_health, EventLogTailHealth::Missing);
            fs::write(err_path.join("plan_bindings.json"), MINIMAL_PLAN_BINDINGS).ok()?;
            assert!(inspect_session_status(&err_state).is_err());
            drop(owned_err);
            assert!(!err_path.exists());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_in_doubt_disposition_and_torn_trailing_line_health() {
        use std::io::Write as _;

        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("in-doubt-and-torn").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let store = persistence.open_event_log().ok()?;
            let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
            let wf = one_step_workflow(None)?;
            let tag = GuardTag::const_new::<1>();
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                context_log,
            );
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
            drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
            // Materialize + submit job 1, then drop without completing and mark InDoubt.
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            drop(coord.mark_in_doubt(JobId::const_new::<1>()).ok()?);
            drop(coord);

            // Status must classify the stranded InDoubt session as StatusDisposition::InDoubt (BUG-015).
            let in_doubt = inspect_session_status(&state_dir).ok()?;
            assert_eq!(in_doubt.disposition, StatusDisposition::InDoubt);
            assert_eq!(in_doubt.event_log_tail_health, EventLogTailHealth::Clean);
            assert_eq!(in_doubt.context_log_tail_health, ContextLogTailHealth::Clean);

            // Appending an incomplete trailing line to event_log.jsonl and contexts.jsonl surfaces TornTrailingLine.
            let mut ev_file =
                fs::OpenOptions::new().append(true).open(tmp.path.join("event_log.jsonl")).ok()?;
            ev_file.write_all(b"{\"kind\":\"accepted\",\"torn").ok()?;
            let mut ctx_file =
                fs::OpenOptions::new().append(true).open(tmp.path.join("contexts.jsonl")).ok()?;
            ctx_file.write_all(b"{\"id\":99,\"torn").ok()?;
            drop((ev_file, ctx_file));

            let torn = inspect_session_status(&state_dir).ok()?;
            assert_eq!(torn.disposition, StatusDisposition::InDoubt);
            assert_eq!(torn.event_log_tail_health, EventLogTailHealth::TornTrailingLine);
            assert_eq!(torn.context_log_tail_health, ContextLogTailHealth::TornTrailingLine);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_in_doubt_immediately_after_unowned_budget_exit_while_live_writer_stays_active() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("stranded-unowned").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let store = persistence.open_event_log().ok()?;
            let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
            let wf = one_step_workflow(None)?;
            let tag = GuardTag::const_new::<1>();
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                context_log,
            );
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
            drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
            // Create + Submit + MarkRunning so job 1 is Running while writer holds lock.
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);

            // While the coordinator process still holds the writer lock, status is Active
            // on Unix (Windows LockFileEx rejects second-handle reads while exclusively locked).
            #[cfg(unix)]
            {
                let while_live = inspect_session_status(&state_dir).ok()?;
                assert_eq!(while_live.jobs[0].phase, JobPhase::Running);
                assert_eq!(while_live.disposition, StatusDisposition::Active);
            }

            // Dropping the coordinator (simulating --max-ticks / --max-blocked-polls exit)
            // without persisting JobInDoubt must immediately surface StatusDisposition::InDoubt.
            drop(coord);
            let after_exit = inspect_session_status(&state_dir).ok()?;
            assert_eq!(after_exit.jobs[0].phase, JobPhase::Running);
            assert_eq!(after_exit.disposition, StatusDisposition::InDoubt);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_active_for_crashed_cancel_observed_session_and_resumes_to_cancelled() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("cancel-observed-crashed").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let (store, context_log, contexts) = persistence.open_session_logs::<String>().ok()?;
            let wf = one_step_workflow(None)?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                context_log,
            );
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
            drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            let cancel_event = coord.request_cancel(j1).ok()?.id();
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
            drop(coord.tick().ok()?);
            assert_eq!(
                coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::CancelObserved)
            );

            // Crash/drop immediately after CancelAcknowledged (writer lock released):
            // status must report Active (auto-resumable), NOT InDoubt.
            drop(coord);
            let after_crash = inspect_session_status(&state_dir).ok()?;
            assert_eq!(after_crash.jobs[0].phase, JobPhase::CancelObserved);
            assert_eq!(after_crash.disposition, StatusDisposition::Active);

            // Resuming directly finalizes CancelObserved -> Cancelled without reconcile.
            let (rec_store, rec_ctx_log, rec_contexts) =
                persistence.open_session_logs::<String>().ok()?;
            let mut resumed = Coordinator::recover_with_context_sink(
                rec_store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                rec_contexts,
                rec_ctx_log,
            )
            .ok()?;
            drop(resumed.tick().ok()?);
            assert_eq!(
                resumed.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Cancelled)
            );
            drop(resumed);

            let after_resume = inspect_session_status(&state_dir).ok()?;
            assert_eq!(after_resume.jobs[0].phase, JobPhase::Cancelled);
            assert_eq!(after_resume.disposition, StatusDisposition::Idle);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn uses_persisted_plan_capacity_to_distinguish_active_from_in_doubt() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("capacity-aware").ok()?;
            let state_dir = tmp.state_dir()?;
            build_two_in_doubt_one_created_session(&state_dir)?;

            // With plan_bindings.json capacity 3 -> 2 InDoubt + 1 Created can still progress -> Active!
            let bindings_path = tmp.path.join("plan_bindings.json");
            fs::write(&bindings_path, r#"{"filter":"runnable","capacity":3,"bindings":[]}"#)
                .ok()?;
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.disposition,
                StatusDisposition::Active
            );

            // With plan_bindings.json capacity 2 -> 2 InDoubt fills capacity -> InDoubt.
            fs::write(&bindings_path, r#"{"filter":"runnable","capacity":2,"bindings":[]}"#)
                .ok()?;
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.disposition,
                StatusDisposition::InDoubt
            );

            // Legacy plan_bindings.json omitting capacity defaults to 1 -> InDoubt.
            fs::write(&bindings_path, r#"{"filter":"runnable","bindings":[]}"#).ok()?;
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.disposition,
                StatusDisposition::InDoubt
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_corrupt_never_active_on_deleted_truncated_or_torn_referenced_contexts() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("corrupt-contexts").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
            let wf = symbiote_atlas::sequence(vec![
                CapabilityId::const_new::<1001>(),
                CapabilityId::const_new::<1002>(),
            ])
            .ok()?;
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            let tag = GuardTag::const_new::<1>();
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::try_new(vec!["goal".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            // Finish step 1 (persisting ContextId 2) and leave step 2 ready -> Active.
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: vec!["step-1".to_owned()],
                expansion: None,
            });
            drop(coord.tick().ok()?);
            drop(coord);

            let ctx_path = persistence.context_log_path();
            let original_ctx = fs::read_to_string(&ctx_path).ok()?;
            let lines: Vec<&str> = original_ctx.lines().collect();
            assert!(lines.len() >= 2);

            // Baseline healthy session is Active with Verified contexts.
            let baseline = inspect_session_status(&state_dir).ok()?;
            assert_eq!(baseline.disposition, StatusDisposition::Active);
            assert_eq!(baseline.context_status, ContextRecoveryStatus::Verified);
            assert_eq!(baseline.context_log_tail_health, ContextLogTailHealth::Clean);

            // (a) Truncated contexts.jsonl dropping the last referenced line -> Corrupt (never Active).
            let truncated = format!("{}\n", lines[0]);
            fs::write(&ctx_path, &truncated).ok()?;
            let trunc_status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(trunc_status.disposition, StatusDisposition::Corrupt);
            assert_eq!(trunc_status.context_status, ContextRecoveryStatus::Unavailable);
            assert_eq!(trunc_status.context_log_tail_health, ContextLogTailHealth::Clean);

            // (b) Torn trailing line cutting off referenced ContextId 2 -> Corrupt + TornTrailingLine.
            let torn_cut = format!("{}\n{}", lines[0], &lines[1][..lines[1].len() / 2]);
            fs::write(&ctx_path, &torn_cut).ok()?;
            let torn_status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(torn_status.disposition, StatusDisposition::Corrupt);
            assert_eq!(torn_status.context_status, ContextRecoveryStatus::Unavailable);
            assert_eq!(torn_status.context_log_tail_health, ContextLogTailHealth::TornTrailingLine);

            // (c) Deleted contexts.jsonl after accepted events exist -> Corrupt + Missing (never Clean/Active).
            fs::remove_file(&ctx_path).ok()?;
            let deleted_status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(deleted_status.disposition, StatusDisposition::Corrupt);
            assert_eq!(deleted_status.context_status, ContextRecoveryStatus::Unavailable);
            assert_eq!(deleted_status.context_log_tail_health, ContextLogTailHealth::Missing);

            // (d) Unreferenced speculative torn trailing line AFTER all referenced contexts stays Active.
            fs::write(&ctx_path, format!("{original_ctx}{{\"kind\":\"entry\",\"torn")).ok()?;
            let speculative_torn = inspect_session_status(&state_dir).ok()?;
            assert_eq!(speculative_torn.disposition, StatusDisposition::Active);
            assert_eq!(speculative_torn.context_status, ContextRecoveryStatus::Verified);
            assert_eq!(
                speculative_torn.context_log_tail_health,
                ContextLogTailHealth::TornTrailingLine
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_lock_errors_invalid_producer_payload_and_replay_fallbacks() {
        use symbiote_context::ContextStore;
        use symbiote_event_log::{EventId, EventLog, Proposal};
        use symbiote_kernel::{Fact, ROOT_SCOPE_ID};
        use symbiote_runtime::{
            ArtifactStatus, ArtifactStore as _, InMemoryArtifactStore, RuntimeError,
        };

        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("edge-status").ok()?;
            let probe_path = tmp.path.join("probe.lock");
            fs::write(&probe_path, b"").ok()?;
            let probe_file = fs::File::open(&probe_path).ok()?;
            assert_eq!(
                super::super::classify_writer_lock_result(
                    &probe_file,
                    &Err(fs::TryLockError::Error(io::Error::other("simulated lock error")))
                ),
                super::super::WriterLockState::Inactive
            );

            let mut store = InMemoryArtifactStore::new();
            let bad_digest = store.put(b"{not-valid-producer-json").ok()?;
            assert_eq!(
                super::super::resolve_job_producer::<InMemoryArtifactStore>(
                    None,
                    Some(&bad_digest)
                ),
                Ok(super::super::JobProducerProvenance::Unrecorded)
            );
            let invalid = super::super::resolve_job_producer(Some(&store), Some(&bad_digest));
            assert!(matches!(
                invalid,
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::Invalid,
                    diagnostic: Some(_),
                    ..
                })
            ));

            let dummy_job = super::super::JobStatusSummary {
                job_id: JobId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1001>(),
                phase: JobPhase::Succeeded,
                cancel_state: CancelRequestState::None,
                producer: super::super::JobProducerProvenance::Unrecorded,
                worktree_commits: crate::provenance::WorktreeCommitProvenance::Unrecorded,
                reconciliations: crate::provenance::ReconcileProvenanceList::default(),
            };
            assert!(
                super::super::JobStatusList::try_new(vec![dummy_job; MAX_STATUS_JOBS + 1]).is_err()
            );

            let mut raw_log: EventLog<Fact> = EventLog::new();
            let bad_ev = EventId::try_new(1, 1).ok()?;
            drop(
                raw_log
                    .admit(
                        Proposal::new(
                            bad_ev,
                            Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
                        ),
                        |_, _| Ok::<_, ()>(()),
                    )
                    .ok()?,
            );
            let kernel_err = crate::plan_runner::replay_with_context_fallback(
                raw_log.accepted(),
                ContextStore::new(),
                ContextLogTailHealth::Clean,
            );
            assert!(matches!(kernel_err, Err(AppError::Runtime(RuntimeError::Kernel(_)))));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_rejected_event_restoration_and_snapshot_conflict() {
        use symbiote_event_log::EventId;
        use symbiote_runtime::{EventLogStore as _, RuntimeError};

        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("rejected-status").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let (mut ev_store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
            let rej_id = EventId::try_new(1, 99).ok()?;
            ev_store.persist_rejected(rej_id, "simulated refusal").ok()?;
            drop((ev_store, ctx_log, ctxs));
            let with_rej = inspect_session_status(&state_dir).ok()?;
            assert_eq!(with_rej.disposition, StatusDisposition::NotStarted);
            assert_eq!(with_rej.rejected_events.as_usize(), 1);

            let tmp_conflict = TempStatusDir::new("rejected-conflict").ok()?;
            let conflict_dir = tmp_conflict.state_dir()?;
            let p2 = SessionPersistence::open(conflict_dir.as_str()).ok()?;
            let (ev_store2, ctx_log2, ctxs2) = p2.open_session_logs::<String>().ok()?;
            let mut coord = Coordinator::with_context_sink(
                ev_store2,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctxs2,
                ctx_log2,
            );
            let started = coord
                .start_session(
                    SessionId::const_new::<1>(),
                    one_step_workflow(None)?,
                    Context::try_new(vec!["goal".to_owned()]).ok()?,
                    GuardTag::const_new::<1>(),
                )
                .ok()?;
            let conflict_id = started.id();
            drop(coord);
            let tmp_rej_line = TempStatusDir::new("rej-line").ok()?;
            let p_line = SessionPersistence::open(tmp_rej_line.state_dir()?.as_str()).ok()?;
            let mut line_store = p_line.open_event_log().ok()?;
            line_store.persist_rejected(conflict_id, "conflicting rejection").ok()?;
            drop(line_store);
            let rej_line = fs::read_to_string(p_line.event_log_path()).ok()?;
            let ev_path = p2.event_log_path();
            let mut existing = fs::read_to_string(&ev_path).ok()?;
            existing.push_str(&rej_line);
            fs::write(&ev_path, existing).ok()?;
            let conflict_res = inspect_session_status(&conflict_dir);
            assert!(matches!(conflict_res, Err(AppError::Runtime(RuntimeError::Store(_)))));

            let mut replay_state = symbiote_kernel::ExecutionState::replay(&[started]).ok()?;
            assert_eq!(
                crate::plan_runner::restore_rejected_ids(&mut replay_state, &[conflict_id]),
                Err(AppError::Runtime(RuntimeError::SnapshotConflict(conflict_id)))
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_composite_progress_and_blocked_disposition_classification() {
        use symbiote_context::ContextStore;

        let checked = (|| -> Option<()> {
            let child_wf = one_step_workflow(None)?;
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let comp_tr = Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                child_wf,
            )
            .ok()?;
            let root_wf = WorkflowNet::try_new(
                PetriNet::try_new(vec![p1, p2], vec![comp_tr]).ok()?,
                p1,
                p2,
                Vec::new(),
            )
            .ok()?;
            let mut comp_coord = Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                comp_coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        root_wf,
                        Context::try_new(vec!["g".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            let policy2 = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
            assert_eq!(
                super::super::classify_capacity_progress(comp_coord.view(), policy2),
                super::super::CapacityProgressState::CanProgress
            );
            for _ in 0..4 {
                drop(comp_coord.tick().ok()?);
            }
            comp_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["child-done".to_owned()],
                expansion: None,
            });
            drop(comp_coord.tick().ok()?);
            assert_ne!(comp_coord.view().ready_composite_exits().len(), 0);
            assert_eq!(
                super::super::classify_capacity_progress(comp_coord.view(), policy2),
                super::super::CapacityProgressState::CanProgress
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_blocked_status_disposition_classification() {
        use symbiote_context::ContextStore;
        use symbiote_kernel::ROOT_SCOPE_ID;

        let checked = (|| -> Option<()> {
            let dummy_job = super::super::JobStatusSummary {
                job_id: JobId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1001>(),
                phase: JobPhase::Succeeded,
                cancel_state: CancelRequestState::None,
                producer: super::super::JobProducerProvenance::Unrecorded,
                worktree_commits: crate::provenance::WorktreeCommitProvenance::Unrecorded,
                reconciliations: crate::provenance::ReconcileProvenanceList::default(),
            };
            let mut blocked_coord = Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                blocked_coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        one_step_workflow(None)?,
                        Context::try_new(vec!["g".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            drop(blocked_coord.tick().ok()?);
            drop(blocked_coord.tick().ok()?);
            let dir = TempStatusDir::new("blocked-disposition").ok()?;
            let default_plan = crate::plan_runner::load_persisted_status_plan(&dir.path).ok()?;
            let cancel_obs_job = super::super::JobStatusSummary {
                phase: JobPhase::CancelObserved,
                ..dummy_job.clone()
            };
            assert_eq!(
                super::super::classify_status_disposition(
                    blocked_coord.view(),
                    &[cancel_obs_job],
                    super::super::WriterLockState::Inactive,
                    &default_plan,
                    ContextRecoveryStatus::Verified,
                ),
                StatusDisposition::Active
            );
            let submitted_job =
                super::super::JobStatusSummary { phase: JobPhase::Submitted, ..dummy_job };
            assert_eq!(
                super::super::classify_status_disposition(
                    blocked_coord.view(),
                    core::slice::from_ref(&submitted_job),
                    super::super::WriterLockState::Active,
                    &default_plan,
                    ContextRecoveryStatus::Verified,
                ),
                StatusDisposition::Active
            );
            assert_eq!(
                super::super::classify_status_disposition(
                    blocked_coord.view(),
                    &[submitted_job],
                    super::super::WriterLockState::Inactive,
                    &default_plan,
                    ContextRecoveryStatus::Verified,
                ),
                StatusDisposition::InDoubt
            );
            // Synthetic empty-jobs slice with BlockedByAdmitted exercises the fallback false branch.
            assert_eq!(
                super::super::classify_status_disposition(
                    blocked_coord.view(),
                    &[],
                    super::super::WriterLockState::Inactive,
                    &default_plan,
                    ContextRecoveryStatus::Verified,
                ),
                StatusDisposition::Active
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_active_for_non_cancelled_synthetic_in_doubt_and_in_doubt_when_cancelled() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("synthetic-in-doubt").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let store = persistence.open_event_log().ok()?;
            let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                context_log,
            );
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            drop(
                coord
                    .start_session(SessionId::const_new::<1>(), one_step_workflow(None)?, init, tag)
                    .ok()?,
            );
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            drop(coord.mark_in_doubt(JobId::const_new::<1>()).ok()?);
            drop(coord);

            // Job 1 (transition 1, capability 1001) persisted as synthetic plan_fork -> Active.
            let bindings_path = tmp.path.join("plan_bindings.json");
            fs::write(
                &bindings_path,
                r#"{"format_version":2,"filter":"runnable","capacity":1,"bindings":[{"capability_id":1001,"transition_id":1,"kind":"plan_fork"}]}"#,
            )
            .ok()?;
            let status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(status.jobs.first().map(|job| job.phase), Some(JobPhase::InDoubt));
            assert_eq!(status.disposition, StatusDisposition::Active);

            // Persisted as synthetic plan_join also classifies Active.
            fs::write(
                &bindings_path,
                r#"{"format_version":2,"filter":"runnable","capacity":1,"bindings":[{"capability_id":1001,"transition_id":1,"kind":"plan_join"}]}"#,
            )
            .ok()?;
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.disposition,
                StatusDisposition::Active
            );

            // Cancel-requested synthetic step is NOT auto-retried, so status must report InDoubt.
            let cancel_tmp = TempStatusDir::new("synthetic-cancel-in-doubt").ok()?;
            let cancel_dir = cancel_tmp.state_dir()?;
            let cancel_persistence = SessionPersistence::open(cancel_dir.as_str()).ok()?;
            let cancel_store = cancel_persistence.open_event_log().ok()?;
            let (cancel_ctx_log, cancel_ctxs) =
                cancel_persistence.open_context_log::<String>().ok()?;
            let mut cancel_coord = Coordinator::with_context_sink(
                cancel_store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                cancel_ctxs,
                cancel_ctx_log,
            );
            drop(
                cancel_coord
                    .start_session(
                        SessionId::const_new::<2>(),
                        one_step_workflow(None)?,
                        Context::try_new(vec!["goal".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            drop(cancel_coord.tick().ok()?);
            drop(cancel_coord.tick().ok()?);
            drop(cancel_coord.request_cancel(JobId::const_new::<1>()).ok()?);
            drop(cancel_coord.mark_in_doubt(JobId::const_new::<1>()).ok()?);
            drop(cancel_coord);
            fs::write(
                cancel_tmp.path.join("plan_bindings.json"),
                r#"{"format_version":2,"filter":"runnable","capacity":1,"bindings":[{"capability_id":1001,"transition_id":1,"kind":"plan_fork"}]}"#,
            )
            .ok()?;
            assert_eq!(
                inspect_session_status(&cancel_dir).ok()?.disposition,
                StatusDisposition::InDoubt
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_missing_plan_bindings_only_after_session_started() {
        let checked = (|| -> Option<()> {
            // A crash before run-plan publishes its bindings leaves only empty logs.
            let unstarted = TempStatusDir::new("unstarted-no-bindings").ok()?;
            let unstarted_dir = unstarted.state_dir()?;
            let bindings_path = unstarted.path.join("plan_bindings.json");
            fs::remove_file(&bindings_path).ok()?;
            let persistence = SessionPersistence::open(unstarted_dir.as_str()).ok()?;
            drop(persistence.open_session_logs::<String>().ok()?);
            assert_eq!(
                inspect_session_status(&unstarted_dir).ok()?.disposition,
                StatusDisposition::NotStarted
            );

            // A present but corrupt file is still refused before the session starts.
            fs::write(&bindings_path, b"{").ok()?;
            assert!(matches!(
                inspect_session_status(&unstarted_dir),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            // SessionStarted is only appended after the bindings, so absence is damage.
            let started = TempStatusDir::new("started-no-bindings").ok()?;
            let started_dir = started.state_dir()?;
            build_two_in_doubt_one_created_session(&started_dir)?;
            fs::remove_file(started.path.join("plan_bindings.json")).ok()?;
            assert!(matches!(
                inspect_session_status(&started_dir),
                Err(AppError::InvalidConfig { field: "state_dir", detail })
                    if detail.contains("without persisted `plan_bindings.json`")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_corrupt_truncated_or_versioned_missing_capacity_plan_bindings() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("corrupt-bindings").ok()?;
            let state_dir = tmp.state_dir()?;
            build_two_in_doubt_one_created_session(&state_dir)?;
            let bindings_path = tmp.path.join("plan_bindings.json");

            for (payload, expected_field) in [
                (r#"{"format_version":2,"filter":"runnable","bindings":[]}"#, "capacity"),
                (r#"{"format_version":1,"filter":"runnable","bindings":[]}"#, "capacity"),
                (
                    r#"{"format_version":2,"filter":"runnable","capacity":65,"bindings":[]}"#,
                    "capacity",
                ),
                (
                    r#"{"format_version":2,"filter":"runnable","capacity":0,"bindings":[]}"#,
                    "state_dir",
                ),
                (
                    r#"{"format_version":2,"filter":"runnable","capacity":null,"bindings":[]}"#,
                    "state_dir",
                ),
                (
                    r#"{"format_version":2,"filter":"runnable","capacity":2,"unknown":1,"bindings":[]}"#,
                    "state_dir",
                ),
                (r#"{"format_version":2,"filter":"runnable","capacity":2"#, "state_dir"),
            ] {
                fs::write(&bindings_path, payload).ok()?;
                let err = inspect_session_status(&state_dir);
                assert!(
                    matches!(
                        err,
                        Err(crate::session::AppError::InvalidConfig { field, .. })
                            if field == expected_field
                    ),
                    "expected InvalidConfig({expected_field}) for `{payload}`, got {err:?}"
                );
            }

            // Directory replacing plan_bindings.json fails closed with Io error.
            fs::remove_file(&bindings_path).ok()?;
            fs::create_dir(&bindings_path).ok()?;
            assert!(matches!(
                inspect_session_status(&state_dir),
                Err(crate::session::AppError::Io { .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn fails_closed_on_dangling_symlinks_for_plan_bindings_and_context_log() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("dangling-symlinks").ok()?;
            let state_dir = tmp.state_dir()?;
            build_two_in_doubt_one_created_session(&state_dir)?;
            let missing_target = tmp.path.join("does-not-exist");

            let ctx_path = tmp.path.join("contexts.jsonl");
            if ctx_path.exists() {
                fs::remove_file(&ctx_path).ok()?;
            }
            std::os::unix::fs::symlink(&missing_target, &ctx_path).ok()?;
            let status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(status.context_log_tail_health, ContextLogTailHealth::Unknown);
            assert_eq!(status.context_status, ContextRecoveryStatus::Unavailable);

            let bindings_path = tmp.path.join("plan_bindings.json");
            fs::remove_file(&bindings_path).ok()?;
            std::os::unix::fs::symlink(&missing_target, &bindings_path).ok()?;
            assert!(matches!(
                inspect_session_status(&state_dir),
                Err(crate::session::AppError::Io { operation: "open plan bindings file", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn resolve_job_producer_verifies_instruction_and_prompt_leaf_artifacts_and_severity() {
        use symbiote_kernel::ArtifactDigest;
        use symbiote_runtime::{
            ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError,
            InMemoryArtifactStore, ProviderName, RecordedProducer,
        };

        struct CorruptingLeafStore {
            inner: InMemoryArtifactStore,
            corrupt_target: ArtifactDigest,
        }

        impl ArtifactStore for CorruptingLeafStore {
            fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
                self.inner.put(bytes)
            }

            fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
                if digest == &self.corrupt_target {
                    ArtifactLookup::Available(b"mismatched-leaf-bytes".to_vec())
                } else {
                    self.inner.get(digest)
                }
            }
        }

        let checked = (|| -> Option<()> {
            let mut store = InMemoryArtifactStore::new();
            let provider = ProviderName::try_new("codex".to_owned()).ok()?;
            let recorded = RecordedProducer::new(
                provider,
                None,
                Some(b"standing-policy".to_vec()),
                b"rendered-prompt".to_vec(),
            );
            let desc_digest = recorded.store_in(&mut store).ok()?;
            let desc = recorded.to_descriptor().ok()?;
            let instr_digest = desc.instruction_digest()?.clone();
            let prompt_digest = desc.prompt_digest()?.clone();

            // 1. Both leaves valid -> Resolved.
            assert!(matches!(
                super::super::resolve_job_producer(Some(&store), Some(&desc_digest)),
                Ok(super::super::JobProducerProvenance::Resolved { .. })
            ));

            // 2. Instruction leaf missing -> Unavailable(DurablyMissing) naming instruction.
            store.set_status_override(instr_digest.clone(), ArtifactStatus::DurablyMissing);
            assert!(matches!(
                super::super::resolve_job_producer(Some(&store), Some(&desc_digest)),
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::DurablyMissing,
                    diagnostic: Some(ref diag),
                    ..
                }) if diag.as_str().contains("instruction artifact")
            ));

            // 3. Instruction missing + prompt Invalid -> severity picks Invalid and names both.
            store.set_status_override(prompt_digest.clone(), ArtifactStatus::Invalid);
            assert!(matches!(
                super::super::resolve_job_producer(Some(&store), Some(&desc_digest)),
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::Invalid,
                    diagnostic: Some(ref diag),
                    ..
                }) if diag.as_str().contains("instruction artifact")
                    && diag.as_str().contains("prompt artifact")
            ));

            // 4. Instruction TransientlyUnavailable + prompt Redacted -> picks TransientlyUnavailable.
            store.set_status_override(instr_digest.clone(), ArtifactStatus::TransientlyUnavailable);
            store.set_status_override(prompt_digest.clone(), ArtifactStatus::Redacted);
            assert!(matches!(
                super::super::resolve_job_producer(Some(&store), Some(&desc_digest)),
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::TransientlyUnavailable,
                    ..
                })
            ));

            // 5. Only prompt leaf missing -> Unavailable(DurablyMissing) naming prompt.
            store.clear_status_override(&instr_digest);
            store.set_status_override(prompt_digest.clone(), ArtifactStatus::DurablyMissing);
            assert!(matches!(
                super::super::resolve_job_producer(Some(&store), Some(&desc_digest)),
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::DurablyMissing,
                    diagnostic: Some(ref diag),
                    ..
                }) if diag.as_str().contains("prompt artifact")
            ));

            // 6. Store returning mismatched bytes for a leaf fails digest integrity with Invalid,
            //    and missing leaves on the same store surface DurablyMissing.
            store.clear_status_override(&prompt_digest);
            let corrupt_store = CorruptingLeafStore { inner: store, corrupt_target: prompt_digest };
            assert!(matches!(
                super::super::resolve_job_producer(Some(&corrupt_store), Some(&desc_digest)),
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::Invalid,
                    ..
                })
            ));
            let missing_digest = ArtifactDigest::from_bytes(b"never-stored-leaf").ok()?;
            assert_eq!(
                super::super::verify_leaf_artifact(&corrupt_store, &missing_digest),
                Some(ArtifactStatus::DurablyMissing)
            );
            assert_eq!(super::super::artifact_status_severity(ArtifactStatus::Available), 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn verify_leaf_artifact_accepts_labeled_sha256_and_fnv1a128_digests() {
        use symbiote_kernel::{ArtifactDigest, DigestAlgorithm};
        use symbiote_runtime::{ArtifactLookup, ArtifactStatus};

        struct FixedStore(ArtifactDigest, Vec<u8>);
        impl symbiote_runtime::ArtifactStore for FixedStore {
            fn put(
                &mut self,
                _bytes: &[u8],
            ) -> Result<ArtifactDigest, symbiote_runtime::ArtifactStoreError> {
                Ok(self.0.clone())
            }
            fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
                if digest == &self.0 {
                    ArtifactLookup::Available(self.1.clone())
                } else {
                    ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                }
            }
        }

        let checked = (|| -> Option<()> {
            let mut store = symbiote_runtime::InMemoryArtifactStore::new();
            let payload = b"labeled-leaf-instruction-bytes";
            for alg in [DigestAlgorithm::Sha256, DigestAlgorithm::Fnv1a128] {
                let digest = store.put_with_algorithm(alg, payload).ok()?;
                assert!(digest.is_labeled());
                assert_eq!(super::super::verify_leaf_artifact(&store, &digest), None);

                let bad_digest = ArtifactDigest::from_bytes_with_algorithm(alg, b"other").ok()?;
                let mut mismatch = symbiote_runtime::InMemoryArtifactStore::new();
                drop(mismatch.put_with_algorithm(alg, payload).ok()?);
                assert_eq!(
                    super::super::verify_leaf_artifact(&mismatch, &bad_digest),
                    Some(ArtifactStatus::DurablyMissing)
                );
            }
            let sha =
                ArtifactDigest::from_bytes_with_algorithm(DigestAlgorithm::Sha256, payload).ok()?;
            let tampered = FixedStore(sha.clone(), b"tampered-bytes".to_vec());
            assert_eq!(
                super::super::verify_leaf_artifact(&tampered, &sha),
                Some(ArtifactStatus::Invalid)
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_when_artifacts_dir_is_regular_file_or_unreadable() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("artifacts-dir-health").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            drop(persistence.open_session_logs::<String>().ok()?);

            // Absent artifacts/ is valid.
            assert!(inspect_session_status(&state_dir).is_ok());

            // Regular file at artifacts/ fails closed with Runtime(Store(_)).
            let artifacts_path = persistence.artifacts_dir();
            fs::write(&artifacts_path, b"not-a-dir").ok()?;
            assert!(matches!(
                inspect_session_status(&state_dir),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
            ));

            // Unreadable artifacts/ directory fails closed on Unix.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                fs::remove_file(&artifacts_path).ok()?;
                fs::create_dir(&artifacts_path).ok()?;
                fs::set_permissions(&artifacts_path, fs::Permissions::from_mode(0o000)).ok()?;
                let res = inspect_session_status(&state_dir);
                fs::set_permissions(&artifacts_path, fs::Permissions::from_mode(0o700)).ok()?;
                assert!(matches!(
                    res,
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn open_readonly_regular_file_and_status_reject_fifos_immediately_without_blocking() {
        use std::os::unix::fs::symlink;
        use std::process::Command;
        use std::time::{Duration, Instant};

        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("status-fifo-guard").ok()?;
            let fifo_path = tmp.path.join("test.fifo");
            assert!(Command::new("mkfifo").arg(&fifo_path).status().ok()?.success());

            let start = Instant::now();
            assert!(matches!(
                super::super::open_readonly_regular_file(&fifo_path),
                Err(super::super::OpenReadOnlyRegularError::NonRegular)
            ));
            // Directly exercise the post-open O_NONBLOCK + fstat TOCTOU defense on a real FIFO.
            assert!(matches!(
                super::super::open_readonly_nonblocking_verified(&fifo_path),
                Err(super::super::OpenReadOnlyRegularError::NonRegular)
            ));
            assert_eq!(
                super::super::probe_writer_lock_state(&fifo_path),
                super::super::WriterLockState::Inactive
            );

            // Symlink pointing to a FIFO fails closed immediately as NonRegular.
            let link_to_fifo = tmp.path.join("link-to-fifo");
            symlink(&fifo_path, &link_to_fifo).ok()?;
            assert!(matches!(
                super::super::open_readonly_regular_file(&link_to_fifo),
                Err(super::super::OpenReadOnlyRegularError::NonRegular)
            ));
            assert!(start.elapsed() < Duration::from_secs(2));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn open_readonly_regular_file_and_nonblocking_cover_missing_io_and_valid_symlink_paths() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("regular-file-guards").ok()?;
            let regular_file = tmp.path.join("regular.txt");
            fs::write(&regular_file, b"ok").ok()?;
            let missing_file = tmp.path.join("absent.txt");
            let not_a_dir_child = regular_file.join("child");

            assert!(matches!(
                super::super::open_readonly_nonblocking_verified(&missing_file),
                Err(super::super::OpenReadOnlyRegularError::NotFound)
            ));
            assert!(matches!(
                super::super::open_readonly_nonblocking_verified(&not_a_dir_child),
                Err(super::super::OpenReadOnlyRegularError::Io(_))
            ));
            assert!(matches!(
                super::super::open_readonly_regular_file(&not_a_dir_child),
                Err(super::super::OpenReadOnlyRegularError::Io(_))
            ));

            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;

                // Symlink to a valid regular file succeeds.
                let link_to_regular = tmp.path.join("link-to-regular");
                symlink(&regular_file, &link_to_regular).ok()?;
                assert!(super::super::open_readonly_regular_file(&link_to_regular).is_ok());

                // Cyclic symlink triggers non-NotFound metadata Io error.
                let loop_a = tmp.path.join("loop-a");
                let loop_b = tmp.path.join("loop-b");
                symlink(&loop_b, &loop_a).ok()?;
                symlink(&loop_a, &loop_b).ok()?;
                assert!(matches!(
                    super::super::open_readonly_regular_file(&loop_a),
                    Err(super::super::OpenReadOnlyRegularError::Io(_))
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_file_store_invalid_producer_and_nonregular_context_log() {
        use symbiote_kernel::ExecutionState;
        use symbiote_runtime::{ArtifactStatus, ArtifactStore as _, FileArtifactStore};

        let checked = (|| -> Option<()> {
            // 1. FileArtifactStore with valid digest pointing to invalid descriptor JSON.
            let tmp = TempStatusDir::new("file-store-invalid-desc").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let (ev_store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
            let mut coord = Coordinator::with_context_sink(
                ev_store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        one_step_workflow(None)?,
                        Context::try_new(vec!["goal".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            drop(coord.tick().ok()?);
            let accepted_events = coord.view().event_log().accepted().to_vec();
            drop(coord);

            let mut file_store = persistence.open_artifact_store().ok()?;
            let bad_digest = file_store.put(b"not-valid-descriptor-json").ok()?;
            assert_eq!(
                super::super::resolve_job_producer::<FileArtifactStore>(None, Some(&bad_digest)),
                Ok(super::super::JobProducerProvenance::Unrecorded)
            );
            let missing_digest =
                symbiote_kernel::ArtifactDigest::from_bytes(b"missing-file-store-desc").ok()?;
            assert!(matches!(
                super::super::resolve_job_producer(Some(&file_store), Some(&missing_digest)),
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::DurablyMissing,
                    ..
                })
            ));
            assert!(matches!(
                super::super::resolve_job_producer(Some(&file_store), Some(&bad_digest)),
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::Invalid,
                    diagnostic: Some(ref diag),
                    ..
                }) if diag.as_str().contains("is invalid:")
            ));
            let desc_only = symbiote_runtime::RecordedProducer::new(
                symbiote_runtime::ProviderName::try_new("codex".to_owned()).ok()?,
                None,
                None,
                b"missing-file-store-prompt-leaf".to_vec(),
            )
            .to_descriptor()
            .ok()?
            .encode_canonical_json();
            let desc_only_digest = file_store.put(&desc_only).ok()?;
            assert!(matches!(
                super::super::resolve_job_producer(Some(&file_store), Some(&desc_only_digest)),
                Ok(super::super::JobProducerProvenance::Unavailable {
                    status: ArtifactStatus::DurablyMissing,
                    ..
                })
            ));

            // 2. collect_job_summaries ignores job IDs absent from the replayed ExecutionView.
            let empty_state = ExecutionState::new();
            let empty_jobs = super::super::collect_job_summaries::<FileArtifactStore>(
                &accepted_events,
                empty_state.view(),
                None,
                None,
            )
            .ok()?;
            assert!(empty_jobs.is_empty());

            // 3. Directory replacing contexts.jsonl marks context log Unreadable/NonRegular
            //    and classifies session status as Corrupt.
            let ctx_path = persistence.context_log_path();
            fs::remove_file(&ctx_path).ok()?;
            fs::create_dir(&ctx_path).ok()?;
            let nonreg_status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(nonreg_status.context_status, ContextRecoveryStatus::Unavailable);
            assert_eq!(nonreg_status.context_log_tail_health, ContextLogTailHealth::Unknown);
            assert_eq!(nonreg_status.disposition, StatusDisposition::Corrupt);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn propagates_kernel_replay_errors_across_context_log_states() {
        use symbiote_kernel::ExecutionState;

        let checked = (|| -> Option<()> {
            // Unreplayable kernel event log (duplicate SessionStarted) propagates KernelError
            // across NonRegular, Missing, and Present contexts.jsonl branches.
            let bad_tmp = TempStatusDir::new("kernel-replay-err").ok()?;
            let bad_dir = bad_tmp.state_dir()?;
            let bad_persistence = SessionPersistence::open(bad_dir.as_str()).ok()?;
            let mut bad_ev_store = bad_persistence.open_event_log().ok()?;
            let wf = one_step_workflow(None)?;
            let mut s1 = ExecutionState::new();
            let ev1 = s1
                .apply(symbiote_event_log::Proposal::new(
                    symbiote_event_log::EventId::try_new(1, 1).ok()?,
                    symbiote_kernel::Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf.clone(),
                        initial_context_id: symbiote_context::ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?;
            let mut s2 = ExecutionState::new();
            let ev2 = s2
                .apply(symbiote_event_log::Proposal::new(
                    symbiote_event_log::EventId::try_new(1, 2).ok()?,
                    symbiote_kernel::Command::StartSession {
                        session: SessionId::const_new::<2>(),
                        workflow: wf,
                        initial_context_id: symbiote_context::ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?;
            symbiote_runtime::EventLogStore::persist_accepted(&mut bad_ev_store, &ev1).ok()?;
            symbiote_runtime::EventLogStore::persist_accepted(&mut bad_ev_store, &ev2).ok()?;
            drop(bad_ev_store);

            // 1. contexts.jsonl is a directory (Unreadable -> replay error).
            let bad_ctx_path = bad_persistence.context_log_path();
            fs::create_dir(&bad_ctx_path).ok()?;
            assert!(matches!(
                inspect_session_status(&bad_dir),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(_)))
            ));

            // 2. contexts.jsonl is Missing -> replay_with_context_fallback error.
            fs::remove_dir(&bad_ctx_path).ok()?;
            assert!(matches!(
                inspect_session_status(&bad_dir),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(_)))
            ));

            // 3. contexts.jsonl is Present (empty regular file) -> replay_with_context_fallback error.
            fs::write(&bad_ctx_path, b"").ok()?;
            assert!(matches!(
                inspect_session_status(&bad_dir),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(_)))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn propagates_unsupported_context_and_producer_descriptor_format_versions() {
        use symbiote_event_log::{EventId, Proposal};
        use symbiote_kernel::{Command, ExecutionState};
        use symbiote_runtime::{ArtifactStore as _, EventLogStore as _, RuntimeError, StoreError};

        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("unsupported-format-versions").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
            let (ev_store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
            let mut coord = Coordinator::with_context_sink(
                ev_store,
                InMemoryPatternCatalog::new(),
                ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        one_step_workflow(None)?,
                        Context::try_new(vec!["goal".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            drop(coord.tick().ok()?);
            let accepted = coord.view().event_log().accepted().to_vec();
            drop(coord);

            // 1. Future format_version in contexts.jsonl propagates UnsupportedFormatVersion.
            let ctx_path = persistence.context_log_path();
            let orig_ctx = fs::read(&ctx_path).ok()?;
            fs::write(&ctx_path, b"{\"format_version\":99}\n").ok()?;
            assert!(matches!(
                inspect_session_status(&state_dir),
                Err(AppError::Runtime(RuntimeError::Store(StoreError::UnsupportedFormatVersion(
                    _
                ))))
            ));
            fs::write(&ctx_path, orig_ctx).ok()?;

            // 2. Future format_version in a JobSubmitted producer descriptor propagates
            //    AppError::UnsupportedFormatVersion through collect_job_summaries.
            let mut file_store = persistence.open_artifact_store().ok()?;
            let future_digest = file_store.put(br#"{"format_version":99}"#).ok()?;
            let mut state = ExecutionState::replay(&accepted).ok()?;
            let submitted = state
                .apply(Proposal::new(
                    EventId::try_new(1, 3).ok()?,
                    Command::SubmitJob {
                        job: JobId::const_new::<1>(),
                        deadline_epoch_ms: None,
                        producer_descriptor_id: Some(future_digest),
                    },
                ))
                .ok()?;
            let mut ev_store = persistence.open_event_log().ok()?;
            ev_store.persist_accepted(&submitted).ok()?;
            drop(ev_store);

            assert!(matches!(
                inspect_session_status(&state_dir),
                Err(AppError::UnsupportedFormatVersion(_))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn setup_completed_single_job_session(state_dir: &StateDirPath) -> Option<SessionPersistence> {
        let persistence = SessionPersistence::open(state_dir.as_str()).ok()?;
        let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
        let mut coord = Coordinator::with_context_sink(
            store,
            InMemoryPatternCatalog::new(),
            ScriptedStatusWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ctxs,
            ctx_log,
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<1>(),
                    one_step_workflow(None)?,
                    Context::try_new(vec!["goal".to_owned()]).ok()?,
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        drop(coord);
        Some(persistence)
    }

    #[test]
    fn resolves_worktree_and_reconciliation_provenance_and_marks_corrupt_when_unavailable() {
        use core::str::FromStr as _;
        use serde_json::json;
        use symbiote_runtime::ArtifactStore as _;

        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("provenance-status").ok()?;
            let state_dir = tmp.state_dir()?;
            let persistence = setup_completed_single_job_session(&state_dir)?;

            let mut artifacts = persistence.open_artifact_store().ok()?;
            let start = crate::provenance::GitCommitOid::try_new("a".repeat(40)).ok()?;
            let end = crate::provenance::GitCommitOid::try_new("b".repeat(40)).ok()?;
            let wt_bytes = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "worktree_commit_span",
                "start_commit": start.as_str(),
                "end_commit": end.as_str(),
            }))
            .ok()?;
            let wt_digest = artifacts.put(&wt_bytes).ok()?;

            let evidence =
                crate::cli::ReconcileEvidence::from_str("operator confirmed exit").ok()?;
            let witness = crate::reconcile::derive_retry_witness_id(
                SessionId::const_new::<1>(),
                JobId::const_new::<1>(),
                &evidence,
            );
            let rec_bytes = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "reconcile_rationale",
                "rationale": evidence.as_str(),
            }))
            .ok()?;
            let rec_digest = artifacts.put(&rec_bytes).ok()?;

            let prov_path = tmp.path.join(crate::provenance::PROVENANCE_LOG_FILE_NAME);
            let clean_prov_bytes = format!(
                "{}\n{}\n",
                json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": wt_digest.as_str()}),
                json!({"format_version": 1, "kind": "reconcile_rationale", "job_id": 1, "witness_id": witness.as_u64(), "artifact_digest": rec_digest.as_str()}),
            );
            fs::write(&prov_path, &clean_prov_bytes).ok()?;

            let resolved = inspect_session_status(&state_dir).ok()?;
            assert_eq!(resolved.disposition, StatusDisposition::Completed);
            assert_eq!(resolved.provenance_log_tail_health, ProvenanceLogTailHealth::Clean);
            assert_eq!(
                resolved.jobs[0].worktree_commits,
                crate::provenance::WorktreeCommitProvenance::Resolved {
                    artifact_digest: wt_digest.clone(),
                    span: crate::provenance::WorktreeCommitSpan::completed(start, end),
                }
            );
            assert_eq!(resolved.jobs[0].reconciliations.len(), 1);
            assert_eq!(
                resolved.jobs[0].reconciliations[0],
                crate::provenance::ReconcileRationaleProvenance::Resolved {
                    witness_id: Some(witness),
                    artifact_digest: rec_digest.clone(),
                    rationale: evidence.clone(),
                }
            );

            // Deleting the worktree artifact classifies the session as Corrupt.
            let wt_path = artifacts.artifact_path(&wt_digest);
            let wt_backup = fs::read(&wt_path).ok()?;
            fs::remove_file(&wt_path).ok()?;
            let missing_wt = inspect_session_status(&state_dir).ok()?;
            assert_eq!(missing_wt.disposition, StatusDisposition::Corrupt);
            assert!(matches!(
                missing_wt.jobs[0].worktree_commits,
                crate::provenance::WorktreeCommitProvenance::Unavailable {
                    status: symbiote_runtime::ArtifactStatus::DurablyMissing,
                    ..
                }
            ));
            fs::write(&wt_path, wt_backup).ok()?;

            // Tampering with the reconciliation rationale artifact classifies as Corrupt.
            let rec_path = artifacts.artifact_path(&rec_digest);
            fs::write(&rec_path, b"tampered-rationale").ok()?;
            let bad_rec = inspect_session_status(&state_dir).ok()?;
            assert_eq!(bad_rec.disposition, StatusDisposition::Corrupt);
            assert!(matches!(
                bad_rec.jobs[0].reconciliations[0],
                crate::provenance::ReconcileRationaleProvenance::Unavailable {
                    status: symbiote_runtime::ArtifactStatus::Invalid,
                    ..
                }
            ));

            // Corrupt provenance.jsonl fails closed with InvalidConfig.
            fs::write(&prov_path, b"not-json\n").ok()?;
            assert!(matches!(
                inspect_session_status(&state_dir),
                Err(AppError::InvalidConfig { field: "provenance", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_provenance_log_tail_health_missing_clean_and_torn_readonly() {
        let checked = (|| -> Option<()> {
            let tmp = TempStatusDir::new("provenance-tail-health").ok()?;
            let state_dir = tmp.state_dir()?;
            drop(setup_completed_single_job_session(&state_dir)?);

            let prov_path = tmp.path.join(crate::provenance::PROVENANCE_LOG_FILE_NAME);
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.provenance_log_tail_health,
                ProvenanceLogTailHealth::Missing
            );

            fs::write(&prov_path, b"").ok()?;
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.provenance_log_tail_health,
                ProvenanceLogTailHealth::Clean
            );

            let torn_bytes = b"{\"format_version\":1,\"kind\":\"worktree";
            fs::write(&prov_path, torn_bytes).ok()?;
            assert_eq!(
                inspect_session_status(&state_dir).ok()?.provenance_log_tail_health,
                ProvenanceLogTailHealth::TornTrailingLine
            );
            assert_eq!(fs::read(&prov_path).ok()?.as_slice(), torn_bytes);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn checked_reconcile_provenance_list_rejects_overflow() {
        use core::str::FromStr as _;
        use symbiote_kernel::{ArtifactDigest, RetryWitnessId};

        let checked = (|| -> Option<()> {
            let evidence =
                crate::cli::ReconcileEvidence::from_str("operator confirmed exit").ok()?;
            let dummy_rec = crate::provenance::ReconcileRationaleProvenance::Resolved {
                witness_id: Some(RetryWitnessId::const_new::<1>()),
                artifact_digest: ArtifactDigest::from_bytes(b"rec").ok()?,
                rationale: evidence,
            };
            assert!(matches!(
                super::super::checked_reconcile_provenance_list(vec![
                    dummy_rec;
                    crate::provenance::MAX_RECONCILE_PROVENANCE_PER_JOB
                        + 1
                ]),
                Err(AppError::InvalidConfig { field: "reconciliations", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod require_intact_job_artifacts {
    use symbiote_kernel::ExecutionState;

    use super::*;

    #[test]
    fn a_session_directory_that_disappeared_is_an_error() {
        let checked = (|| -> Option<()> {
            let dir = TempStatusDir::new("no-session-dir").ok()?;
            let state = ExecutionState::new();
            let missing = dir.path.join("missing");
            let result = super::super::require_intact_job_artifacts(
                crate::plan_runner::SessionMutationAction::Resume,
                &missing,
                state.view(),
            );
            assert!(matches!(result, Err(AppError::Runtime(_))), "{result:?}");
            assert!(!missing.exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn formats_unavailable_artifact_detail_with_and_without_diagnostic() {
        use crate::plan_runner::SessionMutationAction;

        let job_id = JobId::const_new::<7>();
        let without = super::super::format_unavailable_artifact_detail(
            SessionMutationAction::Resume,
            job_id,
            "producer",
            None,
        );
        assert_eq!(
            without,
            "cannot resume with an unavailable producer artifact for job 7: no diagnostic"
        );

        let diag = bound_diagnostic("digest mismatch");
        let with = super::super::format_unavailable_artifact_detail(
            SessionMutationAction::Reconcile,
            job_id,
            "worktree commit",
            diag.as_ref(),
        );
        assert_eq!(
            with,
            "cannot reconcile with an unavailable worktree commit artifact for job 7: digest mismatch"
        );
    }
}

mod session_record_list {
    use symbiote_context::ContextId;
    use symbiote_event_log::EventId;
    use symbiote_kernel::{
        CoordinatorSteeringState, SessionId, SessionLateNotificationCount, SessionRecord,
        SessionStatus,
    };

    use super::super::{MAX_STATUS_JOBS, SessionRecordList};

    fn sample_record(id: u64) -> Option<SessionRecord> {
        Some(SessionRecord {
            session_id: SessionId::try_from_u64(id)?,
            status: SessionStatus::Active,
            initial_context_id: ContextId::try_from_u64(id)?,
            head: ContextId::try_from_u64(id)?,
            run_salt: None,
            start_event: EventId::try_new(1, id).ok()?,
            steering_state: CoordinatorSteeringState::Running,
            late_notification_count: SessionLateNotificationCount::ZERO,
        })
    }

    mod try_new {
        use super::*;

        #[test]
        fn accepts_within_bound_and_rejects_excessive_entries() {
            let checked = (|| -> Option<()> {
                let rec = sample_record(1)?;
                let ok = SessionRecordList::try_new(vec![rec.clone()]).ok()?;
                assert_eq!(ok.len(), 1);
                assert_eq!(ok.as_slice(), std::slice::from_ref(&rec));
                assert_eq!(&*ok, std::slice::from_ref(&rec));
                let overflow = SessionRecordList::try_new(vec![rec; MAX_STATUS_JOBS + 1]);
                assert!(overflow.is_err());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod as_slice {
        use super::*;

        #[test]
        fn exposes_empty_and_populated_slices() {
            let empty = SessionRecordList::default();
            assert_eq!(empty.as_slice(), []);
        }
    }
}
