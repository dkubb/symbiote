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
    BearerToken, EndpointUrl, FakeHttpTransport, HttpResponse, HttpStatusCode, ModelName,
    OpenResponsesConfig, OpenResponsesWorkerPort, SystemInstructions, TransportError,
};
use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
};
use symbiote_context::{Context, ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_kernel::{CapabilityId, Fact, FailureKind, JobId, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    ArtifactDigest, ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError, Coordinator,
    DeterministicEnv, DispatchedJob, EventLogStore, InMemoryArtifactStore, RuntimeError, TickKind,
    TickOutcome, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{check_step_invariants, check_store_parity, verify_replay_confluence};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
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

    fn send_cancel(&mut self, job: JobId) {
        self.0.borrow_mut().send_cancel(job);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().poll_durable_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.0.borrow_mut().acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.0.borrow().unacknowledged_report()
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

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().bind_session(binding)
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

impl<W: WorkerPort<String>> WorkerPort<String> for DelayedSharedWorker<W> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.inner.dispatch(job)
    }

    fn send_cancel(&mut self, job: JobId) {
        self.inner.send_cancel(job);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        let report = self.poll_durable_report()?;
        self.acknowledge_report(report.job_id());
        Some(report)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        let gate = self.delay.borrow().gate;
        match gate {
            DelayGate::Exposed(_) => {
                let report = self.inner.poll_durable_report();
                self.delay.borrow_mut().gate =
                    report.as_ref().map_or(DelayGate::Idle, |rep| DelayGate::Exposed(rep.job_id()));
                report
            }
            DelayGate::Delaying { remaining } if remaining > 0 => {
                self.delay.borrow_mut().gate = DelayGate::Delaying { remaining: remaining - 1 };
                None
            }
            DelayGate::Delaying { .. } => {
                let report = self.inner.poll_durable_report();
                self.delay.borrow_mut().gate =
                    report.as_ref().map_or(DelayGate::Idle, |rep| DelayGate::Exposed(rep.job_id()));
                report
            }
            DelayGate::Idle => {
                let report = self.inner.poll_durable_report()?;
                let mut state = self.delay.borrow_mut();
                if state.inject_delays {
                    let delay = state.rng.next_usize_below(3);
                    if delay > 0 {
                        state.gate = DelayGate::Delaying { remaining: delay - 1 };
                        return None;
                    }
                }
                state.gate = DelayGate::Exposed(report.job_id());
                Some(report)
            }
        }
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.inner.acknowledge_report(job);
        let mut state = self.delay.borrow_mut();
        if matches!(state.gate, DelayGate::Exposed(exposed) if exposed == job) {
            state.gate = DelayGate::Idle;
        }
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
        if matches!(self.delay.borrow().gate, DelayGate::Exposed(_)) {
            self.inner.unacknowledged_report()
        } else {
            None
        }
    }

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        self.inner.session_binding()
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        self.inner.retention_state()
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.inner.bind_session(binding)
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

    let t_plan = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p5, p7, p9],
        CAP_ADAPTER_PLAN,
    )
    .ok()?;
    let t_verify = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p3],
        CAP_ADAPTER_VERIFY,
    )
    .ok()?;
    let t_ship = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        CAP_ADAPTER_SHIP,
    )
    .ok()?;
    let t_side_1 = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p5, None)],
        vec![p6],
        CAP_ADAPTER_SIDE_1,
    )
    .ok()?;
    let t_side_2 = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p7, None)],
        vec![p8],
        CAP_ADAPTER_SIDE_2,
    )
    .ok()?;
    let t_side_3 = Transition::try_atomic(
        TransitionId::const_new::<6>(),
        vec![InputPort::dependency(p9, None)],
        vec![p10],
        CAP_ADAPTER_SIDE_3,
    )
    .ok()?;

    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
        vec![t_plan, t_verify, t_ship, t_side_1, t_side_2, t_side_3],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p4, vec![p6, p8, p10]).ok()
}

