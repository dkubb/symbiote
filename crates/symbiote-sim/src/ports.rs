//! Deterministic simulator port implementations for `symbiote-sim`.
//!
//! Supplies zero-I/O simulation doubles for injectable runtime, scheduler, and
//! adapter port traits so every declared `Port` has an in-tree simulator
//! implementation in `crates/symbiote-sim`.

use core::num::NonZeroU32;
use core::time::Duration;
use std::collections::BTreeMap;
#[cfg(feature = "adapters")]
use std::collections::VecDeque;
#[cfg(feature = "adapters")]
use std::io;
#[cfg(feature = "adapters")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(feature = "adapters")]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
#[cfg(feature = "adapters")]
use std::sync::{Mutex, MutexGuard, PoisonError};

#[cfg(feature = "adapters")]
use symbiote_adapter_cli::{
    CgroupControlFile, CgroupV2Fs, ChildEnvPolicy, ChildOutputStream, ChildStdinStream,
    CommandSpec, CommandStdin, ContainmentTier, FakeProcessRunner, GroupKillOutcome,
    GroupProbeStatus, LeaderPollStatus, ManagedChildPort, ProcessControlPort, ProcessError,
    ProcessExit, ProcessOutput, ProcessRunner, SessionEscapeStatus,
};
#[cfg(feature = "adapters")]
use symbiote_adapter_llm::{
    FakeHttpTransport, HttpRequest, HttpResponse, HttpTransport, TransportError,
};
use symbiote_context::{Context, ContextId};
use symbiote_event_log::{DiagnosticTimestamp, EventId, ProducerId};
use symbiote_kernel::{
    CreatedJobSummary, EpochMillis, ExecutionView, JobId, RevisionId, ScopeInstanceId,
};
use symbiote_runtime::{
    ArtifactDigest, ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError,
    BoundedResourceKind, ClockPort, ContextStoreSink, DeterministicEnv, DrainWaitKind,
    DrainWaitPort, EnvError, InMemoryArtifactStore, ManualClock, ManualDrainWait, ManualTempIdPort,
    MonotonicInstant, RecordingSoftLimitObserver, RuntimeEnv, SoftLimitCrossing, SoftLimitObserver,
    StoreError, TempIdPort,
};
use symbiote_scheduler::Ranker;

use crate::fault::Percent;
use crate::rng::{SimRng, SimSeed};

/// Deterministic virtual [`ClockPort`] backed by [`ManualClock`] with zero OS time I/O.
#[derive(Debug, Default)]
pub struct SimClock {
    inner: ManualClock,
}

impl SimClock {
    /// Construct a [`SimClock`] starting at `0 ms` whose [`ClockPort::sleep`]
    /// advances virtual time immediately without blocking.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { inner: ManualClock::new() }
    }

    /// Construct a [`SimClock`] anchored at monotonic `initial` and wall-clock `origin`.
    #[inline]
    #[must_use]
    pub const fn with_origin(initial: MonotonicInstant, origin: EpochMillis) -> Self {
        Self { inner: ManualClock::at_epoch(initial, origin) }
    }

    /// Advance the virtual clock by `duration` and return the updated [`MonotonicInstant`].
    #[inline]
    #[must_use]
    pub fn advance(&self, duration: Duration) -> MonotonicInstant {
        self.inner.advance(duration)
    }
}

impl ClockPort for SimClock {
    #[inline]
    fn now(&self) -> MonotonicInstant {
        self.inner.now()
    }

    #[inline]
    fn now_epoch_millis(&self) -> EpochMillis {
        self.inner.now_epoch_millis()
    }

    #[inline]
    fn sleep(&self, duration: Duration) {
        self.inner.sleep(duration);
    }
}

/// Deterministic virtual [`DrainWaitPort`] backed by [`ManualDrainWait`] that
/// advances virtual time immediately with zero wall-clock sleeps while
/// recording per-[`DrainWaitKind`] wait counts and elapsed virtual duration.
#[derive(Debug, Default)]
pub struct SimDrainWaitPort {
    inner: ManualDrainWait,
}

impl SimDrainWaitPort {
    /// Construct a [`SimDrainWaitPort`] backed by a fresh [`ManualClock`]
    /// starting at `0 ms`.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self { inner: ManualDrainWait::standalone() }
    }

    /// Construct a [`SimDrainWaitPort`] advancing the shared virtual `clock`.
    #[inline]
    #[must_use]
    pub const fn with_clock(clock: Arc<ManualClock>) -> Self {
        Self { inner: ManualDrainWait::new(clock) }
    }

    /// Borrow the shared virtual [`ManualClock`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &Arc<ManualClock> {
        self.inner.clock()
    }

    /// Return the number of [`DrainWaitPort::wait`] invocations observed for `kind`.
    #[inline]
    #[must_use]
    pub fn wait_count(&self, kind: DrainWaitKind) -> u64 {
        self.inner.wait_count(kind)
    }

    /// Return the total number of [`DrainWaitPort::wait`] invocations across all kinds.
    #[inline]
    #[must_use]
    pub fn total_wait_count(&self) -> u64 {
        self.inner.total_wait_count()
    }

    /// Return the cumulative waited milliseconds observed across all waits.
    #[inline]
    #[must_use]
    pub fn total_waited_millis(&self) -> u64 {
        self.inner.total_waited_millis()
    }
}

