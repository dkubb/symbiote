//! `ArtifactStore` fault injection and live `CliWorkerPort` / `OpenResponsesWorkerPort` chaos DST scenarios.

use core::cell::RefCell;
use core::str::FromStr;
use std::collections::BTreeSet;
use std::rc::Rc;

use serde_json::json;
use symbiote_adapter_cli::{
    CliArg, CliProviderConfig, CliProviderKind, CliWorkerPort, ExitCode, ExtraCliArgs,
    FakeProcessRunner, ModelName as CliModelName, ProcessError, ProcessExit, ProcessOutput,
};
use symbiote_adapter_llm::{
    BearerToken, EndpointUrl, FakeHttpTransport, HttpResponse, HttpResponseBody, HttpStatusCode,
    ModelName, OpenResponsesConfig, OpenResponsesWorkerPort, SystemInstructions, TransportError,
};
use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
};
use symbiote_context::{ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_kernel::{CapabilityId, ExecutionView, Fact, FailureKind, JobId, SessionId};
use symbiote_petri::{GuardTag, InputPort, PlaceId, Transition, TransitionId, WorkflowNet};
use symbiote_runtime::{
    ArtifactDigest, ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError, Coordinator,
    DeterministicEnv, DispatchedJob, EventLogStore, InMemoryArtifactStore, SteeringGuidance,
    TickKind, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{verify_producer_provenance_dyn, verify_replay_confluence};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{SimError, build_workflow_net};
use crate::store::{
    FaultyEventLogStore, SimTickStep, all_true, drive_ticks_until_done_dyn, ensure_completed,
    ensure_oracle, load_snapshot_for_sim, retry_coord_write, start_session_with_retries,
    step_sim_tick_with_store_parity, verify_coord_step_and_parity,
};

/// Capability identifier for the adapter chaos main-path `Plan` `Transition`.
pub const CAP_ADAPTER_PLAN: CapabilityId = CapabilityId::const_new::<401>();
/// Capability identifier inside the dynamic `Splice` admitted by [`CAP_ADAPTER_PLAN`].
pub const CAP_ADAPTER_SPLICE: CapabilityId = CapabilityId::const_new::<402>();
/// Capability identifier for the adapter chaos main-path `Verify` `Transition`.
pub const CAP_ADAPTER_VERIFY: CapabilityId = CapabilityId::const_new::<403>();
/// Capability identifier for the adapter chaos main-path `Ship` `Transition`.
pub const CAP_ADAPTER_SHIP: CapabilityId = CapabilityId::const_new::<404>();
/// Capability identifier for isolated `Terminal` side-branch 1.
pub const CAP_ADAPTER_SIDE_1: CapabilityId = CapabilityId::const_new::<411>();
/// Capability identifier for isolated `Terminal` side-branch 2.
pub const CAP_ADAPTER_SIDE_2: CapabilityId = CapabilityId::const_new::<412>();
/// Capability identifier for isolated `Terminal` side-branch 3.
pub const CAP_ADAPTER_SIDE_3: CapabilityId = CapabilityId::const_new::<413>();

/// Canonical `PatternId` registered for the adapter chaos `PatternRef` `Splice`.
pub const ADAPTER_SPLICE_PATTERN: &str = "adapter/post-plan";

/// Exact canonical `Context` produced at root `exit` by both CLI and `OpenResponses` adapter chaos runs.
pub const EXPECTED_ADAPTER_CONTEXT: [&str; 5] = ["goal", "plan", "splice-step", "verify", "ship"];

const MAX_CRASHES_PER_RUN: usize = 10;

/// Summary returned by [`run_artifact_store_chaos`] verifying all five [`ArtifactStatus`] modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactChaosReport {
    /// Seed controlling payload generation and fault transitions.
    pub seed: SimSeed,
    /// Number of unique artifact payloads stored and verified.
    pub stored_count: usize,
    /// Count of `ArtifactStatus::Available` lookups verified byte-for-byte.
    pub available_hits: usize,
    /// Count of `ArtifactStatus::TransientlyUnavailable` fault lookups verified.
    pub transient_faults: usize,
    /// Count of `ArtifactStatus::DurablyMissing` lookups verified.
    pub missing_faults: usize,
    /// Count of `ArtifactStatus::Invalid` fault lookups verified.
    pub invalid_faults: usize,
    /// Count of `ArtifactStatus::Redacted` fault lookups verified.
    pub redacted_faults: usize,
    /// Count of `ArtifactStoreError::PayloadTooLarge` rejections verified.
    pub oversized_rejections: usize,
}

/// Summary returned by [`run_cli_adapter_chaos`] and [`run_llm_adapter_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterChaosReport {
    /// Seed driving fault selection, formatting variants, and mid-flight crashes.
    pub seed: SimSeed,
    /// Total [`Coordinator::tick`] calls executed.
    pub ticks: usize,
    /// Count of `TickOutcome::Blocked` polling ticks observed while waiting on delayed adapter reports.
    pub blocked_ticks: usize,
    /// Count of mid-flight `Coordinator` crashes recovered via [`Coordinator::recover`].
    pub crashes_recovered: usize,
    /// Count of transient `EventLogStore` persistence faults recovered without losing state.
    pub store_faults_recovered: usize,
    /// Count of dynamic `SpliceAdmitted` facts committed during the `Session`.
    pub splices_admitted: usize,
    /// Count of `Fact::JobFailed` events classified by [`FailureKind::ValidationRejected`].
    pub validation_failures: usize,
    /// Count of `Fact::JobFailed` events classified by [`FailureKind::CapabilityError`].
    pub capability_failures: usize,
    /// Count of `Fact::JobFailed` events classified by [`FailureKind::TimedOut`].
    pub timeout_failures: usize,
    /// Count of `Fact::JobCancelled` events admitted from pre-execution cancellation.
    pub cancelled_jobs: usize,
    /// Count of underlying fake subprocess or HTTP calls actually invoked.
    pub transport_invocations: usize,
    /// Count of randomized causal linearizations verified by [`verify_replay_confluence`].
    pub confluence_trials_passed: usize,
    /// Persisted `Fact::JobSubmitted.deadline_epoch_ms` values in admission order.
    pub submitted_deadlines: Vec<Option<symbiote_kernel::EpochMillis>>,
    /// Final `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
}