/// Build the multi-version `InMemoryPatternCatalog` holding versions `v1`, `v2`, and `v3`
/// of [`ADAPTER_SPLICE_PATTERN`] so both pinned `PatternRef` lookups and unpinned
/// `version: None` (`PatternCatalog::latest()`) resolution are continuously exercised.
#[must_use]
pub fn build_adapter_chaos_catalog() -> InMemoryPatternCatalog<CapabilityId, GuardTag> {
    let mut catalog = InMemoryPatternCatalog::new();
    let pid = PatternId::try_new(ADAPTER_SPLICE_PATTERN.to_owned()).ok();
    let wf = sequence(vec![CAP_ADAPTER_SPLICE]).ok();
    if let (Some(id), Some(child_wf)) = (pid, wf) {
        for version in [
            PatternVersion::const_new::<1>(),
            PatternVersion::const_new::<2>(),
            PatternVersion::const_new::<3>(),
        ] {
            drop(catalog.register(Pattern::new(id.clone(), version, child_wf.clone())));
        }
    }
    catalog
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

    for idx in 0u8..8 {
        let len = 8 + rng.next_usize_below(64);
        let mut bytes = Vec::with_capacity(len);
        bytes.push(idx);
        for _ in 1..len {
            let b = u8::try_from(rng.next_u64() & 0xff).unwrap_or(0);
            bytes.push(b);
        }
        let Ok(d1) = store.put(&bytes) else {
            return Err(SimError::SessionDidNotComplete(TickKind::Idle));
        };
        let Ok(d2) = store.put(&bytes) else {
            return Err(SimError::SessionDidNotComplete(TickKind::Idle));
        };
        if d1 != d2 {
            return Err(SimError::SessionDidNotComplete(TickKind::Idle));
        }
        stored.push((d1, bytes));
    }
    report.stored_count = store.len();

    // Unstored digest must return DurablyMissing.
    if let Ok(absent) = ArtifactDigest::from_bytes(b"never-stored-artifact-sentinel")
        && store.get(&absent) == ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
    {
        report.missing_faults += 1;
    }

    // Oversized payload must fail closed with PayloadTooLarge without mutating len().
    let oversized = vec![0xABu8; max_bytes + 1];
    if store.put(&oversized)
        == Err(ArtifactStoreError::PayloadTooLarge { size: max_bytes + 1, max_bytes })
        && store.len() == report.stored_count
    {
        report.oversized_rejections += 1;
    }

    let fault_modes = [
        ArtifactStatus::Available,
        ArtifactStatus::TransientlyUnavailable,
        ArtifactStatus::DurablyMissing,
        ArtifactStatus::Invalid,
        ArtifactStatus::Redacted,
    ];

    // Exercise every mode deterministically across every stored artifact plus random transitions.
    for (idx, (digest, expected_bytes)) in stored.iter().enumerate() {
        for &status in &fault_modes {
            store.set_status_override(digest.clone(), status);
            let lookup = store.get(digest);
            if lookup.status() != status {
                return Err(SimError::SessionDidNotComplete(TickKind::Idle));
            }
            match (status, lookup) {
                (ArtifactStatus::Available, ArtifactLookup::Available(got))
                    if got == *expected_bytes =>
                {
                    report.available_hits += 1;
                }
                (
                    ArtifactStatus::TransientlyUnavailable,
                    ArtifactLookup::Unavailable(ArtifactStatus::TransientlyUnavailable),
                ) => report.transient_faults += 1,
                (
                    ArtifactStatus::DurablyMissing,
                    ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing),
                ) => report.missing_faults += 1,
                (ArtifactStatus::Invalid, ArtifactLookup::Unavailable(ArtifactStatus::Invalid)) => {
                    report.invalid_faults += 1;
                }
                (
                    ArtifactStatus::Redacted,
                    ArtifactLookup::Unavailable(ArtifactStatus::Redacted),
                ) => report.redacted_faults += 1,
                _ => return Err(SimError::SessionDidNotComplete(TickKind::Idle)),
            }
        }
        // Seeded fault followed by clear_status_override must restore exact bytes.
        let picked = fault_modes[1 + ((idx + rng.next_usize_below(4)) % 4)];
        store.set_status_override(digest.clone(), picked);
        if store.get(digest) != ArtifactLookup::Unavailable(picked) {
            return Err(SimError::SessionDidNotComplete(TickKind::Idle));
        }
        store.clear_status_override(digest);
        if store.get(digest) != ArtifactLookup::Available(expected_bytes.clone()) {
            return Err(SimError::SessionDidNotComplete(TickKind::Idle));
        }
        report.available_hits += 1;
    }

    Ok(report)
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
                if let Some(extra) = CliArg::try_new("--verbose".to_owned())
                    .ok()
                    .and_then(|arg| ExtraCliArgs::try_new(vec![arg]).ok())
                {
                    config.extra_args = extra;
                }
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
                SimSeed(seed),
                seed ^ 0x94d0_49bb_1331_11eb,
                workflow,
                &shared,
                profile,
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
            let mut cfg = OpenResponsesConfig::new(base_url, model);
            if !seed.is_multiple_of(3) {
                cfg = cfg
                    .with_bearer_token(bearer)
                    .map_err(|_| SimError::SessionDidNotComplete(TickKind::Idle))?;
            }
            if seed.is_multiple_of(2)
                && let Ok(instructions) =
                    SystemInstructions::try_new("Return strict Symbiote JSON only.".to_owned())
            {
                cfg = cfg.with_instructions(instructions);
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
                SimSeed(seed),
                seed ^ 0xbf58_476d_1ce4_e5b9,
                workflow,
                &shared,
                profile,
                move |job, cap, rng, pre_cancel| {
                    stage_llm_response(&shared_stage, job, cap, rng, pre_cancel);
                },
                move || shared_count.0.borrow().transport().recorded().len(),
            )
        },
    )
}