impl DrainWaitPort for SimDrainWaitPort {
    #[inline]
    fn wait(&self, kind: DrainWaitKind, duration: Duration) {
        self.inner.wait(kind, duration);
    }
}

/// Deterministic virtual [`TempIdPort`] backed by [`ManualTempIdPort`] with
/// zero OS PID, environment, or entropy reads.
#[derive(Debug)]
pub struct SimTempIdPort {
    inner: ManualTempIdPort,
}

impl SimTempIdPort {
    /// Construct a [`SimTempIdPort`] rooted at `temp_dir` with `owner_id`.
    #[inline]
    #[must_use]
    pub fn new(temp_dir: impl Into<PathBuf>, owner_id: NonZeroU32) -> Self {
        Self { inner: ManualTempIdPort::new(temp_dir, owner_id) }
    }

    /// Override the initial sequence number issued by [`TempIdPort::next_seq`].
    #[inline]
    #[must_use]
    pub fn with_initial_seq(self, seq: u64) -> Self {
        Self { inner: self.inner.with_initial_seq(seq) }
    }

    /// Override the deterministic base value used by [`TempIdPort::next_nonce`].
    #[inline]
    #[must_use]
    pub fn with_nonce_base(self, nonce_base: u64) -> Self {
        Self { inner: self.inner.with_nonce_base(nonce_base) }
    }
}

impl TempIdPort for SimTempIdPort {
    #[inline]
    fn temp_dir(&self) -> PathBuf {
        self.inner.temp_dir()
    }

    #[inline]
    fn owner_id(&self) -> NonZeroU32 {
        self.inner.owner_id()
    }

    #[inline]
    fn next_seq(&self) -> u64 {
        self.inner.next_seq()
    }

    #[inline]
    fn next_nonce(&self, attempt: u64) -> u64 {
        self.inner.next_nonce(attempt)
    }
}

/// Deterministic [`RuntimeEnv`] simulator wrapping [`DeterministicEnv`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimEnv {
    inner: DeterministicEnv,
}

impl SimEnv {
    /// Construct a fresh [`SimEnv`] with initial monotonic counters.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { inner: DeterministicEnv::new() }
    }
}

impl RuntimeEnv for SimEnv {
    #[inline]
    fn next_event_id(&mut self, producer: ProducerId) -> Result<EventId, EnvError> {
        self.inner.next_event_id(producer)
    }

    #[inline]
    fn next_job_id(&mut self) -> Result<JobId, EnvError> {
        self.inner.next_job_id()
    }

    #[inline]
    fn next_scope_id(&mut self) -> Result<ScopeInstanceId, EnvError> {
        self.inner.next_scope_id()
    }

    #[inline]
    fn next_revision_id(&mut self) -> Result<RevisionId, EnvError> {
        self.inner.next_revision_id()
    }

    #[inline]
    fn diagnostic_timestamp(&self) -> DiagnosticTimestamp {
        self.inner.diagnostic_timestamp()
    }

    #[inline]
    fn advance_past_state(&mut self, view: &ExecutionView<'_>) {
        self.inner.advance_past_state(view);
    }
}

/// Deterministic fault-injecting [`ContextStoreSink`] enforcing persisted binding parity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimContextStoreSink<Item = String> {
    persisted: BTreeMap<ContextId, Context<Item>>,
    rng: SimRng,
    fault_pct: Percent,
}

impl<Item> SimContextStoreSink<Item> {
    /// Construct a fresh [`SimContextStoreSink`] driven by `seed` and `fault_pct`.
    #[inline]
    #[must_use]
    pub const fn new(seed: SimSeed, fault_pct: Percent) -> Self {
        Self { persisted: BTreeMap::new(), rng: SimRng::new(seed), fault_pct }
    }

    /// Return the number of distinct persisted [`ContextId`] bindings.
    #[inline]
    #[must_use]
    pub fn persisted_count(&self) -> usize {
        self.persisted.len()
    }
}