/// Shared single-threaded handle allowing a non-`Clone` [`WorkerPort`] adapter
/// to survive a simulated mid-flight [`Coordinator`] drop and [`Coordinator::recover`].
#[derive(Debug)]
struct SharedWorker<W>(Rc<RefCell<W>>);

impl<W> Clone for SharedWorker<W> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<W> SharedWorker<W> {
    fn new(inner: W) -> Self {
        Self(Rc::new(RefCell::new(inner)))
    }
}

impl<W: WorkerPort<String>> WorkerPort<String> for SharedWorker<W> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.0.borrow_mut().dispatch(job)
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        self.0.borrow_mut().dispatch_with_guidance(job, guidance)
    }

    fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
        self.0.borrow_mut().send_cancel(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().poll_durable_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        self.0.borrow_mut().poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.0.borrow_mut().acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.0.borrow().unacknowledged_report()
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        self.0.borrow().unacknowledged_report_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.0.borrow().job_ownership(job)
    }

    fn next_job_deadline(
        &self,
        target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        self.0.borrow().next_job_deadline(target)
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        self.0.borrow().current_epoch_millis()
    }

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        self.0.borrow().session_binding()
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        self.0.borrow().retention_state()
    }

    fn verify_session_binding(
        &self,
        expected: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow().verify_session_binding(expected)
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&symbiote_context::Context<String>> {
        None
    }

    fn verify_session_binding_with_context(
        &self,
        expected: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow().verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: symbiote_runtime::JobReportCursor) {
        self.0.borrow_mut().restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(
        &mut self,
        job: JobId,
        guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
        self.0.borrow_mut().deliver_steering_guidance(job, guidance);
    }

    fn producer_provenance(
        &self,
        job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        self.0.borrow().producer_provenance(job)
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> symbiote_runtime::ProducerProvenance {
        self.0.borrow().steered_producer_provenance(job, guidance)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelayGate {
    /// No report currently gated; next poll delegates to `inner.poll_durable_report()` and rolls delay.
    Idle,
    /// `inner` retains an unacknowledged report behind `remaining` additional `None` polls.
    Delaying { remaining: usize },
    /// Current unacknowledged report in `inner` is exposed until `acknowledge_report` matches `JobId`.
    Exposed(JobId),
}

#[derive(Debug)]
struct DelayState {
    rng: SimRng,
    inject_delays: bool,
    gate: DelayGate,
}

/// Async empty-poll delay wrapper over [`SharedWorker`] injecting `0..=2`
/// `None` polls before delivering each [`WorkerReport`] while delegating
/// report retention and ownership directly through the underlying adapter.
#[derive(Debug)]
struct DelayedSharedWorker<W> {
    inner: SharedWorker<W>,
    delay: Rc<RefCell<DelayState>>,
}

impl<W> Clone for DelayedSharedWorker<W> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone(), delay: Rc::clone(&self.delay) }
    }
}

impl<W> DelayedSharedWorker<W> {
    fn new(inner: SharedWorker<W>, seed: u64, inject_delays: bool) -> Self {
        Self {
            inner,
            delay: Rc::new(RefCell::new(DelayState {
                rng: SimRng::from_u64(seed),
                inject_delays,
                gate: DelayGate::Idle,
            })),
        }
    }
}

fn poll_delayed_durable_report(
    delay: &RefCell<DelayState>,
    poll_inner: &mut dyn FnMut() -> Option<WorkerReport<String>>,
) -> Option<WorkerReport<String>> {
    let gate = delay.borrow().gate;
    match gate {
        DelayGate::Exposed(_) => {
            let report = poll_inner();
            delay.borrow_mut().gate =
                report.as_ref().map_or(DelayGate::Idle, |rep| DelayGate::Exposed(rep.job_id()));
            report
        }
        DelayGate::Delaying { remaining } if remaining > 0 => {
            delay.borrow_mut().gate = DelayGate::Delaying { remaining: remaining - 1 };
            None
        }
        DelayGate::Delaying { .. } => {
            let report = poll_inner();
            delay.borrow_mut().gate =
                report.as_ref().map_or(DelayGate::Idle, |rep| DelayGate::Exposed(rep.job_id()));
            report
        }
        DelayGate::Idle => {
            let report = poll_inner()?;
            let mut state = delay.borrow_mut();
            if state.inject_delays {
                let delay_ticks = state.rng.next_usize_below(3);
                if delay_ticks > 0 {
                    state.gate = DelayGate::Delaying { remaining: delay_ticks - 1 };
                    return None;
                }
            }
            state.gate = DelayGate::Exposed(report.job_id());
            Some(report)
        }
    }
}

fn is_delay_exposed(delay: &RefCell<DelayState>) -> bool {
    matches!(delay.borrow().gate, DelayGate::Exposed(_))
}

fn acknowledge_delayed_report(delay: &RefCell<DelayState>, job: JobId) {
    let mut state = delay.borrow_mut();
    if matches!(state.gate, DelayGate::Exposed(exposed) if exposed == job) {
        state.gate = DelayGate::Idle;
    }
}

impl<W: WorkerPort<String>> WorkerPort<String> for DelayedSharedWorker<W> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.inner.dispatch(job)
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        self.inner.dispatch_with_guidance(job, guidance)
    }

    fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
        self.inner.send_cancel(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_durable_report().inspect(|report| {
            self.acknowledge_report(report.job_id());
        })
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        poll_delayed_durable_report(&self.delay, &mut || self.inner.poll_durable_report())
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        self.inner.poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.inner.acknowledge_report(job);
        acknowledge_delayed_report(&self.delay, job);
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.inner.job_ownership(job)
    }

    fn next_job_deadline(
        &self,
        target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        self.inner.next_job_deadline(target)
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        self.inner.current_epoch_millis()
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        is_delay_exposed(&self.delay).then(|| self.inner.unacknowledged_report()).flatten()
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        is_delay_exposed(&self.delay).then(|| self.inner.unacknowledged_report_seq()).flatten()
    }

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        self.inner.session_binding()
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        self.inner.retention_state()
    }

    fn verify_session_binding(
        &self,
        expected: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.inner.verify_session_binding(expected)
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.inner.bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&symbiote_context::Context<String>> {
        self.inner.session_initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.inner.verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.inner.bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: symbiote_runtime::JobReportCursor) {
        self.inner.restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(
        &mut self,
        job: JobId,
        guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
        self.inner.deliver_steering_guidance(job, guidance);
    }

    fn producer_provenance(
        &self,
        job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        self.inner.producer_provenance(job)
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> symbiote_runtime::ProducerProvenance {
        self.inner.steered_producer_provenance(job, guidance)
    }
}

/// Build the adapter chaos `WorkflowNet` (`Plan -> Verify -> Ship` plus three isolated `Terminal` side-branches).
#[must_use]
pub fn build_adapter_chaos_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();
    let p8 = PlaceId::const_new::<8>();
    let p9 = PlaceId::const_new::<9>();
    let p10 = PlaceId::const_new::<10>();

    build_workflow_net(
        vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p5, p7, p9],
                CAP_ADAPTER_PLAN,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p3],
                CAP_ADAPTER_VERIFY,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CAP_ADAPTER_SHIP,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p5, None)],
                vec![p6],
                CAP_ADAPTER_SIDE_1,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<5>(),
                vec![InputPort::dependency(p7, None)],
                vec![p8],
                CAP_ADAPTER_SIDE_2,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<6>(),
                vec![InputPort::dependency(p9, None)],
                vec![p10],
                CAP_ADAPTER_SIDE_3,
            )
            .ok(),
        ],
        p1,
        p4,
        vec![p6, p8, p10],
    )
}