fn drive_adapter_loop<W, Stage, Count>(
    seed: SimSeed,
    rng_seed: u64,
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    shared: &SharedWorker<W>,
    profile: FaultProfile,
    mut stage_response: Stage,
    count_invocations: Count,
) -> Result<AdapterChaosReport, SimError>
where
    W: WorkerPort<String>,
    Stage: FnMut(JobId, CapabilityId, &mut SimRng, &mut BTreeSet<JobId>),
    Count: FnOnce() -> usize,
{
    let catalog = build_adapter_chaos_catalog();
    let capacity = Capacity::const_new::<4>();
    let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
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
    )?;

    let mut rng = SimRng::from_u64(rng_seed);
    let mut pre_cancel_on_running: BTreeSet<JobId> = BTreeSet::new();
    let recovery =
        AdapterRecoveryCtx { catalog: &catalog, worker: &delayed_worker, capacity, profile };

    while stats.ticks < 1024 {
        let Some(outcome) = step_tick_with_store_parity(
            &mut coord,
            capacity,
            &mut stats.ticks,
            &mut stats.store_faults_recovered,
        )?
        else {
            coord = recovery.maybe_recover(coord, &mut rng, &mut stats)?;
            continue;
        };

        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                return finalize_adapter_report(
                    seed,
                    &stats,
                    count_invocations(),
                    &coord,
                    &exit_tokens,
                );
            }
            TickOutcome::Progressed(accepted) => match accepted.payload().clone() {
                Fact::JobSubmitted { job, .. } => {
                    if let Some(cap) = coord.view().job(job).map(|r| r.capability) {
                        stage_response(job, cap, &mut rng, &mut pre_cancel_on_running);
                    }
                }
                Fact::JobRunning { job, .. } if pre_cancel_on_running.remove(&job) => {
                    drop(retry_store_write(
                        &mut coord,
                        |c| c.request_cancel(job),
                        |c| {
                            check_step_invariants(&c.view(), capacity)?;
                            check_store_parity(&c.view(), c.store())
                        },
                        &mut stats.store_faults_recovered,
                    )?);
                    check_step_invariants(&coord.view(), capacity).map_err(SimError::Oracle)?;
                    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
                }
                _ => {}
            },
            TickOutcome::ReportRefused { .. } => {}
            TickOutcome::Blocked(_) => {
                stats.blocked_ticks += 1;
            }
            TickOutcome::Stuck(_) | TickOutcome::Idle => {
                return Err(SimError::SessionDidNotComplete(outcome.kind()));
            }
        }

        coord = recovery.maybe_recover(coord, &mut rng, &mut stats)?;
    }

    Err(SimError::TickBudgetExceeded { limit: 1024 })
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
        coord: AdapterCoordinator<W>,
        rng: &mut SimRng,
        stats: &mut AdapterLoopStats,
    ) -> Result<AdapterCoordinator<W>, SimError> {
        if stats.crashes_recovered < MAX_CRASHES_PER_RUN
            && rng.chance_percent(self.profile.crash_recover_pct.as_u8())
        {
            let recovered = recover_adapter_coord(
                coord,
                self.catalog.clone(),
                self.worker.clone(),
                self.capacity,
            )?;
            stats.crashes_recovered += 1;
            return Ok(recovered);
        }
        Ok(coord)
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
    coord: AdapterCoordinator<W>,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    worker: DelayedSharedWorker<W>,
    capacity: Capacity,
) -> Result<AdapterCoordinator<W>, SimError> {
    let durable_store = coord.store().clone();
    let durable_contexts = coord.contexts().clone();
    drop(coord);
    let recovered = Coordinator::recover(
        durable_store,
        catalog,
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        durable_contexts,
    )
    .map_err(SimError::Runtime)?;
    check_step_invariants(&recovered.view(), capacity).map_err(SimError::Oracle)?;
    check_store_parity(&recovered.view(), recovered.store()).map_err(SimError::Oracle)?;
    Ok(recovered)
}