impl<Item: Clone + PartialEq> ContextStoreSink<Item> for SimContextStoreSink<Item> {
    fn persist_context(
        &mut self,
        id: ContextId,
        context: &Context<Item>,
    ) -> Result<(), StoreError> {
        if self.rng.chance_percent(self.fault_pct.as_u8()) {
            return Err(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
            });
        }
        if self.persisted.contains_key(&id) {
            return Err(StoreError::ContextIntegrity(
                symbiote_runtime::StoreContextIntegrityError::DuplicateContextId(id),
            ));
        }
        if let Some((&existing_id, _)) =
            self.persisted.iter().find(|(_, stored)| *stored == context)
        {
            return Err(StoreError::ContextIntegrity(
                symbiote_runtime::StoreContextIntegrityError::DuplicateContextValue {
                    existing: existing_id,
                },
            ));
        }
        drop(self.persisted.insert(id, context.clone()));
        Ok(())
    }

    fn ensure_persisted(
        &mut self,
        id: ContextId,
        context: &Context<Item>,
    ) -> Result<(), StoreError> {
        match self.persisted.get(&id) {
            Some(existing) if existing == context => Ok(()),
            Some(_) => Err(StoreError::ContextIntegrity(
                symbiote_runtime::StoreContextIntegrityError::ContextMismatch(id),
            )),
            None => Err(StoreError::ContextIntegrity(
                symbiote_runtime::StoreContextIntegrityError::MissingDurableContext(id),
            )),
        }
    }
}

/// Deterministic fault-injecting [`ArtifactStore`] wrapping [`InMemoryArtifactStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimArtifactStore {
    inner: InMemoryArtifactStore,
    rng: SimRng,
    fault_pct: Percent,
}

impl SimArtifactStore {
    /// Construct a fresh [`SimArtifactStore`] driven by `seed` and `fault_pct`.
    #[inline]
    #[must_use]
    pub const fn new(seed: SimSeed, fault_pct: Percent) -> Self {
        Self { inner: InMemoryArtifactStore::new(), rng: SimRng::new(seed), fault_pct }
    }

    /// Override the lookup disposition for `digest` to inject availability faults.
    pub fn set_status_override(&mut self, digest: ArtifactDigest, status: ArtifactStatus) {
        self.inner.set_status_override(digest, status);
    }
}

impl ArtifactStore for SimArtifactStore {
    fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
        if self.rng.chance_percent(self.fault_pct.as_u8()) {
            return Err(ArtifactStoreError::Backend(
                "injected simulated artifact store fault".to_owned(),
            ));
        }
        self.inner.put(bytes)
    }

    #[inline]
    fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
        self.inner.get(digest)
    }
}

/// Deterministic seeded [`Ranker`] that permutes `Job` admission keys by `seed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SimRanker {
    seed: SimSeed,
}

impl SimRanker {
    /// Construct a [`SimRanker`] keyed by `seed`.
    #[inline]
    #[must_use]
    pub const fn new(seed: SimSeed) -> Self {
        Self { seed }
    }
}

impl Ranker for SimRanker {
    type Key = u64;

    #[inline]
    fn rank(&self, job: &CreatedJobSummary) -> Self::Key {
        let mut rng = SimRng::from_u64(self.seed.as_u64() ^ job.job_id.as_u64());
        rng.next_u64()
    }
}

/// Deterministic scripted [`ProcessRunner`] simulator backed by [`FakeProcessRunner`].
#[cfg(feature = "adapters")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimProcessRunner {
    inner: FakeProcessRunner,
}

#[cfg(feature = "adapters")]
impl SimProcessRunner {
    /// Construct an empty [`SimProcessRunner`] with zero scripted outcomes.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { inner: FakeProcessRunner::new() }
    }

    /// Enqueue a scripted [`ProcessOutput`] or [`ProcessError`] outcome.
    pub fn push_result(&mut self, result: Result<ProcessOutput, ProcessError>) {
        match result {
            Ok(output) => self.inner.push_output(output),
            Err(err) => self.inner.push_error(err),
        }
    }

    /// Return all recorded [`CommandSpec`] values in exact call order.
    #[inline]
    #[must_use]
    pub fn recorded(&self) -> &[CommandSpec] {
        self.inner.recorded()
    }
}

#[cfg(feature = "adapters")]
impl ProcessRunner for SimProcessRunner {
    #[inline]
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.inner.run(spec)
    }

    #[inline]
    fn prepare_threaded(&mut self, spec: &CommandSpec) -> Self {
        Self { inner: self.inner.prepare_threaded(spec) }
    }

    #[inline]
    fn prepare_threaded_with(&mut self, spec: &CommandSpec, fallback: Self) -> Self {
        Self { inner: self.inner.prepare_threaded_with(spec, fallback.inner) }
    }
}

/// Deterministic scripted [`HttpTransport`] simulator backed by [`FakeHttpTransport`].
#[cfg(feature = "adapters")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimHttpTransport {
    inner: FakeHttpTransport,
}

#[cfg(feature = "adapters")]
impl SimHttpTransport {
    /// Construct an empty [`SimHttpTransport`] with zero scripted responses.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { inner: FakeHttpTransport::new() }
    }

    /// Enqueue a scripted [`HttpResponse`] or [`TransportError`] outcome.
    pub fn push_result(&mut self, result: Result<HttpResponse, TransportError>) {
        match result {
            Ok(response) => self.inner.push_response(response),
            Err(err) => self.inner.push_error(err),
        }
    }

    /// Return all recorded [`HttpRequest`] values in exact call order.
    #[inline]
    #[must_use]
    pub fn recorded(&self) -> &[HttpRequest] {
        self.inner.recorded()
    }
}