/// Build the multi-version `InMemoryPatternCatalog` holding versions `v1`, `v2`, and `v3`
/// of [`ADAPTER_SPLICE_PATTERN`] so both pinned `PatternRef` lookups and unpinned
/// `version: None` (`PatternCatalog::latest()`) resolution are continuously exercised.
#[must_use]
pub fn build_adapter_chaos_catalog() -> InMemoryPatternCatalog<CapabilityId, GuardTag> {
    let mut catalog = InMemoryPatternCatalog::new();
    let pid = PatternId::try_new(ADAPTER_SPLICE_PATTERN.to_owned()).ok();
    let wf = sequence(vec![CAP_ADAPTER_SPLICE]).ok();
    let _ = pid.zip(wf).map(|(id, child_wf)| {
        for version in [
            PatternVersion::const_new::<1>(),
            PatternVersion::const_new::<2>(),
            PatternVersion::const_new::<3>(),
        ] {
            drop(catalog.register(Pattern::new(id.clone(), version, child_wf.clone())));
        }
    });
    catalog
}

fn record_artifact_fault_lookup(
    status: ArtifactStatus,
    lookup: ArtifactLookup,
    expected_bytes: &[u8],
    report: &mut ArtifactChaosReport,
) -> Result<(), SimError> {
    match (status, lookup) {
        (ArtifactStatus::Available, ArtifactLookup::Available(got)) => {
            ensure_completed(got == expected_bytes).map(|()| {
                report.available_hits += 1;
            })
        }
        (
            ArtifactStatus::TransientlyUnavailable,
            ArtifactLookup::Unavailable(ArtifactStatus::TransientlyUnavailable),
        ) => {
            report.transient_faults += 1;
            Ok(())
        }
        (
            ArtifactStatus::DurablyMissing,
            ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing),
        ) => {
            report.missing_faults += 1;
            Ok(())
        }
        (ArtifactStatus::Invalid, ArtifactLookup::Unavailable(ArtifactStatus::Invalid)) => {
            report.invalid_faults += 1;
            Ok(())
        }
        (ArtifactStatus::Redacted, ArtifactLookup::Unavailable(ArtifactStatus::Redacted)) => {
            report.redacted_faults += 1;
            Ok(())
        }
        (
            ArtifactStatus::Available,
            ArtifactLookup::Unavailable(
                ArtifactStatus::Available
                | ArtifactStatus::TransientlyUnavailable
                | ArtifactStatus::DurablyMissing
                | ArtifactStatus::Invalid
                | ArtifactStatus::Redacted,
            ),
        )
        | (
            ArtifactStatus::TransientlyUnavailable
            | ArtifactStatus::DurablyMissing
            | ArtifactStatus::Invalid
            | ArtifactStatus::Redacted,
            ArtifactLookup::Available(_)
            | ArtifactLookup::Unavailable(
                ArtifactStatus::Available
                | ArtifactStatus::TransientlyUnavailable
                | ArtifactStatus::DurablyMissing
                | ArtifactStatus::Invalid
                | ArtifactStatus::Redacted,
            ),
        ) => Err(SimError::SessionDidNotComplete(TickKind::Idle)),
    }
}