fn finalize_adapter_report<S: EventLogStore, W: WorkerPort<String>>(
    seed: SimSeed,
    stats: &AdapterLoopStats,
    transport_invocations: usize,
    coord: &Coordinator<
        String,
        S,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
    >,
    exit_tokens: &[symbiote_kernel::KernelToken],
) -> Result<AdapterChaosReport, SimError> {
    let snapshot =
        coord.store().load_snapshot().map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    verify_replay_confluence(&snapshot, seed.as_u64() ^ 0x369d_ea0f_31a5_3f85, 8)
        .map_err(SimError::Oracle)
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
                    _ => {}
                }
            }
            let final_context_items = exit_tokens
                .first()
                .and_then(|tok| coord.contexts().get(*tok.data()))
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
}

fn build_main_provider_json(cap: CapabilityId, splice_mode: usize) -> serde_json::Value {
    if cap == CAP_ADAPTER_PLAN {
        let expansion = match splice_mode % 4 {
            0 => {
                let inline_wf = sequence(vec![CAP_ADAPTER_SPLICE])
                    .ok()
                    .and_then(|wf| serde_json::to_value(&wf).ok());
                inline_wf.map_or_else(
                    || json!({ "PatternRef": { "id": ADAPTER_SPLICE_PATTERN, "version": 1 } }),
                    |wf_val| json!({ "InlineWorkflow": wf_val }),
                )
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
            shared.0.borrow_mut().runner_mut().push_output(ProcessOutput {
                exit,
                stdout: String::new(),
                stderr: "cli crashed".to_owned(),
            });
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
        let body = completed_llm_envelope(&text);
        shared.0.borrow_mut().transport_mut().push_json_ok(body);
        return;
    }

    match rng.next_usize_below(12) {
        0 => {
            let _ = pre_cancel_on_running.insert(job);
        }
        1 => {
            shared.0.borrow_mut().transport_mut().push_response(HttpResponse {
                status_code: HttpStatusCode::REQUEST_TIMEOUT,
                body: "timeout".to_owned(),
            });
        }
        2 => {
            shared.0.borrow_mut().transport_mut().push_response(HttpResponse {
                status_code: HttpStatusCode::const_new::<429>(),
                body: "rate limited".to_owned(),
            });
        }
        3 => {
            shared.0.borrow_mut().transport_mut().push_response(HttpResponse {
                status_code: HttpStatusCode::const_new::<500>(),
                body: "server error".to_owned(),
            });
        }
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
            shared.0.borrow_mut().transport_mut().push_json_ok(refusal);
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
            shared.0.borrow_mut().transport_mut().push_json_ok(api_err.to_string());
        }
        7 => {
            let incomplete = json!({
                "id": "resp_incomplete",
                "status": "incomplete",
                "output": []
            })
            .to_string();
            shared.0.borrow_mut().transport_mut().push_json_ok(incomplete);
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
            shared.0.borrow_mut().transport_mut().push_json_ok(missing_text);
        }
        9 | 10 => {
            let bad_text = build_envelope_validation_fault_text(rng);
            let body = completed_llm_envelope(&bad_text);
            shared.0.borrow_mut().transport_mut().push_json_ok(body);
        }
        _ => {
            shared.0.borrow_mut().transport_mut().push_json_ok("<<<not-json>>>");
        }
    }
}

#[cfg(test)]
mod tests {
    use symbiote_adapter_cli::CliProviderKind;

    use super::{
        EXPECTED_ADAPTER_CONTEXT, run_artifact_store_chaos, run_cli_adapter_chaos,
        run_llm_adapter_chaos,
    };
    use crate::fault::FaultProfile;

    fn expected_context() -> Vec<String> {
        EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
    }

    mod run_artifact_store_chaos {
        use super::*;

        #[test]
        fn exercises_all_five_artifact_statuses_and_size_bounds() {
            for seed in 1u64..=16 {
                let rep = run_artifact_store_chaos(seed);
                assert_eq!(
                    rep.map(|r| {
                        assert_eq!(r.stored_count, 8);
                        assert_eq!(r.available_hits, 16);
                        assert_eq!(r.transient_faults, 8);
                        assert_eq!(r.missing_faults, 9);
                        assert_eq!(r.invalid_faults, 8);
                        assert_eq!(r.redacted_faults, 8);
                        assert_eq!(r.oversized_rejections, 1);
                    }),
                    Ok(())
                );
            }
        }
    }

    mod run_cli_adapter_chaos {
        use super::*;

        #[test]
        fn fuzzes_agy_and_codex_under_live_coordinator_and_recovery_loops() {
            for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
                let mut total_val = 0usize;
                let mut total_cap = 0usize;
                let mut total_cancel = 0usize;
                let mut total_crashes = 0usize;
                let mut total_blocked = 0usize;
                for seed in 1u64..=24 {
                    let rep = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
                    assert_eq!(
                        rep.map(|r| {
                            assert_eq!(r.splices_admitted, 1);
                            assert_eq!(r.final_context_items, expected_context());
                            assert_eq!(r.confluence_trials_passed, 8);
                            total_val += r.validation_failures;
                            total_cap += r.capability_failures;
                            total_cancel += r.cancelled_jobs;
                            total_crashes += r.crashes_recovered;
                            total_blocked += r.blocked_ticks;
                        }),
                        Ok(())
                    );
                }
                assert!(total_val > 0);
                assert!(total_cap > 0);
                assert!(total_cancel > 0);
                assert!(total_crashes > 0);
                assert!(total_blocked > 0);

                // Clean profile disables empty-poll delays and completes with zero Blocked ticks.
                assert_eq!(
                    run_cli_adapter_chaos(1, provider, FaultProfile::clean())
                        .map(|r| (r.blocked_ticks, r.final_context_items)),
                    Ok((0, expected_context()))
                );
            }
        }
    }

    mod run_llm_adapter_chaos {
        use super::*;

        #[test]
        fn fuzzes_openresponses_http_refusals_reasoning_splices_and_cancels() {
            let mut total_val = 0usize;
            let mut total_cap = 0usize;
            let mut total_timeout = 0usize;
            let mut total_cancel = 0usize;
            let mut total_crashes = 0usize;
            let mut total_blocked = 0usize;
            for seed in 1u64..=30 {
                let rep = run_llm_adapter_chaos(seed, FaultProfile::chaos());
                assert_eq!(
                    rep.map(|r| {
                        assert_eq!(r.splices_admitted, 1);
                        assert_eq!(r.final_context_items, expected_context());
                        assert_eq!(r.confluence_trials_passed, 8);
                        total_val += r.validation_failures;
                        total_cap += r.capability_failures;
                        total_timeout += r.timeout_failures;
                        total_cancel += r.cancelled_jobs;
                        total_crashes += r.crashes_recovered;
                        total_blocked += r.blocked_ticks;
                    }),
                    Ok(())
                );
            }
            assert!(total_val > 0);
            assert!(total_cap > 0);
            assert!(total_timeout > 0);
            assert!(total_cancel > 0);
            assert!(total_crashes > 0);
            assert!(total_blocked > 0);
        }

        /// Deterministic regression test for `T-BUG-CANCEL-CONFLUENCE`:
        /// `Coordinator::request_cancel` while `JobPhase::Submitted` followed by
        /// `WorkerReport::Started` replays confluently across randomized causal
        /// linearizations without `KernelError::ReplayLogMismatch`.
        #[test]
        fn submitted_phase_cancel_replays_confluently_across_concurrent_job_running() {
            use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
            use symbiote_atlas::{InMemoryPatternCatalog, sequence};
            use symbiote_context::{Context, ContextStore};
            use symbiote_kernel::{JobId, SessionId};
            use symbiote_petri::GuardTag;
            use symbiote_runtime::{
                Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore,
            };
            use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

            use crate::oracle::verify_replay_confluence;

            let wf = sequence(vec![crate::CAP_ADAPTER_PLAN]).ok();
            let ctx = Context::try_new(vec!["goal".to_owned()]).ok();
            let checked = wf.zip(ctx).map(|(wf, ctx)| {
                let port = CliWorkerPort::new(
                    CliProviderConfig::agy(),
                    FakeProcessRunner::new(),
                    Vec::new(),
                );
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    port,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                assert!(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            ctx,
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok()
                );
                // CreateJob, then SubmitJob -> Job is now JobPhase::Submitted.
                assert!(coord.tick().is_ok());
                assert!(coord.tick().is_ok());
                // Issue request_cancel while still Submitted (before Started is polled).
                assert!(coord.request_cancel(JobId::const_new::<1>()).is_ok());
                // Poll Started -> CancelAcknowledged -> Failed(Cancelled).
                assert!(coord.tick().is_ok());
                assert!(coord.tick().is_ok());
                assert!(coord.tick().is_ok());
                assert_eq!(coord.worker().runner().recorded(), []);

                let snapshot = coord.store().load_snapshot();
                assert!(snapshot.is_ok());
                if let Ok(snap) = snapshot {
                    assert_eq!(
                        verify_replay_confluence(&snap, 1, 16).map(|r| r.trials_passed),
                        Ok(16)
                    );
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn finalize_adapter_report_propagates_snapshot_load_error() {
            use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
            use symbiote_atlas::InMemoryPatternCatalog;
            use symbiote_context::ContextStore;
            use symbiote_event_log::{Accepted, EventId};
            use symbiote_kernel::Fact;
            use symbiote_runtime::{
                Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, RuntimeError,
                StoreError,
            };
            use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

            use super::super::{AdapterLoopStats, SharedWorker, finalize_adapter_report};
            use crate::rng::SimSeed;
            use crate::scenario::SimError;

            struct FailingSnapshotStore;

            impl EventLogStore for FailingSnapshotStore {
                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    Err(StoreError::Backend("adapter snapshot read failed".to_owned()))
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

            let port =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
            let coord = Coordinator::new(
                FailingSnapshotStore,
                InMemoryPatternCatalog::new(),
                SharedWorker::new(port),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ContextStore::new(),
            );
            let res = finalize_adapter_report(
                SimSeed(1),
                &AdapterLoopStats { ticks: 1, ..AdapterLoopStats::default() },
                0,
                &coord,
                &[],
            );
            assert_eq!(
                res,
                Err(SimError::Runtime(RuntimeError::Store(StoreError::Backend(
                    "adapter snapshot read failed".to_owned(),
                ))))
            );
        }

        #[derive(Default)]
        struct SpyDurableWorker {
            session: symbiote_runtime::WorkerSessionSlot,
            reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
            unacked: Option<symbiote_runtime::WorkerReport<String>>,
            poll_report_calls: usize,
            poll_durable_calls: usize,
            ack_calls: usize,
        }

        impl symbiote_runtime::WorkerPort<String> for SpyDurableWorker {
            fn dispatch(
                &mut self,
                _job: symbiote_runtime::DispatchedJob<String>,
            ) -> Result<(), symbiote_runtime::WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: symbiote_kernel::JobId) {}

            fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
                self.poll_report_calls += 1;
                self.unacked.take().or_else(|| self.reports.pop_front())
            }

            fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
                self.poll_durable_calls += 1;
                if let Some(report) = self.unacked.as_ref() {
                    return Some(report.clone());
                }
                let next = self.reports.pop_front()?;
                self.unacked = Some(next.clone());
                Some(next)
            }

            fn acknowledge_report(&mut self, job: symbiote_kernel::JobId) {
                self.ack_calls += 1;
                if self.unacked.as_ref().is_some_and(|rep| rep.job_id() == job) {
                    self.unacked = None;
                }
            }

            fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
                self.unacked.clone()
            }

            fn job_ownership(
                &self,
                job: symbiote_kernel::JobId,
            ) -> symbiote_runtime::WorkerJobOwnership {
                if self.unacked.as_ref().is_some_and(|rep| rep.job_id() == job)
                    || self.reports.iter().any(|rep| rep.job_id() == job)
                {
                    symbiote_runtime::WorkerJobOwnership::Owned
                } else {
                    symbiote_runtime::WorkerJobOwnership::Unknown
                }
            }

            fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
                self.session.binding()
            }

            fn bind_session(
                &mut self,
                binding: symbiote_runtime::SessionBinding,
            ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                self.session
                    .bind_or_verify(binding)
                    .map_err(symbiote_runtime::WorkerSessionError::AlreadyBound)
            }
        }

        #[derive(Default)]
        struct NonRetainingWorker {
            reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
        }

        impl symbiote_runtime::WorkerPort<String> for NonRetainingWorker {
            fn dispatch(
                &mut self,
                _job: symbiote_runtime::DispatchedJob<String>,
            ) -> Result<(), symbiote_runtime::WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: symbiote_kernel::JobId) {}

            fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
                self.reports.pop_front()
            }
        }

        #[test]
        fn delayed_shared_worker_delegates_durable_polling_without_masking_retention() {
            use symbiote_kernel::JobId;
            use symbiote_runtime::{WorkerJobOwnership, WorkerPort, WorkerReport};

            use super::super::{DelayedSharedWorker, SharedWorker};

            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let r1 = WorkerReport::Started { job: j1 };
            let r2 = WorkerReport::Started { job: j2 };

            // 1. Retaining inner adapter: DelayedSharedWorker must delegate through
            //    poll_durable_report and acknowledge_report (zero destructive poll_report calls).
            let mut spy = SpyDurableWorker::default();
            spy.reports.push_back(r1.clone());
            spy.reports.push_back(r2.clone());
            let shared = SharedWorker::new(spy);
            let mut delayed = DelayedSharedWorker::new(shared.clone(), 42, true);

            let mut first = None;
            for _ in 0..4 {
                assert_eq!(delayed.job_ownership(j1), WorkerJobOwnership::Owned);
                if let Some(rep) = delayed.poll_durable_report() {
                    first = Some(rep);
                    break;
                }
            }
            assert_eq!(first, Some(r1.clone()));
            assert_eq!(delayed.poll_durable_report(), Some(r1.clone()));
            // Mismatched acknowledge leaves r1 retained.
            delayed.acknowledge_report(j2);
            assert_eq!(delayed.poll_durable_report(), Some(r1));
            // Matching acknowledge clears inner retention and advances to r2.
            delayed.acknowledge_report(j1);
            assert_eq!(delayed.job_ownership(j1), WorkerJobOwnership::Unknown);
            let mut second = None;
            for _ in 0..4 {
                if let Some(rep) = delayed.poll_report() {
                    second = Some(rep);
                    break;
                }
            }
            assert_eq!(second, Some(r2));
            assert_eq!(shared.0.borrow().poll_report_calls, 0);
            assert!(shared.0.borrow().poll_durable_calls >= 4);
            assert!(shared.0.borrow().ack_calls >= 3);

            // 2. Non-retaining inner adapter: DelayedSharedWorker must NOT mask lost retention
            //    and must resynchronize DelayGate::Exposed when inner advances or drains.
            let mut non_retaining = NonRetainingWorker::default();
            non_retaining.reports.push_back(WorkerReport::Started { job: j1 });
            non_retaining.reports.push_back(WorkerReport::Started { job: j2 });
            let mut nr_delayed =
                DelayedSharedWorker::new(SharedWorker::new(non_retaining), 1, false);
            assert_eq!(nr_delayed.job_ownership(j1), WorkerJobOwnership::Unknown);
            assert_eq!(nr_delayed.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
            // Without inner retention, polling again advances to j2 (Exposed(j2)) then None (Idle).
            assert_eq!(nr_delayed.poll_durable_report(), Some(WorkerReport::Started { job: j2 }));
            assert_eq!(nr_delayed.poll_durable_report(), None);
            assert_eq!(nr_delayed.delay.borrow().gate, super::super::DelayGate::Idle);
            assert_eq!(nr_delayed.job_ownership(j1), WorkerJobOwnership::Unknown);
        }

        #[test]
        fn shared_and_delayed_wrappers_forward_session_binding_without_dropping_guard() {
            use symbiote_runtime::{SessionBinding, SessionOriginDigest, WorkerPort};

            let b_a = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<41>(),
                SessionOriginDigest::from_bytes(b"wrap-a"),
            );
            let b_b = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<42>(),
                SessionOriginDigest::from_bytes(b"wrap-b"),
            );

            let shared = super::super::SharedWorker::new(SpyDurableWorker::default());
            let mut delayed = super::super::DelayedSharedWorker::new(shared.clone(), 9, true);
            assert_eq!(shared.session_binding(), None);
            assert_eq!(delayed.session_binding(), None);
            assert_eq!(delayed.bind_session(b_a), Ok(()));
            assert_eq!(shared.session_binding(), Some(b_a));
            assert_eq!(delayed.session_binding(), Some(b_a));
            assert_eq!(
                delayed.bind_session(b_b),
                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
            );
            let mut shared_mut = shared;
            assert_eq!(
                shared_mut.bind_session(b_b),
                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
            );
            assert_eq!(shared_mut.session_binding(), Some(b_a));
        }

        #[test]
        fn shared_and_delayed_wrappers_forward_deadline_and_epoch_clock_queries() {
            use std::sync::Arc;

            use symbiote_adapter_cli::{
                CliProviderConfig, CliTimeoutSecs, ConcurrentCliWorkerPort, FakeProcessRunner,
                ThreadedProcessSpawner,
            };
            use symbiote_kernel::EpochMillis;
            use symbiote_runtime::{ManualClock, MonotonicInstant, WorkerPort};

            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let inner = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<7>()),
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                Arc::clone(&clock),
                Vec::new(),
            );
            let shared = super::super::SharedWorker::new(inner);
            let delayed = super::super::DelayedSharedWorker::new(shared.clone(), 42, true);

            let target = symbiote_runtime::JobDeadlineTarget {
                scope: symbiote_kernel::ROOT_SCOPE_ID,
                transition: symbiote_petri::TransitionId::const_new::<1>(),
                capability: symbiote_kernel::CapabilityId::const_new::<1>(),
            };
            assert_eq!(shared.current_epoch_millis(), Some(origin));
            assert_eq!(delayed.current_epoch_millis(), Some(origin));
            assert_eq!(shared.next_job_deadline(target), Some(origin.saturating_add_millis(7_000)));
            assert_eq!(
                delayed.next_job_deadline(target),
                Some(origin.saturating_add_millis(7_000))
            );

            let _ = clock.advance_millis(1_500);
            let advanced = origin.saturating_add_millis(1_500);
            assert_eq!(shared.current_epoch_millis(), Some(advanced));
            assert_eq!(delayed.current_epoch_millis(), Some(advanced));
            assert_eq!(
                shared.next_job_deadline(target),
                Some(advanced.saturating_add_millis(7_000))
            );
            assert_eq!(
                delayed.next_job_deadline(target),
                Some(advanced.saturating_add_millis(7_000))
            );
        }

        #[test]
        fn seeded_cli_and_llm_chaos_persist_identical_job_submitted_deadlines_across_wall_time() {
            let cli_a = run_cli_adapter_chaos(42, CliProviderKind::Agy, FaultProfile::chaos());
            let llm_a = run_llm_adapter_chaos(42, FaultProfile::chaos());
            std::thread::sleep(std::time::Duration::from_millis(15));
            let cli_b = run_cli_adapter_chaos(42, CliProviderKind::Agy, FaultProfile::chaos());
            let llm_b = run_llm_adapter_chaos(42, FaultProfile::chaos());

            assert!(cli_a.is_ok(), "first CLI chaos run failed: {cli_a:?}");
            assert!(cli_b.is_ok(), "second CLI chaos run failed: {cli_b:?}");
            assert!(llm_a.is_ok(), "first LLM chaos run failed: {llm_a:?}");
            assert!(llm_b.is_ok(), "second LLM chaos run failed: {llm_b:?}");
            if let (Ok(rep_a), Ok(rep_b)) = (cli_a, cli_b) {
                assert_eq!(rep_a, rep_b);
                assert_ne!(rep_a.submitted_deadlines.len(), 0);
                assert!(rep_a.submitted_deadlines.iter().all(Option::is_some));
            }
            if let (Ok(rep_a), Ok(rep_b)) = (llm_a, llm_b) {
                assert_eq!(rep_a, rep_b);
                assert_ne!(rep_a.submitted_deadlines.len(), 0);
                assert!(rep_a.submitted_deadlines.iter().all(Option::is_some));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_adapter_cli::CliProviderKind;

    use super::{
        EXPECTED_ADAPTER_CONTEXT, run_artifact_store_chaos, run_cli_adapter_chaos,
        run_llm_adapter_chaos,
    };
    use crate::fault::FaultProfile;

    mod run_artifact_store_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn deterministic_across_identical_seeds(seed in any::<u64>()) {
                let a = run_artifact_store_chaos(seed);
                let b = run_artifact_store_chaos(seed);
                prop_assert_eq!(&a, &b);
                prop_assert!(a.is_ok());
            }
        }
    }

    mod run_cli_adapter_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn completes_canonically_for_any_seed_and_provider(
                seed in any::<u64>(),
                use_codex in any::<bool>(),
            ) {
                let provider = if use_codex {
                    CliProviderKind::Codex
                } else {
                    CliProviderKind::Agy
                };
                let first = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
                let second = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
                if let Ok(rep) = first {
                    let expected: Vec<String> =
                        EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    prop_assert_eq!(rep.final_context_items, expected);
                    prop_assert_eq!(rep.splices_admitted, 1);
                }
            }
        }
    }

    mod run_llm_adapter_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn completes_canonically_for_any_seed(seed in any::<u64>()) {
                let first = run_llm_adapter_chaos(seed, FaultProfile::chaos());
                let second = run_llm_adapter_chaos(seed, FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
                if let Ok(rep) = first {
                    let expected: Vec<String> =
                        EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    prop_assert_eq!(rep.final_context_items, expected);
                    prop_assert_eq!(rep.splices_admitted, 1);
                }
            }
        }
    }
}