#[cfg(feature = "adapters")]
impl HttpTransport for SimHttpTransport {
    #[inline]
    fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.inner.post_json(request)
    }

    #[inline]
    fn prepare_threaded(&mut self, request: &HttpRequest) -> Self {
        Self { inner: self.inner.prepare_threaded(request) }
    }

    #[inline]
    fn prepare_threaded_with(&mut self, request: &HttpRequest, fallback: Self) -> Self {
        Self { inner: self.inner.prepare_threaded_with(request, fallback.inner) }
    }
}

/// Scripted standard-input plan for one [`SimManagedChild`].
#[cfg(feature = "adapters")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimStdinPlan {
    /// Follow the invoked [`CommandSpec`]: omit stdin when empty, or resolve
    /// cleanly as delivered when non-empty.
    FromSpec,
    /// Resolve standard input with an early-exit [`io::ErrorKind::BrokenPipe`].
    BrokenPipe,
    /// Resolve standard input with a fatal write error.
    WriteError(String),
    /// Fail [`ProcessControlPort::start_stdin`] during handle initialization.
    InitError(String),
}

/// Scripted standard-output or standard-error plan for one [`SimManagedChild`].
#[cfg(feature = "adapters")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimOutputPlan {
    /// Complete cleanly with the given byte buffer.
    Bytes(Vec<u8>),
    /// Fail stream draining with an I/O error detail.
    StreamError(String),
    /// Fail [`ProcessControlPort::start_stdout`] or
    /// [`ProcessControlPort::start_stderr`] during handle initialization.
    InitError(String),
}

/// Closed simulation model of descendant `setsid()` behavior under
/// [`SimChildScript`].
#[cfg(feature = "adapters")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SimSetsidBehavior {
    /// Descendants stay within the spawned child process group.
    #[default]
    SameProcessGroup,
    /// A descendant invokes `setsid()` to leave the original process group.
    EscapesViaSetsid,
}

/// Deterministic fault-injection script for one simulated child process under
/// [`SimProcessControlPort`].
#[cfg(feature = "adapters")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimChildScript {
    /// Queued [`ManagedChildPort::poll_leader_state`] responses.
    pub leader_polls: VecDeque<Result<LeaderPollStatus, String>>,
    /// Queued [`ManagedChildPort::try_wait_exit`] responses.
    pub try_wait_outcomes: VecDeque<Result<Option<ProcessExit>, String>>,
    /// Queued [`ManagedChildPort::kill_process_group`] responses.
    pub group_kill_outcomes: VecDeque<Result<GroupKillOutcome, String>>,
    /// Queued [`ManagedChildPort::kill_direct_child`] responses.
    pub direct_kill_outcomes: VecDeque<Result<(), String>>,
    /// Queued [`ManagedChildPort::probe_group_has_only_zombies`] responses.
    pub zombie_probe_outcomes: VecDeque<Result<bool, String>>,
    /// Queued [`ManagedChildPort::probe_group_stopped`] responses.
    pub group_probe_outcomes: VecDeque<Result<GroupProbeStatus, String>>,
    /// Queued [`ManagedChildPort::probe_reaped_group_absent`] responses.
    pub reaped_absent_outcomes: VecDeque<Result<bool, String>>,
    /// Queued [`ManagedChildPort::finalize_containment`] responses.
    pub finalize_outcomes: VecDeque<Result<(), String>>,
    /// Scripted standard-input setup and delivery behavior.
    pub stdin_plan: SimStdinPlan,
    /// Scripted standard-output setup and capture behavior.
    pub stdout_plan: SimOutputPlan,
    /// Scripted standard-error setup and capture behavior.
    pub stderr_plan: SimOutputPlan,
    /// Enforced [`ContainmentTier`] for this simulated child.
    pub containment_tier: ContainmentTier,
    /// Descendant `setsid()` escape behavior modeled by this child.
    pub setsid_behavior: SimSetsidBehavior,
}