/// Stress [`InMemoryArtifactStore`] across all five [`ArtifactStatus`] modes,
/// override recovery, deduplication, and payload-size rejection under `seed`.
///
/// # Errors
///
/// Returns [`SimError`] if any artifact lookup, digest, or fault-injection invariant diverges.
pub fn run_artifact_store_chaos(seed: u64) -> Result<ArtifactChaosReport, SimError> {
    let max_bytes = 128usize;
    let mut store = InMemoryArtifactStore::with_max_bytes(max_bytes);
    let mut rng = SimRng::from_u64(seed ^ 0x517c_c1b7_2722_0a95);
    let mut stored: Vec<(ArtifactDigest, Vec<u8>)> = Vec::new();
    let mut report = ArtifactChaosReport {
        seed: SimSeed(seed),
        stored_count: 0,
        available_hits: 0,
        transient_faults: 0,
        missing_faults: 0,
        invalid_faults: 0,
        redacted_faults: 0,
        oversized_rejections: 0,
    };

    (0u8..8)
        .try_for_each(|idx| {
            let len = 8 + rng.next_usize_below(64);
            let mut bytes = Vec::with_capacity(len);
            bytes.push(idx);
            for _ in 1..len {
                let b = u8::try_from(rng.next_u64() & 0xff).unwrap_or(0);
                bytes.push(b);
            }
            store
                .put(&bytes)
                .ok()
                .zip(store.put(&bytes).ok())
                .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
                .and_then(|(d1, d2)| {
                    ensure_completed(d1 == d2).map(|()| {
                        stored.push((d1, bytes));
                    })
                })
        })
        .and_then(|()| {
            report.stored_count = store.len();

            // Unstored digest must return DurablyMissing.
            ArtifactDigest::from_bytes(b"never-stored-artifact-sentinel")
                .ok()
                .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
                .and_then(|absent| {
                    report.missing_faults += usize::from(
                        store.get(&absent)
                            == ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing),
                    );

                    // Oversized payload must fail closed with PayloadTooLarge without mutating len().
                    let oversized = vec![0xABu8; max_bytes + 1];
                    report.oversized_rejections += usize::from(all_true(&[
                        store.put(&oversized)
                            == Err(ArtifactStoreError::PayloadTooLarge {
                                size: max_bytes + 1,
                                max_bytes,
                            }),
                        store.len() == report.stored_count,
                    ]));

                    verify_artifact_fault_modes(&mut store, &stored, &mut rng, &mut report)
                        .map(|()| report)
                })
        })
}

fn verify_artifact_fault_modes(
    store: &mut InMemoryArtifactStore,
    stored: &[(ArtifactDigest, Vec<u8>)],
    rng: &mut SimRng,
    report: &mut ArtifactChaosReport,
) -> Result<(), SimError> {
    let fault_modes = [
        ArtifactStatus::Available,
        ArtifactStatus::TransientlyUnavailable,
        ArtifactStatus::DurablyMissing,
        ArtifactStatus::Invalid,
        ArtifactStatus::Redacted,
    ];

    // Exercise every mode deterministically across every stored artifact plus random transitions.
    stored.iter().enumerate().try_for_each(|(idx, (digest, expected_bytes))| {
        fault_modes
            .iter()
            .try_for_each(|&status| {
                store.set_status_override(digest.clone(), status);
                let lookup = store.get(digest);
                ensure_completed(lookup.status() == status).and_then(|()| {
                    record_artifact_fault_lookup(status, lookup, expected_bytes, report)
                })
            })
            .and_then(|()| {
                // Seeded fault followed by clear_status_override must restore exact bytes.
                let picked = fault_modes[1 + ((idx + rng.next_usize_below(4)) % 4)];
                store.set_status_override(digest.clone(), picked);
                ensure_completed(store.get(digest) == ArtifactLookup::Unavailable(picked)).and_then(
                    |()| {
                        store.clear_status_override(digest);
                        ensure_completed(
                            store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                        )
                        .map(|()| {
                            report.available_hits += 1;
                        })
                    },
                )
            })
    })
}

fn seeded_sim_clock(seed: u64) -> symbiote_runtime::ManualClock {
    let origin = symbiote_kernel::EpochMillis::from_millis(
        1_700_000_000_000u64.saturating_add(seed % 1_000_000),
    );
    symbiote_runtime::ManualClock::at_epoch(symbiote_runtime::MonotonicInstant::ZERO, origin)
}

/// Fuzz [`CliWorkerPort<FakeProcessRunner>`] (`agy` and `codex`) inside a live
/// [`Coordinator::tick`] and [`Coordinator::recover`] loop under seeded chaos.
///
/// # Errors
///
/// Returns [`SimError`] if runtime execution, step invariants, tick budget, or
/// causal replay confluence fail.
pub fn run_cli_adapter_chaos(
    seed: u64,
    provider: CliProviderKind,
    profile: FaultProfile,
) -> Result<AdapterChaosReport, SimError> {
    build_adapter_chaos_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
        |workflow| {
            let catalog_ids: Vec<PatternId> =
                PatternId::try_new(ADAPTER_SPLICE_PATTERN.to_owned()).into_iter().collect();
            let mut config = CliProviderConfig::new(provider);
            if seed.is_multiple_of(2) {
                config.model = CliModelName::from_str("sim-model-v1").ok();
                config.extra_args = CliArg::try_new("--verbose".to_owned())
                    .ok()
                    .and_then(|arg| ExtraCliArgs::try_new(vec![arg]).ok())
                    .unwrap_or_default();
            }
            let shared = SharedWorker::new(CliWorkerPort::with_clock(
                config,
                FakeProcessRunner::new(),
                seeded_sim_clock(seed),
                catalog_ids,
            ));
            let shared_stage = shared.clone();
            let shared_count = shared.clone();
            drive_adapter_loop(
                AdapterLoopConfig {
                    seed: SimSeed(seed),
                    rng_seed: seed ^ 0x94d0_49bb_1331_11eb,
                    profile,
                    max_ticks: 1024,
                },
                workflow,
                &shared,
                move |job, cap, rng, pre_cancel| {
                    stage_cli_response(&shared_stage, job, cap, provider, rng, pre_cancel);
                },
                move || shared_count.0.borrow().runner().recorded().len(),
            )
        },
    )
}