#[cfg(feature = "adapters")]
impl SimChildScript {
    /// Construct a script for a child that immediately exits as an unreaped
    /// zombie and yields `exit`, `stdout`, and `stderr` cleanly.
    #[must_use]
    pub fn completed(
        exit: ProcessExit,
        stdout: impl Into<Vec<u8>>,
        stderr: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            leader_polls: VecDeque::from([Ok(LeaderPollStatus::ExitedUnreaped)]),
            try_wait_outcomes: VecDeque::from([Ok(Some(exit))]),
            group_kill_outcomes: VecDeque::from([Ok(GroupKillOutcome::Signaled)]),
            direct_kill_outcomes: VecDeque::from([Ok(())]),
            zombie_probe_outcomes: VecDeque::new(),
            group_probe_outcomes: VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]),
            reaped_absent_outcomes: VecDeque::from([Ok(true)]),
            finalize_outcomes: VecDeque::new(),
            stdin_plan: SimStdinPlan::FromSpec,
            stdout_plan: SimOutputPlan::Bytes(stdout.into()),
            stderr_plan: SimOutputPlan::Bytes(stderr.into()),
            containment_tier: ContainmentTier::ProcessGroupOnly,
            setsid_behavior: SimSetsidBehavior::SameProcessGroup,
        }
    }

    /// Construct a script for a child that stays running until explicitly
    /// terminated and reaped cleanly with [`ProcessExit::Signaled`].
    #[must_use]
    pub fn running() -> Self {
        Self {
            leader_polls: VecDeque::new(),
            try_wait_outcomes: VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
            group_kill_outcomes: VecDeque::from([Ok(GroupKillOutcome::Signaled)]),
            direct_kill_outcomes: VecDeque::from([Ok(())]),
            zombie_probe_outcomes: VecDeque::new(),
            group_probe_outcomes: VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]),
            reaped_absent_outcomes: VecDeque::from([Ok(true)]),
            finalize_outcomes: VecDeque::new(),
            stdin_plan: SimStdinPlan::FromSpec,
            stdout_plan: SimOutputPlan::Bytes(Vec::new()),
            stderr_plan: SimOutputPlan::Bytes(Vec::new()),
            containment_tier: ContainmentTier::ProcessGroupOnly,
            setsid_behavior: SimSetsidBehavior::SameProcessGroup,
        }
    }

    /// Override the [`ContainmentTier`] enforced for this simulated child.
    #[inline]
    #[must_use]
    pub const fn with_containment_tier(mut self, containment_tier: ContainmentTier) -> Self {
        self.containment_tier = containment_tier;
        self
    }

    /// Configure this simulated child to spawn a `setsid()`-escaping descendant.
    #[inline]
    #[must_use]
    pub const fn with_setsid_escapee(mut self) -> Self {
        self.setsid_behavior = SimSetsidBehavior::EscapesViaSetsid;
        self
    }
}

#[cfg(feature = "adapters")]
#[derive(Debug, Default)]
struct SimProcessControlCounters {
    spawn_count: AtomicUsize,
    group_kill_calls: AtomicUsize,
    direct_kill_calls: AtomicUsize,
    zombie_probe_calls: AtomicUsize,
    group_probe_calls: AtomicUsize,
    reaped_absent_probe_calls: AtomicUsize,
    finalize_calls: AtomicUsize,
    full_containment_kills: AtomicUsize,
    surviving_escaped_descendants: AtomicUsize,
}

/// Deterministic [`ManagedChildPort`] simulator handle spawned by
/// [`SimProcessControlPort`].
///
/// Overrides [`ManagedChildPort::adopt_orphan_on_drop`] to `false` so dropping
/// unconfirmed simulated handles never spawns real-clock background threads, and
/// tracks whether a `setsid()`-escaping descendant survives process-group-only
/// termination versus being terminated cleanly under
/// [`ContainmentTier::FullContainment`].
#[cfg(feature = "adapters")]
#[derive(Debug)]
pub struct SimManagedChild {
    script: SimChildScript,
    counters: Arc<SimProcessControlCounters>,
    escaped_descendant_alive: bool,
}

#[cfg(feature = "adapters")]
impl ManagedChildPort for SimManagedChild {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        self.script
            .leader_polls
            .pop_front()
            .unwrap_or(Ok(LeaderPollStatus::Running))
            .map_err(io::Error::other)
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        self.script.try_wait_outcomes.pop_front().unwrap_or(Ok(None)).map_err(io::Error::other)
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        let _ = self.counters.group_kill_calls.fetch_add(1, AtomicOrdering::AcqRel);
        let outcome = self
            .script
            .group_kill_outcomes
            .pop_front()
            .unwrap_or(Ok(GroupKillOutcome::Signaled))
            .map_err(io::Error::other)?;
        if outcome == GroupKillOutcome::Signaled
            && self.script.containment_tier == ContainmentTier::FullContainment
            && self.escaped_descendant_alive
        {
            self.escaped_descendant_alive = false;
            let _ = self.counters.full_containment_kills.fetch_add(1, AtomicOrdering::AcqRel);
            let _ =
                self.counters.surviving_escaped_descendants.fetch_sub(1, AtomicOrdering::AcqRel);
        }
        Ok(outcome)
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        let _ = self.counters.direct_kill_calls.fetch_add(1, AtomicOrdering::AcqRel);
        self.script.direct_kill_outcomes.pop_front().unwrap_or(Ok(())).map_err(io::Error::other)
    }

    fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
        let _ = self.counters.zombie_probe_calls.fetch_add(1, AtomicOrdering::AcqRel);
        self.script.zombie_probe_outcomes.pop_front().unwrap_or(Ok(false)).map_err(io::Error::other)
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        let _ = self.counters.group_probe_calls.fetch_add(1, AtomicOrdering::AcqRel);
        self.script
            .group_probe_outcomes
            .pop_front()
            .unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
            .map_err(io::Error::other)
    }

    fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
        let _ = self.counters.reaped_absent_probe_calls.fetch_add(1, AtomicOrdering::AcqRel);
        self.script.reaped_absent_outcomes.pop_front().unwrap_or(Ok(true)).map_err(io::Error::other)
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }

    fn containment_tier(&self) -> ContainmentTier {
        self.script.containment_tier
    }

    fn session_escape_status(&self) -> SessionEscapeStatus {
        match self.script.containment_tier {
            ContainmentTier::FullContainment => {
                if self.escaped_descendant_alive {
                    SessionEscapeStatus::EscapeDetected
                } else {
                    SessionEscapeStatus::Contained
                }
            }
            ContainmentTier::ProcessGroupOnly => {
                if self.escaped_descendant_alive {
                    SessionEscapeStatus::EscapeDetected
                } else {
                    SessionEscapeStatus::UnverifiedProcessGroupOnly
                }
            }
        }
    }

    fn finalize_containment(&mut self) -> io::Result<()> {
        let _ = self.counters.finalize_calls.fetch_add(1, AtomicOrdering::AcqRel);
        self.script.finalize_outcomes.pop_front().unwrap_or(Ok(())).map_err(io::Error::other)
    }
}

#[cfg(feature = "adapters")]
#[derive(Debug, Default)]
struct SimProcessControlState {
    queue: VecDeque<Result<SimChildScript, String>>,
    recorded_specs: Vec<CommandSpec>,
    recorded_env_policies: Vec<ChildEnvPolicy>,
}

/// Deterministic [`ProcessControlPort`] simulator for injecting child spawn,
/// signal, permission, probe, reap, containment-tier, `setsid()` escape, and
/// stream-init faults into [`symbiote_adapter_cli::StdProcessRunner`].
///
/// Cloning shares the underlying FIFO child queue, recorded invocations, and
/// counters across all clones so cloned runners consume scripts in strict FIFO
/// order without duplicating queued children.
#[cfg(feature = "adapters")]
#[derive(Debug, Default, Clone)]
pub struct SimProcessControlPort {
    state: Arc<Mutex<SimProcessControlState>>,
    counters: Arc<SimProcessControlCounters>,
    containment_tier: ContainmentTier,
}

#[cfg(feature = "adapters")]
impl SimProcessControlPort {
    /// Construct an empty [`SimProcessControlPort`] with zero scripted children
    /// defaulting to [`ContainmentTier::ProcessGroupOnly`].
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_state(&self) -> MutexGuard<'_, SimProcessControlState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Override the [`ContainmentTier`] advertised by this port.
    #[inline]
    #[must_use]
    pub const fn with_containment_tier(mut self, containment_tier: ContainmentTier) -> Self {
        self.containment_tier = containment_tier;
        self
    }

    /// Enqueue one scripted [`SimChildScript`] to return from the next
    /// [`ProcessControlPort::spawn_child`] call.
    pub fn push_child(&mut self, script: SimChildScript) {
        self.lock_state().queue.push_back(Ok(script));
    }

    /// Enqueue a spawn-time failure to return from the next
    /// [`ProcessControlPort::spawn_child`] call.
    pub fn push_spawn_error(&mut self, detail: impl Into<String>) {
        self.lock_state().queue.push_back(Err(detail.into()));
    }

    /// Return all recorded [`CommandSpec`] invocations in exact spawn order.
    #[must_use]
    pub fn recorded_specs(&self) -> Box<[CommandSpec]> {
        self.lock_state().recorded_specs.clone().into_boxed_slice()
    }

    /// Return all recorded [`ChildEnvPolicy`] values in exact spawn order.
    #[must_use]
    pub fn recorded_env_policies(&self) -> Box<[ChildEnvPolicy]> {
        self.lock_state().recorded_env_policies.clone().into_boxed_slice()
    }

    /// Return the total number of [`ProcessControlPort::spawn_child`] attempts.
    #[inline]
    #[must_use]
    pub fn spawn_count(&self) -> usize {
        self.counters.spawn_count.load(AtomicOrdering::Acquire)
    }

    /// Return the total number of [`ManagedChildPort::kill_process_group`] calls.
    #[inline]
    #[must_use]
    pub fn group_kill_calls(&self) -> usize {
        self.counters.group_kill_calls.load(AtomicOrdering::Acquire)
    }

    /// Return the total number of [`ManagedChildPort::kill_direct_child`] calls.
    #[inline]
    #[must_use]
    pub fn direct_kill_calls(&self) -> usize {
        self.counters.direct_kill_calls.load(AtomicOrdering::Acquire)
    }

    /// Return the total number of [`ManagedChildPort::probe_group_has_only_zombies`] calls.
    #[inline]
    #[must_use]
    pub fn zombie_probe_calls(&self) -> usize {
        self.counters.zombie_probe_calls.load(AtomicOrdering::Acquire)
    }