/// Fuzz [`OpenResponsesWorkerPort<FakeHttpTransport>`] across HTTP 200/408/429/500,
/// refusals, reasoning items, inline splices, malformed `WorkflowNet`s, and pre-cancels
/// inside a live [`Coordinator::tick`] and [`Coordinator::recover`] loop.
///
/// # Errors
///
/// Returns [`SimError`] if runtime execution, step invariants, tick budget, or
/// causal replay confluence fail.
pub fn run_llm_adapter_chaos(
    seed: u64,
    profile: FaultProfile,
) -> Result<AdapterChaosReport, SimError> {
    let setup = build_adapter_chaos_workflow()
        .zip(EndpointUrl::from_str("https://api.example.com/v1").ok())
        .zip(ModelName::from_str("gpt-5.4").ok())
        .zip(BearerToken::try_new("sk-sim-secret").ok());
    setup.ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
        |(((workflow, base_url), model), bearer)| {
            let catalog_ids: Vec<PatternId> =
                PatternId::try_new(ADAPTER_SPLICE_PATTERN.to_owned()).into_iter().collect();
            let base_cfg = OpenResponsesConfig::new(base_url, model);
            let cfg_res = if seed.is_multiple_of(3) {
                Ok(base_cfg)
            } else {
                base_cfg
                    .with_bearer_token(bearer)
                    .ok()
                    .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
            };
            cfg_res.and_then(|mut cfg| {
                if seed.is_multiple_of(2) {
                    cfg =
                        SystemInstructions::try_new("Return strict Symbiote JSON only.".to_owned())
                            .ok()
                            .map_or(cfg.clone(), |instructions| {
                                cfg.with_instructions(instructions)
                            });
                }
                let shared = SharedWorker::new(OpenResponsesWorkerPort::with_clock(
                    cfg,
                    FakeHttpTransport::new(),
                    seeded_sim_clock(seed),
                    catalog_ids,
                ));
                let shared_stage = shared.clone();
                let shared_count = shared.clone();
                drive_adapter_loop(
                    AdapterLoopConfig {
                        seed: SimSeed(seed),
                        rng_seed: seed ^ 0xbf58_476d_1ce4_e5b9,
                        profile,
                        max_ticks: 1024,
                    },
                    workflow,
                    &shared,
                    move |job, cap, rng, pre_cancel| {
                        stage_llm_response(&shared_stage, job, cap, rng, pre_cancel);
                    },
                    move || shared_count.0.borrow().transport().recorded().len(),
                )
            })
        },
    )
}

#[derive(Debug, Clone, Copy)]
struct AdapterLoopConfig {
    seed: SimSeed,
    rng_seed: u64,
    profile: FaultProfile,
    max_ticks: usize,
}

const fn adapter_loop_fact_job(fact: &Fact) -> Option<(JobId, bool)> {
    match fact {
        Fact::JobSubmitted { job, .. } => Some((*job, true)),
        Fact::JobRunning { job, .. } => Some((*job, false)),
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
        | Fact::JobSucceeded { .. }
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
        | Fact::ContextUpdated { .. } => None,
    }
}

fn drive_adapter_loop<W, Stage, Count>(
    cfg: AdapterLoopConfig,
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    shared: &SharedWorker<W>,
    mut stage_response: Stage,
    count_invocations: Count,
) -> Result<AdapterChaosReport, SimError>
where
    W: WorkerPort<String>,
    Stage: FnMut(JobId, CapabilityId, &mut SimRng, &mut BTreeSet<JobId>),
    Count: FnOnce() -> usize,
{
    let AdapterLoopConfig { seed, rng_seed, profile, max_ticks } = cfg;
    let catalog = build_adapter_chaos_catalog();
    let capacity = Capacity::const_new::<4>();
    let initial_context = sim_context!("goal");
    let delayed_worker = DelayedSharedWorker::new(
        shared.clone(),
        rng_seed ^ 0x2545_f491_4f6c_dd1d,
        profile.has_any_fault(),
    );
    let store = FaultyEventLogStore::new(
        SimSeed(rng_seed ^ 0xa54f_f53a_5f1d_36f1),
        profile.store_fault_pct,
    );
    let mut coord = Coordinator::new(
        store,
        catalog.clone(),
        delayed_worker.clone(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    );
    let mut stats = AdapterLoopStats::default();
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
        let mut rng = SimRng::from_u64(rng_seed);
        let mut pre_cancel_on_running: BTreeSet<JobId> = BTreeSet::new();
        let recovery =
            AdapterRecoveryCtx { catalog: &catalog, worker: &delayed_worker, capacity, profile };
        let mut ticks = 0usize;
        let mut completed_tokens = Vec::new();

        drive_ticks_until_done_dyn(&mut ticks, max_ticks, &mut |tick_count| {
            step_sim_tick_with_store_parity(
                &mut coord,
                capacity,
                tick_count,
                &mut stats.store_faults_recovered,
                false,
                None,
            )
            .and_then(|step| match step {
                SimTickStep::Completed(exit_tokens) => {
                    completed_tokens = exit_tokens;
                    Ok(true)
                }
                SimTickStep::Continue => {
                    recovery.maybe_recover(&mut coord, &mut rng, &mut stats).map(|()| false)
                }
                SimTickStep::Progressed(accepted) => handle_adapter_loop_progressed(
                    &mut coord,
                    accepted.payload(),
                    capacity,
                    &mut stage_response,
                    &mut rng,
                    &mut pre_cancel_on_running,
                    &mut stats.store_faults_recovered,
                )
                .and_then(|()| {
                    recovery.maybe_recover(&mut coord, &mut rng, &mut stats).map(|()| false)
                }),
                SimTickStep::Blocked(_, _) => {
                    stats.blocked_ticks += 1;
                    recovery.maybe_recover(&mut coord, &mut rng, &mut stats).map(|()| false)
                }
            })
        })
        .and_then(|()| {
            stats.ticks = ticks;
            finalize_adapter_report_dyn(
                seed,
                &stats,
                count_invocations(),
                coord.store(),
                coord.view(),
                coord.artifacts(),
                coord.contexts(),
                &completed_tokens,
            )
        })
    })
}

fn handle_adapter_loop_progressed<W: WorkerPort<String>>(
    coord: &mut AdapterCoordinator<W>,
    fact: &Fact,
    capacity: Capacity,
    stage_response: &mut impl FnMut(JobId, CapabilityId, &mut SimRng, &mut BTreeSet<JobId>),
    rng: &mut SimRng,
    pre_cancel_on_running: &mut BTreeSet<JobId>,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    match adapter_loop_fact_job(fact) {
        Some((job, true)) => {
            let _ = coord.view().job(job).map(|r| {
                stage_response(job, r.capability, rng, pre_cancel_on_running);
            });
            Ok(())
        }
        Some((job, false)) if pre_cancel_on_running.remove(&job) => {
            retry_coord_write(coord, capacity, |c| c.request_cancel(job), store_faults_recovered)
                .map(|_| ())
        }
        Some(_) | None => Ok(()),
    }
}