    /// Return the total number of [`ManagedChildPort::probe_group_stopped`] calls.
    #[inline]
    #[must_use]
    pub fn group_probe_calls(&self) -> usize {
        self.counters.group_probe_calls.load(AtomicOrdering::Acquire)
    }

    /// Return the total number of [`ManagedChildPort::probe_reaped_group_absent`] calls.
    #[inline]
    #[must_use]
    pub fn reaped_absent_probe_calls(&self) -> usize {
        self.counters.reaped_absent_probe_calls.load(AtomicOrdering::Acquire)
    }

    /// Return the total number of [`ManagedChildPort::finalize_containment`] calls.
    #[inline]
    #[must_use]
    pub fn finalize_calls(&self) -> usize {
        self.counters.finalize_calls.load(AtomicOrdering::Acquire)
    }

    /// Return the count of `setsid()`-escaping descendants terminated by
    /// [`ContainmentTier::FullContainment`].
    #[inline]
    #[must_use]
    pub fn full_containment_kills(&self) -> usize {
        self.counters.full_containment_kills.load(AtomicOrdering::Acquire)
    }

    /// Return the number of `setsid()`-escaping descendants still surviving.
    #[inline]
    #[must_use]
    pub fn surviving_escaped_descendants(&self) -> usize {
        self.counters.surviving_escaped_descendants.load(AtomicOrdering::Acquire)
    }
}

#[cfg(feature = "adapters")]
fn start_sim_output(plan: &SimOutputPlan) -> io::Result<Option<ChildOutputStream>> {
    match plan {
        SimOutputPlan::Bytes(bytes) => Ok(Some(ChildOutputStream::ready(bytes.clone()))),
        SimOutputPlan::StreamError(detail) => Ok(Some(ChildOutputStream::ready_error(detail))),
        SimOutputPlan::InitError(detail) => Err(io::Error::other(detail.clone())),
    }
}

#[cfg(feature = "adapters")]
impl ProcessControlPort for SimProcessControlPort {
    type Child = SimManagedChild;

    fn containment_tier(&self) -> ContainmentTier {
        self.containment_tier
    }

    fn spawn_child(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
    ) -> io::Result<Self::Child> {
        let _ = self.counters.spawn_count.fetch_add(1, AtomicOrdering::AcqRel);
        let next = {
            let mut state = self.lock_state();
            state.recorded_specs.push(spec.clone());
            state.recorded_env_policies.push(env_policy.clone());
            state.queue.pop_front()
        }
        .ok_or_else(|| io::Error::other("no scripted child remaining"))?;
        let script = next.map_err(io::Error::other)?;
        let escaped_descendant_alive =
            matches!(script.setsid_behavior, SimSetsidBehavior::EscapesViaSetsid);
        if escaped_descendant_alive {
            let _ =
                self.counters.surviving_escaped_descendants.fetch_add(1, AtomicOrdering::AcqRel);
        }
        Ok(SimManagedChild {
            script,
            counters: Arc::clone(&self.counters),
            escaped_descendant_alive,
        })
    }

    fn start_stdin(
        &mut self,
        child: &mut Self::Child,
        stdin: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        match &child.script.stdin_plan {
            SimStdinPlan::FromSpec => {
                if stdin.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(ChildStdinStream::ready(Ok(()))))
                }
            }
            SimStdinPlan::BrokenPipe => Ok(Some(ChildStdinStream::ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated broken pipe",
            ))))),
            SimStdinPlan::WriteError(detail) => {
                Ok(Some(ChildStdinStream::ready(Err(io::Error::other(detail.clone())))))
            }
            SimStdinPlan::InitError(detail) => Err(io::Error::other(detail.clone())),
        }
    }

    fn start_stdout(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        start_sim_output(&child.script.stdout_plan)
    }

    fn start_stderr(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        start_sim_output(&child.script.stderr_plan)
    }
}

#[cfg(feature = "adapters")]
#[derive(Debug)]
struct SimCgroupV2FsState {
    kill_control_supported: bool,
    leaves: BTreeMap<PathBuf, Vec<NonZeroU32>>,
    kill_writes: usize,
}

/// Deterministic in-memory [`CgroupV2Fs`] simulator modeling Linux delegated
/// cgroup v2 leaf directories, `cgroup.procs` membership (including `setsid()`
/// descendants), atomic `cgroup.kill` subtree teardown, and `EBUSY` cleanup
/// rejection while members remain alive.
#[cfg(feature = "adapters")]
#[derive(Debug, Clone)]
pub struct SimCgroupV2Fs {
    state: Arc<Mutex<SimCgroupV2FsState>>,
}

#[cfg(feature = "adapters")]
impl Default for SimCgroupV2Fs {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "adapters")]
impl SimCgroupV2Fs {
    /// Construct a [`SimCgroupV2Fs`] whose delegated root and leaves expose
    /// both `cgroup.procs` and `cgroup.kill`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SimCgroupV2FsState {
                kill_control_supported: true,
                leaves: BTreeMap::new(),
                kill_writes: 0,
            })),
        }
    }

    /// Construct a [`SimCgroupV2Fs`] simulating a host kernel without
    /// `cgroup.kill` support.
    #[must_use]
    pub fn without_kill_control() -> Self {
        Self {
            state: Arc::new(Mutex::new(SimCgroupV2FsState {
                kill_control_supported: false,
                leaves: BTreeMap::new(),
                kill_writes: 0,
            })),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, SimCgroupV2FsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record an additional descendant PID (such as a `setsid()` grandchild)
    /// inside an existing simulated leaf cgroup directory.
    ///
    /// Returns `true` when `leaf_dir` existed and `pid` was added.
    #[must_use]
    pub fn add_descendant_pid(&self, leaf_dir: &Path, pid: NonZeroU32) -> bool {
        let mut guard = self.lock_state();
        let Some(entries) = guard.leaves.get_mut(leaf_dir) else {
            return false;
        };
        entries.push(pid);
        true
    }

    /// Return the total number of atomic `cgroup.kill` writes executed.
    #[must_use]
    pub fn kill_writes(&self) -> usize {
        self.lock_state().kill_writes
    }

    /// Return the number of active leaf cgroup directories still present.
    #[must_use]
    pub fn leaf_count(&self) -> usize {
        self.lock_state().leaves.len()
    }

    /// Return the total number of live PIDs across all simulated leaf cgroups.
    #[must_use]
    pub fn total_live_pids(&self) -> usize {
        self.lock_state().leaves.values().map(Vec::len).sum()
    }
}

#[cfg(feature = "adapters")]
impl CgroupV2Fs for SimCgroupV2Fs {
    fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        let mut guard = self.lock_state();
        if guard.leaves.contains_key(leaf_dir) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "leaf dir already exists"));
        }
        drop(guard.leaves.insert(leaf_dir.to_path_buf(), Vec::new()));
        Ok(())
    }

    fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        let mut guard = self.lock_state();
        let Some(entries) = guard.leaves.get(leaf_dir) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "leaf dir absent"));
        };
        if !entries.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "cannot remove populated cgroup leaf directory",
            ));
        }
        drop(guard.leaves.remove(leaf_dir));
        Ok(())
    }

    fn control_file_exists(&self, _leaf_dir: &Path, file: CgroupControlFile) -> bool {
        let guard = self.lock_state();
        match file {
            CgroupControlFile::Procs => true,
            CgroupControlFile::Kill => guard.kill_control_supported,
        }
    }

    fn write_control_file(
        &self,
        leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()> {
        let mut guard = self.lock_state();
        let kill_supported = guard.kill_control_supported;
        let Some(entries) = guard.leaves.get_mut(leaf_dir) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "leaf dir absent"));
        };
        match file {
            CgroupControlFile::Procs => {
                let text = core::str::from_utf8(bytes)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                let pid = text
                    .trim()
                    .parse::<NonZeroU32>()
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
                entries.push(pid);
                Ok(())
            }
            CgroupControlFile::Kill => {
                if !kill_supported {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "cgroup.kill unsupported",
                    ));
                }
                entries.clear();
                guard.kill_writes += 1;
                Ok(())
            }
        }
    }

    fn read_control_file(&self, leaf_dir: &Path, file: CgroupControlFile) -> io::Result<String> {
        let guard = self.lock_state();
        match file {
            CgroupControlFile::Procs => {
                let Some(entries) = guard.leaves.get(leaf_dir) else {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "leaf dir absent"));
                };
                Ok(entries.iter().map(|pid| pid.get().to_string()).collect::<Vec<_>>().join("\n"))
            }
            CgroupControlFile::Kill => {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "cgroup.kill is write-only"))
            }
        }
    }
}

/// Deterministic virtual [`SoftLimitObserver`] recording every `1x` soft-limit
/// crossing observed during DST runs without performing real-world I/O.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SimSoftLimitObserver {
    inner: RecordingSoftLimitObserver,
}

impl SimSoftLimitObserver {
    /// Construct an empty [`SimSoftLimitObserver`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { inner: RecordingSoftLimitObserver::new() }
    }

    /// Return `true` when no soft-limit crossings have been observed.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Return the number of distinct bounded resources that crossed their `1x` soft limit.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Look up the highest observed crossing for `resource`, if any.
    #[inline]
    #[must_use]
    pub fn get(&self, resource: BoundedResourceKind) -> Option<SoftLimitCrossing> {
        self.inner.get(resource)
    }

    /// Return all recorded crossings in deterministic [`BoundedResourceKind`] order.
    #[must_use]
    pub fn crossings(&self) -> Vec<SoftLimitCrossing> {
        self.inner.crossings()
    }
}

impl SoftLimitObserver for SimSoftLimitObserver {
    #[inline]
    fn observe_soft_limit(&mut self, crossing: SoftLimitCrossing) {
        self.inner.observe_soft_limit(crossing);
    }
}

#[cfg(test)]
#[path = "../tests/unit/ports.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/ports.rs"]
mod proptests;