struct AdapterRecoveryCtx<'a, W> {
    catalog: &'a InMemoryPatternCatalog<CapabilityId, GuardTag>,
    worker: &'a DelayedSharedWorker<W>,
    capacity: Capacity,
    profile: FaultProfile,
}

impl<W: WorkerPort<String>> AdapterRecoveryCtx<'_, W> {
    fn maybe_recover(
        &self,
        coord: &mut AdapterCoordinator<W>,
        rng: &mut SimRng,
        stats: &mut AdapterLoopStats,
    ) -> Result<(), SimError> {
        if stats.crashes_recovered < MAX_CRASHES_PER_RUN
            && rng.chance_percent(self.profile.crash_recover_pct.as_u8())
        {
            recover_adapter_coord(coord, self.catalog.clone(), self.worker.clone(), self.capacity)
                .map(|()| {
                    stats.crashes_recovered += 1;
                })
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct AdapterLoopStats {
    ticks: usize,
    blocked_ticks: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
}

type AdapterCoordinator<W> = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    DelayedSharedWorker<W>,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn recover_adapter_coord<W: WorkerPort<String>>(
    coord: &mut AdapterCoordinator<W>,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    worker: DelayedSharedWorker<W>,
    capacity: Capacity,
) -> Result<(), SimError> {
    let durable_store = coord.store().clone();
    let durable_contexts = coord.contexts().clone();
    let durable_artifacts = coord.artifacts().clone();
    Coordinator::recover(
        durable_store,
        catalog,
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        durable_contexts,
    )
    .map_err(SimError::Runtime)
    .and_then(|recovered| {
        let recovered = recovered.with_artifact_store(durable_artifacts);
        verify_coord_step_and_parity(&recovered, capacity).map_err(SimError::Oracle).map(|()| {
            *coord = recovered;
        })
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "non-generic report finalizer avoids per-worker monomorphization splits"
)]
fn finalize_adapter_report_dyn(
    seed: SimSeed,
    stats: &AdapterLoopStats,
    transport_invocations: usize,
    store: &dyn EventLogStore,
    view: ExecutionView<'_>,
    artifacts: &dyn ArtifactStore,
    contexts: &ContextStore<String>,
    exit_tokens: &[symbiote_kernel::KernelToken],
) -> Result<AdapterChaosReport, SimError> {
    load_snapshot_for_sim(store).and_then(|snapshot| {
        verify_producer_provenance_dyn(view, artifacts)
            .map_err(SimError::Oracle)
            .and_then(|resolved_provenance| {
                ensure_oracle(resolved_provenance > 0, "adapter_producer_provenance_empty")
            })
            .and_then(|()| {
                verify_replay_confluence(&snapshot, seed.as_u64() ^ 0x369d_ea0f_31a5_3f85, 8)
                    .map_err(SimError::Oracle)
            })
            .map(|conf| {
                let mut splices_admitted = 0usize;
                let mut validation_failures = 0usize;
                let mut capability_failures = 0usize;
                let mut timeout_failures = 0usize;
                let mut cancelled_jobs = 0usize;
                let mut submitted_deadlines = Vec::new();
                for accepted in &snapshot.accepted {
                    match accepted.payload() {
                        Fact::JobSubmitted { deadline_epoch_ms, .. } => {
                            submitted_deadlines.push(*deadline_epoch_ms);
                        }
                        Fact::SpliceAdmitted { .. } => splices_admitted += 1,
                        Fact::JobCancelled { .. } => cancelled_jobs += 1,
                        Fact::JobFailed { reason: FailureKind::ValidationRejected, .. } => {
                            validation_failures += 1;
                        }
                        Fact::JobFailed { reason: FailureKind::CapabilityError, .. } => {
                            capability_failures += 1;
                        }
                        Fact::JobFailed { reason: FailureKind::TimedOut, .. } => {
                            timeout_failures += 1;
                        }
                        Fact::JobFailed { reason: FailureKind::Cancelled, .. }
                        | Fact::SessionStarted { .. }
                        | Fact::JobCreated { .. }
                        | Fact::CompositeEntered { .. }
                        | Fact::CompositeEntryRejected { .. }
                        | Fact::CompositeExited { .. }
                        | Fact::JobRunning { .. }
                        | Fact::JobInDoubt { .. }
                        | Fact::RetryEvidenceRecorded { .. }
                        | Fact::JobRetried { .. }
                        | Fact::CancelRequested { .. }
                        | Fact::CancelAcknowledged { .. }
                        | Fact::JobSucceeded { .. }
                        | Fact::LateNotificationRecorded { .. }
                        | Fact::SpliceRejected { .. }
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
                    .and_then(|tok| contexts.get(*tok.data()))
                    .map_or_default(|ctx| ctx.items().to_vec());

                AdapterChaosReport {
                    seed,
                    ticks: stats.ticks,
                    blocked_ticks: stats.blocked_ticks,
                    crashes_recovered: stats.crashes_recovered,
                    store_faults_recovered: stats.store_faults_recovered,
                    splices_admitted,
                    validation_failures,
                    capability_failures,
                    timeout_failures,
                    cancelled_jobs,
                    transport_invocations,
                    confluence_trials_passed: conf.trials_passed,
                    submitted_deadlines,
                    final_context_items,
                }
            })
    })
}

fn build_main_provider_json(cap: CapabilityId, splice_mode: usize) -> serde_json::Value {
    if cap == CAP_ADAPTER_PLAN {
        let expansion = match splice_mode % 4 {
            0 => {
                let inline_wf = sequence(vec![CAP_ADAPTER_SPLICE])
                    .ok()
                    .and_then(|wf| serde_json::to_value(&wf).ok());
                let fallback =
                    json!({ "PatternRef": { "id": ADAPTER_SPLICE_PATTERN, "version": 1 } });
                inline_wf.map_or(fallback, |wf_val| json!({ "InlineWorkflow": wf_val }))
            }
            1 => json!({ "PatternRef": { "id": ADAPTER_SPLICE_PATTERN, "version": 1 } }),
            2 => json!({ "PatternRef": { "id": ADAPTER_SPLICE_PATTERN, "version": 3 } }),
            // Unpinned version: None exercises PatternCatalog::latest() and envelope.rs:166.
            _ => json!({ "PatternRef": { "id": ADAPTER_SPLICE_PATTERN } }),
        };
        json!({ "outcome": 1, "context_delta": ["plan"], "expansion": expansion })
    } else if cap == CAP_ADAPTER_SPLICE {
        json!({ "outcome": 1, "context_delta": ["splice-step"] })
    } else if cap == CAP_ADAPTER_VERIFY {
        json!({ "outcome": 1, "context_delta": ["verify"] })
    } else {
        json!({ "outcome": 1, "context_delta": ["ship"] })
    }
}

fn format_cli_success(
    provider: CliProviderKind,
    payload: &serde_json::Value,
    variant: usize,
) -> String {
    match provider {
        CliProviderKind::Agy => match variant % 5 {
            0 => json!({
                "status": "SUCCESS",
                "conversation_id": "conv-sim",
                "structured_output": payload
            })
            .to_string(),
            1 => json!({
                "status": "SUCCESS",
                "response": payload.to_string()
            })
            .to_string(),
            2 => {
                let text = format!("```json\n{payload}\n```");
                let line1 = json!({"event": "progress", "detail": "sim"}).to_string();
                let line2 = json!({
                    "event": "result",
                    "result": { "status": "SUCCESS", "response": text }
                })
                .to_string();
                format!("{line1}\n{line2}")
            }
            3 => payload.to_string(),
            _ => format!("Result:\n```\n{payload}\n```"),
        },
        CliProviderKind::Codex => {
            let text = if variant.is_multiple_of(2) {
                payload.to_string()
            } else {
                format!("```json\n{payload}\n```")
            };
            match variant % 5 {
                0 | 1 => {
                    let l1 = json!({"type": "thread.started", "thread_id": "t-sim"}).to_string();
                    let l2 = json!({
                        "type": "item.completed",
                        "item": { "type": "agent_message", "text": text }
                    })
                    .to_string();
                    format!("{l1}\n{l2}")
                }
                2 => {
                    let l1 = json!({"type": "thread.started", "thread_id": "t-sim"}).to_string();
                    let l2 = json!({
                        "type": "item.completed",
                        "item": {
                            "type": "message",
                            "content": [
                                { "type": "output_text", "text": text }
                            ]
                        }
                    })
                    .to_string();
                    format!("{l1}\n{l2}")
                }
                3 => json!({ "type": "agent_message", "text": text }).to_string(),
                _ => payload.to_string(),
            }
        }
    }
}

fn build_envelope_validation_fault_text(rng: &mut SimRng) -> String {
    match rng.next_usize_below(9) {
        0 => "```json\n{\"outcome\": 1".to_owned(),
        1 => "```yaml\noutcome: 1\n```".to_owned(),
        2 => "```json\n{\"outcome\":1,\"context_delta\":[]}\n```\n```json\n{}\n```".to_owned(),
        3 => "```json\n   \n```".to_owned(),
        4 => {
            let bad_tag = if rng.chance_percent(50) { 0u16 } else { 1025u16 };
            json!({ "outcome": bad_tag, "context_delta": ["bad-tag"] }).to_string()
        }
        5 => {
            let too_many: Vec<String> =
                (0..=MAX_CONTEXT_ITEMS).map(|i| format!("item-{i}")).collect();
            json!({ "outcome": 1, "context_delta": too_many }).to_string()
        }
        6 => json!({
            "outcome": 1,
            "context_delta": ["bad-pat-id"],
            "expansion": { "PatternRef": { "id": "bad pattern!", "version": 1 } }
        })
        .to_string(),
        7 => json!({
            "outcome": 1,
            "context_delta": ["bad-pat-ver"],
            "expansion": { "PatternRef": { "id": ADAPTER_SPLICE_PATTERN, "version": 0 } }
        })
        .to_string(),
        _ => json!({
            "outcome": 1,
            "context_delta": ["bad"],
            "expansion": {
                "InlineWorkflow": {
                    "net": { "places": [1], "transitions": [] },
                    "entry": 1,
                    "exit": 1,
                    "terminals": []
                }
            }
        })
        .to_string(),
    }
}

fn build_provider_grammar_fault_stdout(provider: CliProviderKind, rng: &mut SimRng) -> String {
    match provider {
        CliProviderKind::Agy => match rng.next_usize_below(6) {
            0 => json!({"status": "ERROR", "error": "rate limit"}).to_string(),
            1 => json!({"status": "SUCCESS"}).to_string(),
            2 => "{bad-agy-json".to_owned(),
            3 => "{\"event\":\"progress\"}\n123".to_owned(),
            4 => "{\"event\":\"progress\"}\n{\"event\":\"heartbeat\"}".to_owned(),
            _ => "{\"event\":\"result\",\"result\":\"not-an-object\"}".to_owned(),
        },
        CliProviderKind::Codex => match rng.next_usize_below(6) {
            0 => json!({"type": "error", "message": "quota exceeded"}).to_string(),
            1 => json!({
                "type": "turn.failed",
                "error": { "message": "sandbox denied" }
            })
            .to_string(),
            2 => "{\"type\":\"thread.started\"}\n42".to_owned(),
            3 => "{\"type\":\"thread.started\"}".to_owned(),
            4 => "{\"type\":\"item.completed\",\"item\":{\"type\":\"tool_call\"}}".to_owned(),
            _ => "{not-valid-jsonl".to_owned(),
        },
    }
}

fn stage_cli_response(
    shared: &SharedWorker<CliWorkerPort<FakeProcessRunner, symbiote_runtime::ManualClock>>,
    job: JobId,
    cap: CapabilityId,
    provider: CliProviderKind,
    rng: &mut SimRng,
    pre_cancel_on_running: &mut BTreeSet<JobId>,
) {
    if [CAP_ADAPTER_PLAN, CAP_ADAPTER_SPLICE, CAP_ADAPTER_VERIFY, CAP_ADAPTER_SHIP].contains(&cap) {
        let payload = build_main_provider_json(cap, rng.next_usize_below(4));
        let stdout = format_cli_success(provider, &payload, rng.next_usize_below(10));
        shared.0.borrow_mut().runner_mut().push_stdout(stdout);
        return;
    }

    match rng.next_usize_below(8) {
        0 => {
            let _ = pre_cancel_on_running.insert(job);
        }
        1 => {
            let exit = if rng.chance_percent(50) {
                ProcessExit::Exited(ExitCode::const_new::<2>())
            } else {
                ProcessExit::Signaled
            };
            shared.0.borrow_mut().runner_mut().push_output(ProcessOutput::new(
                exit,
                String::new(),
                "cli crashed",
            ));
        }
        2 => {
            let err = if rng.chance_percent(50) {
                ProcessError::SpawnFailed {
                    program: provider.default_program().as_str().to_owned(),
                    detail: "simulated spawn failure".to_owned(),
                }
            } else {
                ProcessError::IoFailed("simulated pipe broken".to_owned())
            };
            shared.0.borrow_mut().runner_mut().push_error(err);
        }
        3 => {
            let err_stdout = build_provider_grammar_fault_stdout(provider, rng);
            shared.0.borrow_mut().runner_mut().push_stdout(err_stdout);
        }
        4 => {
            shared.0.borrow_mut().runner_mut().push_stdout("   \n  ");
        }
        5 => {
            shared.0.borrow_mut().runner_mut().push_stdout("{not-valid-json");
        }
        _ => {
            let bad_text = build_envelope_validation_fault_text(rng);
            let stdout = match provider {
                CliProviderKind::Agy => {
                    json!({ "status": "SUCCESS", "response": bad_text }).to_string()
                }
                CliProviderKind::Codex => {
                    json!({ "type": "agent_message", "text": bad_text }).to_string()
                }
            };
            shared.0.borrow_mut().runner_mut().push_stdout(stdout);
        }
    }
}

fn completed_llm_envelope(output_text: &str) -> String {
    json!({
        "id": "resp_sim",
        "status": "completed",
        "output": [
            { "type": "reasoning", "summary": [{ "type": "summary_text", "text": "thinking" }] },
            {
                "type": "message",
                "content": [
                    { "type": "unknown_annotation", "label": "ignored" },
                    { "type": "output_text", "text": output_text }
                ]
            }
        ]
    })
    .to_string()
}

fn push_staged_http_response(
    shared: &SharedWorker<
        OpenResponsesWorkerPort<FakeHttpTransport, symbiote_runtime::ManualClock>,
    >,
    status_code: HttpStatusCode,
    raw_body: String,
) {
    let _ = HttpResponseBody::try_new(raw_body).map(|body| {
        shared.0.borrow_mut().transport_mut().push_response(HttpResponse { status_code, body });
    });
}

fn stage_llm_response(
    shared: &SharedWorker<
        OpenResponsesWorkerPort<FakeHttpTransport, symbiote_runtime::ManualClock>,
    >,
    job: JobId,
    cap: CapabilityId,
    rng: &mut SimRng,
    pre_cancel_on_running: &mut BTreeSet<JobId>,
) {
    if [CAP_ADAPTER_PLAN, CAP_ADAPTER_SPLICE, CAP_ADAPTER_VERIFY, CAP_ADAPTER_SHIP].contains(&cap) {
        let payload = build_main_provider_json(cap, rng.next_usize_below(4));
        let text = if rng.chance_percent(35) {
            format!("```json\n{payload}\n```")
        } else {
            payload.to_string()
        };
        push_staged_http_response(shared, HttpStatusCode::OK, completed_llm_envelope(&text));
        return;
    }

    match rng.next_usize_below(12) {
        0 => {
            let _ = pre_cancel_on_running.insert(job);
        }
        1 => {
            push_staged_http_response(
                shared,
                HttpStatusCode::REQUEST_TIMEOUT,
                "timeout".to_owned(),
            );
        }
        2 => push_staged_http_response(
            shared,
            HttpStatusCode::const_new::<429>(),
            "rate limited".to_owned(),
        ),
        3 => push_staged_http_response(
            shared,
            HttpStatusCode::const_new::<500>(),
            "server error".to_owned(),
        ),
        4 => {
            let err = match rng.next_usize_below(3) {
                0 => TransportError::TimedOut("socket deadline".to_owned()),
                1 => TransportError::IoFailed("connection reset".to_owned()),
                _ => TransportError::InvalidResponse("truncated http header".to_owned()),
            };
            shared.0.borrow_mut().transport_mut().push_error(err);
        }
        5 => {
            let refusal = json!({
                "id": "resp_refusal",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "content": [{ "type": "refusal", "refusal": "policy denied" }]
                }]
            })
            .to_string();
            push_staged_http_response(shared, HttpStatusCode::OK, refusal);
        }
        6 => {
            let api_err = if rng.chance_percent(50) {
                json!({
                    "id": "resp_err",
                    "status": "failed",
                    "error": { "code": "rate_limit", "message": "throttled" }
                })
            } else {
                json!({
                    "id": "resp_err_nocode",
                    "status": "failed",
                    "error": { "message": "internal provider error" }
                })
            };
            push_staged_http_response(shared, HttpStatusCode::OK, api_err.to_string());
        }
        7 => {
            let incomplete = json!({
                "id": "resp_incomplete",
                "status": "incomplete",
                "output": []
            })
            .to_string();
            push_staged_http_response(shared, HttpStatusCode::OK, incomplete);
        }
        8 => {
            let missing_text = json!({
                "id": "resp_empty",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "content": [{ "type": "unknown_part", "ignored": true }]
                }]
            })
            .to_string();
            push_staged_http_response(shared, HttpStatusCode::OK, missing_text);
        }
        9 | 10 => {
            let bad_text = build_envelope_validation_fault_text(rng);
            push_staged_http_response(
                shared,
                HttpStatusCode::OK,
                completed_llm_envelope(&bad_text),
            );
        }
        _ => push_staged_http_response(shared, HttpStatusCode::OK, "<<<not-json>>>".to_owned()),
    }
}

#[cfg(test)]
#[path = "../tests/unit/adapter_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/adapter_chaos.rs"]
mod proptests;
