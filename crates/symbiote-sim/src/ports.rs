//! Deterministic simulator port implementations for `symbiote-sim`.
//!
//! Supplies zero-I/O simulation doubles for injectable runtime, scheduler, and
//! adapter port traits so every declared `Port` has an in-tree simulator
//! implementation in `crates/symbiote-sim`.

#[cfg(feature = "adapters")]
use core::num::NonZeroU32;
use core::time::Duration;
use std::collections::BTreeMap;
#[cfg(feature = "adapters")]
use std::collections::VecDeque;
#[cfg(feature = "adapters")]
use std::io;
#[cfg(feature = "adapters")]
use std::path::{Path, PathBuf};
#[cfg(feature = "adapters")]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
#[cfg(feature = "adapters")]
use std::sync::{Arc, Mutex};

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
    ArtifactDigest, ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError, ClockPort,
    ContextStoreSink, DeterministicEnv, EnvError, InMemoryArtifactStore, ManualClock,
    MonotonicInstant, RuntimeEnv, StoreError,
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
            return Err(StoreError::Backend("injected simulated context sink fault".to_owned()));
        }
        if self.persisted.contains_key(&id) {
            return Err(StoreError::Backend(format!(
                "simulated context sink id {id} is already persisted"
            )));
        }
        if let Some((&existing_id, _)) =
            self.persisted.iter().find(|(_, stored)| *stored == context)
        {
            return Err(StoreError::Backend(format!(
                "simulated context sink duplicate context value already persisted under id {existing_id}"
            )));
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
            Some(_) => {
                Err(StoreError::Backend("simulated context sink binding mismatch".to_owned()))
            }
            None => Err(StoreError::Backend("simulated context sink missing binding".to_owned())),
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
        let mut rng = SimRng::from_u64(self.seed.as_u64() ^ job.job_id.into_inner());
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

/// Deterministic [`ProcessControlPort`] simulator for injecting child spawn,
/// signal, permission, probe, reap, containment-tier, `setsid()` escape, and
/// stream-init faults into [`symbiote_adapter_cli::StdProcessRunner`].
#[cfg(feature = "adapters")]
#[derive(Debug, Default, Clone)]
pub struct SimProcessControlPort {
    queue: VecDeque<Result<SimChildScript, String>>,
    recorded_specs: Vec<CommandSpec>,
    recorded_env_policies: Vec<ChildEnvPolicy>,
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
        self.queue.push_back(Ok(script));
    }

    /// Enqueue a spawn-time failure to return from the next
    /// [`ProcessControlPort::spawn_child`] call.
    pub fn push_spawn_error(&mut self, detail: impl Into<String>) {
        self.queue.push_back(Err(detail.into()));
    }

    /// Return all recorded [`CommandSpec`] invocations in exact spawn order.
    #[inline]
    #[must_use]
    pub fn recorded_specs(&self) -> &[CommandSpec] {
        &self.recorded_specs
    }

    /// Return all recorded [`ChildEnvPolicy`] values in exact spawn order.
    #[inline]
    #[must_use]
    pub fn recorded_env_policies(&self) -> &[ChildEnvPolicy] {
        &self.recorded_env_policies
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
        self.recorded_specs.push(spec.clone());
        self.recorded_env_policies.push(env_policy.clone());
        let next = self
            .queue
            .pop_front()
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

    /// Record an additional descendant PID (such as a `setsid()` grandchild)
    /// inside an existing simulated leaf cgroup directory.
    ///
    /// Returns `true` when `leaf_dir` existed and `pid` was added.
    #[must_use]
    pub fn add_descendant_pid(&self, leaf_dir: &Path, pid: NonZeroU32) -> bool {
        self.state.lock().is_ok_and(|mut guard| {
            let Some(entries) = guard.leaves.get_mut(leaf_dir) else {
                return false;
            };
            entries.push(pid);
            true
        })
    }

    /// Return the total number of atomic `cgroup.kill` writes executed.
    #[must_use]
    pub fn kill_writes(&self) -> usize {
        self.state.lock().map_or(0, |guard| guard.kill_writes)
    }

    /// Return the number of active leaf cgroup directories still present.
    #[must_use]
    pub fn leaf_count(&self) -> usize {
        self.state.lock().map_or(0, |guard| guard.leaves.len())
    }

    /// Return the total number of live PIDs across all simulated leaf cgroups.
    #[must_use]
    pub fn total_live_pids(&self) -> usize {
        self.state.lock().map_or(0, |guard| guard.leaves.values().map(Vec::len).sum())
    }
}

#[cfg(feature = "adapters")]
impl CgroupV2Fs for SimCgroupV2Fs {
    fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| io::Error::other("simulated cgroup fs lock poisoned"))?;
        if guard.leaves.contains_key(leaf_dir) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "leaf dir already exists"));
        }
        drop(guard.leaves.insert(leaf_dir.to_path_buf(), Vec::new()));
        Ok(())
    }

    fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| io::Error::other("simulated cgroup fs lock poisoned"))?;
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
        self.state.lock().is_ok_and(|guard| match file {
            CgroupControlFile::Procs => true,
            CgroupControlFile::Kill => guard.kill_control_supported,
        })
    }

    fn write_control_file(
        &self,
        leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| io::Error::other("simulated cgroup fs lock poisoned"))?;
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
        let guard =
            self.state.lock().map_err(|_| io::Error::other("simulated cgroup fs lock poisoned"))?;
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

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use symbiote_atlas::{composite_step, sequence};
    use symbiote_context::{Context, ContextId};
    use symbiote_event_log::{CausalDepth, EventId, ProducerId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, CreatedJobSummary, EpochMillis, ExecutionState, JobId,
        ROOT_SCOPE_ID, RevisionId, ScopeInstanceId, SessionId,
    };
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{
        ArtifactLookup, ArtifactStatus, ArtifactStore as _, ClockPort as _, ContextStoreSink as _,
        MonotonicInstant, RuntimeEnv as _, StoreError,
    };
    use symbiote_scheduler::Ranker as _;

    use super::{SimArtifactStore, SimClock, SimContextStoreSink, SimEnv, SimRanker};
    use crate::fault::Percent;
    use crate::rng::{SimRng, SimSeed};

    fn sample_job(job_id: JobId) -> CreatedJobSummary {
        CreatedJobSummary {
            job_id,
            scope: ROOT_SCOPE_ID,
            revision: RevisionId::const_new::<1>(),
            transition: TransitionId::const_new::<1>(),
            capability: CapabilityId::const_new::<1>(),
            causal_depth: CausalDepth::ZERO,
        }
    }

    fn build_non_empty_state(
        event_seq: u64,
        job_id: JobId,
        child_scope: ScopeInstanceId,
    ) -> Result<ExecutionState, String> {
        let inner = sequence(vec![CapabilityId::const_new::<2>()])
            .map_err(|err| format!("valid inner workflow: {err}"))?;
        let wf = composite_step(inner).map_err(|err| format!("valid composite workflow: {err}"))?;
        let ev_start =
            EventId::try_new(1, event_seq).map_err(|err| format!("valid start event: {err}"))?;
        let ev_enter = EventId::try_new(1, event_seq + 1)
            .map_err(|err| format!("valid enter event: {err}"))?;
        let ev_job =
            EventId::try_new(1, event_seq + 2).map_err(|err| format!("valid job event: {err}"))?;
        let mut state = ExecutionState::new();
        drop(
            state
                .apply(Proposal::new(
                    ev_start,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .map_err(|err| format!("start session: {err}"))?,
        );
        drop(
            state
                .apply(Proposal::new(
                    ev_enter,
                    Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                        entry_context_id: ContextId::const_new::<1>(),
                    },
                ))
                .map_err(|err| format!("enter composite: {err}"))?,
        );
        drop(
            state
                .apply(Proposal::new(
                    ev_job,
                    Command::CreateJob {
                        scope: child_scope,
                        job: job_id,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                ))
                .map_err(|err| format!("create job: {err}"))?,
        );
        Ok(state)
    }

    mod sim_clock {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn initializes_monotonic_and_epoch_timestamps_at_zero() {
                let clock = SimClock::new();
                assert_eq!(clock.now(), MonotonicInstant::ZERO);
                assert_eq!(clock.now_epoch_millis(), EpochMillis::ZERO);
                assert_eq!(SimClock::default().now(), MonotonicInstant::ZERO);
            }
        }

        mod with_origin {
            use super::*;

            #[test]
            fn anchors_initial_monotonic_and_wall_clock_origin() {
                let clock = SimClock::with_origin(
                    MonotonicInstant::from_millis(10),
                    EpochMillis::from_millis(1_000),
                );
                assert_eq!(clock.now(), MonotonicInstant::from_millis(10));
                assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(1_010));
            }
        }

        mod advance {
            use super::*;

            #[test]
            fn advances_virtual_monotonic_time_and_returns_updated_instant() {
                let clock = SimClock::with_origin(
                    MonotonicInstant::from_millis(10),
                    EpochMillis::from_millis(1_000),
                );
                let after = clock.advance(Duration::from_millis(15));
                assert_eq!(after, MonotonicInstant::from_millis(25));
                assert_eq!(clock.now(), MonotonicInstant::from_millis(25));
            }
        }

        mod clock_port {
            use super::*;

            mod now {
                use super::*;

                #[test]
                fn returns_current_monotonic_instant() {
                    let clock = SimClock::with_origin(
                        MonotonicInstant::from_millis(42),
                        EpochMillis::from_millis(500),
                    );
                    assert_eq!(clock.now(), MonotonicInstant::from_millis(42));
                    let _ = clock.advance(Duration::from_millis(8));
                    assert_eq!(clock.now(), MonotonicInstant::from_millis(50));
                }
            }

            mod now_epoch_millis {
                use super::*;

                #[test]
                fn adds_wall_clock_origin_to_monotonic_instant() {
                    let clock = SimClock::with_origin(
                        MonotonicInstant::from_millis(10),
                        EpochMillis::from_millis(1_000),
                    );
                    assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(1_010));
                    let _ = clock.advance(Duration::from_millis(40));
                    assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(1_050));
                }
            }

            mod sleep {
                use super::*;

                #[test]
                fn advances_virtual_clock_immediately_without_blocking() {
                    let clock = SimClock::new();
                    clock.sleep(Duration::from_millis(25));
                    assert_eq!(clock.now(), MonotonicInstant::from_millis(25));
                    assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(25));
                }
            }
        }
    }

    mod sim_env {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn constructs_default_env_starting_at_initial_counters() {
                let mut env = SimEnv::new();
                assert_eq!(env, SimEnv::default());
                assert_eq!(env.next_job_id(), Ok(JobId::const_new::<1>()));
            }
        }

        mod runtime_env {
            use super::*;

            mod next_event_id {
                use super::*;

                #[test]
                fn allocates_strictly_increasing_event_ids_per_producer() -> Result<(), String> {
                    let mut env = SimEnv::new();
                    let primary = ProducerId::const_new::<7>();
                    let secondary = ProducerId::const_new::<2>();
                    let primary_first =
                        EventId::try_new(7, 1).map_err(|err| format!("event 7:1: {err}"))?;
                    let primary_second =
                        EventId::try_new(7, 2).map_err(|err| format!("event 7:2: {err}"))?;
                    let secondary_first =
                        EventId::try_new(2, 1).map_err(|err| format!("event 2:1: {err}"))?;
                    assert_eq!(env.next_event_id(primary), Ok(primary_first));
                    assert_eq!(env.next_event_id(primary), Ok(primary_second));
                    assert_eq!(env.next_event_id(secondary), Ok(secondary_first));
                    Ok(())
                }
            }

            mod next_job_id {
                use super::*;

                #[test]
                fn allocates_strictly_increasing_job_ids() {
                    let mut env = SimEnv::new();
                    assert_eq!(env.next_job_id(), Ok(JobId::const_new::<1>()));
                    assert_eq!(env.next_job_id(), Ok(JobId::const_new::<2>()));
                }
            }

            mod next_scope_id {
                use super::*;

                #[test]
                fn allocates_strictly_increasing_scope_ids() {
                    let mut env = SimEnv::new();
                    assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<2>()));
                    assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<3>()));
                }
            }

            mod next_revision_id {
                use super::*;

                #[test]
                fn allocates_strictly_increasing_revision_ids() {
                    let mut env = SimEnv::new();
                    assert_eq!(env.next_revision_id(), Ok(RevisionId::const_new::<2>()));
                    assert_eq!(env.next_revision_id(), Ok(RevisionId::const_new::<3>()));
                }
            }

            mod diagnostic_timestamp {
                use super::*;

                #[test]
                fn advances_only_when_allocations_occur() {
                    let mut env = SimEnv::new();
                    let t0 = env.diagnostic_timestamp();
                    assert_eq!(env.diagnostic_timestamp(), t0);
                    assert_eq!(env.next_job_id(), Ok(JobId::const_new::<1>()));
                    assert!(env.diagnostic_timestamp() > t0);
                }
            }

            mod advance_past_state {
                use super::*;

                #[test]
                fn advances_counters_strictly_past_replayed_identifiers() -> Result<(), String> {
                    let state = build_non_empty_state(
                        7,
                        JobId::const_new::<12>(),
                        ScopeInstanceId::const_new::<5>(),
                    )?;
                    let mut env = SimEnv::new();
                    env.advance_past_state(&state.view());
                    let expected_ev =
                        EventId::try_new(1, 10).map_err(|err| format!("expected event: {err}"))?;
                    assert_eq!(env.next_job_id(), Ok(JobId::const_new::<13>()));
                    assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<6>()));
                    assert_eq!(env.next_event_id(ProducerId::const_new::<1>()), Ok(expected_ev));
                    Ok(())
                }
            }
        }
    }

    mod sim_context_store_sink {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn constructs_empty_sink_with_configured_seed_and_fault_rate() -> Result<(), String> {
                let sink = SimContextStoreSink::<String>::new(SimSeed::new(7), Percent::ZERO);
                assert_eq!(sink.persisted_count(), 0);
                let mut faulty =
                    SimContextStoreSink::<String>::new(SimSeed::new(7), Percent::HUNDRED);
                let ctx = Context::try_new(vec!["x".to_owned()])
                    .map_err(|err| format!("valid ctx: {err}"))?;
                assert!(matches!(
                    faulty.persist_context(ContextId::const_new::<1>(), &ctx),
                    Err(StoreError::Backend(_))
                ));
                let half =
                    Percent::try_new(50).map_err(|err| format!("valid 50% fault rate: {err}"))?;
                let mut seeded = SimContextStoreSink::new(SimSeed::new(19), half);
                let mut expected_rng = SimRng::new(SimSeed::new(19));
                let mut expected_count = 0usize;
                for offset in 1u64..=8 {
                    let id =
                        ContextId::try_new(offset).map_err(|err| format!("valid id: {err}"))?;
                    let item_ctx = Context::try_new(vec![format!("new-{offset}")])
                        .map_err(|err| format!("valid ctx: {err}"))?;
                    let should_fail = expected_rng.chance_percent(50);
                    assert_eq!(seeded.persist_context(id, &item_ctx).is_err(), should_fail);
                    if !should_fail {
                        expected_count += 1;
                    }
                }
                assert_eq!(seeded.persisted_count(), expected_count);
                Ok(())
            }
        }

        mod persisted_count {
            use super::*;

            #[test]
            fn tracks_distinct_persisted_bindings() -> Result<(), String> {
                let ctx_a = Context::try_new(vec!["a".to_owned()])
                    .map_err(|err| format!("valid ctx a: {err}"))?;
                let ctx_b = Context::try_new(vec!["b".to_owned()])
                    .map_err(|err| format!("valid ctx b: {err}"))?;
                let mut sink = SimContextStoreSink::new(SimSeed::new(7), Percent::ZERO);
                assert_eq!(sink.persisted_count(), 0);
                assert_eq!(sink.persist_context(ContextId::const_new::<1>(), &ctx_a), Ok(()));
                assert_eq!(sink.persisted_count(), 1);
                assert_eq!(sink.persist_context(ContextId::const_new::<2>(), &ctx_b), Ok(()));
                assert_eq!(sink.persisted_count(), 2);
                Ok(())
            }
        }

        mod context_store_sink {
            use super::*;

            mod persist_context {
                use super::*;

                #[test]
                fn rejects_reused_ids_duplicate_values_and_seeded_faults() -> Result<(), String> {
                    let ctx_a = Context::try_new(vec!["a".to_owned()])
                        .map_err(|err| format!("valid ctx a: {err}"))?;
                    let ctx_b = Context::try_new(vec!["b".to_owned()])
                        .map_err(|err| format!("valid ctx b: {err}"))?;
                    let id_1 = ContextId::const_new::<1>();
                    let id_2 = ContextId::const_new::<2>();
                    let id_3 = ContextId::const_new::<3>();

                    let mut sink = SimContextStoreSink::new(SimSeed::new(7), Percent::ZERO);
                    assert_eq!(sink.persist_context(id_1, &ctx_a), Ok(()));
                    // Repeated persistence of same id is rejected.
                    assert!(matches!(
                        sink.persist_context(id_1, &ctx_a),
                        Err(StoreError::Backend(_))
                    ));
                    assert!(matches!(
                        sink.persist_context(id_1, &ctx_b),
                        Err(StoreError::Backend(_))
                    ));
                    // Duplicate value under a distinct id is rejected.
                    assert!(matches!(
                        sink.persist_context(id_2, &ctx_a),
                        Err(StoreError::Backend(_))
                    ));
                    // Distinct value under distinct id succeeds (exercises non-matching scan arm).
                    assert_eq!(sink.persist_context(id_2, &ctx_b), Ok(()));
                    assert!(matches!(
                        sink.persist_context(id_3, &ctx_b),
                        Err(StoreError::Backend(_))
                    ));
                    assert_eq!(sink.persisted_count(), 2);
                    assert_eq!(sink.ensure_persisted(id_1, &ctx_a), Ok(()));
                    assert_eq!(sink.ensure_persisted(id_2, &ctx_b), Ok(()));

                    // Intermediate fault rate follows exact seeded RNG outcomes.
                    let half =
                        Percent::try_new(50).map_err(|err| format!("valid 50% rate: {err}"))?;
                    let mut seeded = SimContextStoreSink::new(SimSeed::new(19), half);
                    let mut rng = SimRng::new(SimSeed::new(19));
                    for offset in 10u64..18 {
                        let id =
                            ContextId::try_new(offset).map_err(|err| format!("valid id: {err}"))?;
                        let ctx = Context::try_new(vec![format!("item-{offset}")])
                            .map_err(|err| format!("valid ctx: {err}"))?;
                        assert_eq!(
                            seeded.persist_context(id, &ctx).is_err(),
                            rng.chance_percent(50)
                        );
                    }
                    Ok(())
                }
            }

            mod ensure_persisted {
                use super::*;

                #[test]
                fn accepts_exact_bindings_and_rejects_missing_or_mismatched() -> Result<(), String>
                {
                    let ctx_a = Context::try_new(vec!["a".to_owned()])
                        .map_err(|err| format!("valid ctx a: {err}"))?;
                    let ctx_b = Context::try_new(vec!["b".to_owned()])
                        .map_err(|err| format!("valid ctx b: {err}"))?;
                    let id_1 = ContextId::const_new::<1>();
                    let id_2 = ContextId::const_new::<2>();

                    let mut sink = SimContextStoreSink::new(SimSeed::new(7), Percent::ZERO);
                    assert!(matches!(
                        sink.ensure_persisted(id_1, &ctx_a),
                        Err(StoreError::Backend(_))
                    ));
                    assert_eq!(sink.persist_context(id_1, &ctx_a), Ok(()));
                    assert_eq!(sink.ensure_persisted(id_1, &ctx_a), Ok(()));
                    assert!(matches!(
                        sink.ensure_persisted(id_1, &ctx_b),
                        Err(StoreError::Backend(_))
                    ));
                    assert!(matches!(
                        sink.ensure_persisted(id_2, &ctx_a),
                        Err(StoreError::Backend(_))
                    ));
                    Ok(())
                }
            }
        }
    }

    mod sim_artifact_store {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn constructs_empty_store_with_configured_seed_and_fault_rate() -> Result<(), String> {
                let mut clean = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
                assert!(clean.put(b"ok").is_ok());
                let mut faulty = SimArtifactStore::new(SimSeed::new(11), Percent::HUNDRED);
                assert!(faulty.put(b"fail").is_err());
                let half =
                    Percent::try_new(50).map_err(|err| format!("valid 50% fault rate: {err}"))?;
                let mut seeded = SimArtifactStore::new(SimSeed::new(23), half);
                let mut expected_rng = SimRng::new(SimSeed::new(23));
                for step in 0u8..8 {
                    let should_fail = expected_rng.chance_percent(50);
                    let outcome = seeded.put(&[step]);
                    assert_eq!(outcome.is_err(), should_fail);
                    if let Ok(digest) = outcome {
                        assert_eq!(seeded.get(&digest), ArtifactLookup::Available(vec![step]));
                    }
                }
                Ok(())
            }
        }

        mod set_status_override {
            use super::*;

            #[test]
            fn overrides_lookup_disposition_for_stored_digest() -> Result<(), String> {
                let mut store = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
                let digest = store.put(b"payload").map_err(|err| format!("put failed: {err}"))?;
                store.set_status_override(digest.clone(), ArtifactStatus::Redacted);
                assert_eq!(
                    store.get(&digest),
                    ArtifactLookup::Unavailable(ArtifactStatus::Redacted)
                );
                Ok(())
            }
        }

        mod artifact_store {
            use super::*;

            mod put {
                use super::*;

                #[test]
                fn persists_payloads_and_injects_seeded_intermediate_faults() -> Result<(), String>
                {
                    let mut store = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
                    let digest =
                        store.put(b"payload").map_err(|err| format!("put failed: {err}"))?;
                    assert_eq!(store.get(&digest), ArtifactLookup::Available(b"payload".to_vec()));

                    let half =
                        Percent::try_new(50).map_err(|err| format!("valid 50% rate: {err}"))?;
                    let mut seeded = SimArtifactStore::new(SimSeed::new(23), half);
                    let mut rng = SimRng::new(SimSeed::new(23));
                    for step in 0u8..8 {
                        let expected_fail = rng.chance_percent(50);
                        let outcome = seeded.put(&[step]);
                        assert_eq!(outcome.is_err(), expected_fail);
                        if let Ok(d) = outcome {
                            assert_eq!(seeded.get(&d), ArtifactLookup::Available(vec![step]));
                        }
                    }
                    Ok(())
                }
            }

            mod get {
                use super::*;

                #[test]
                fn returns_available_bytes_or_unavailable_for_missing_digest() -> Result<(), String>
                {
                    let mut store = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
                    let digest =
                        store.put(b"payload").map_err(|err| format!("put failed: {err}"))?;
                    assert_eq!(store.get(&digest), ArtifactLookup::Available(b"payload".to_vec()));
                    let other_store = SimArtifactStore::new(SimSeed::new(12), Percent::ZERO);
                    assert_eq!(
                        other_store.get(&digest),
                        ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                    );
                    Ok(())
                }
            }
        }
    }

    mod sim_ranker {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn stores_distinct_seeds_for_ranking() {
                let a = SimRanker::new(SimSeed::new(99));
                let b = SimRanker::new(SimSeed::new(99));
                let c = SimRanker::new(SimSeed::new(100));
                assert_eq!(a, b);
                assert_ne!(a, c);
            }
        }

        mod ranker {
            use super::*;

            mod rank {
                use super::*;

                #[test]
                fn varies_across_distinct_jobs_and_seeds_while_remaining_deterministic() {
                    let job_a = sample_job(JobId::const_new::<42>());
                    let job_b = sample_job(JobId::const_new::<43>());
                    let r1 = SimRanker::new(SimSeed::new(99));
                    let r2 = SimRanker::new(SimSeed::new(99));
                    let r3 = SimRanker::new(SimSeed::new(100));
                    assert_eq!(r1.rank(&job_a), r2.rank(&job_a));
                    assert_ne!(r1.rank(&job_a), r3.rank(&job_a));
                    assert_ne!(r1.rank(&job_a), r1.rank(&job_b));
                    assert_ne!(r1.rank(&job_a), 99);
                }
            }
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_process_runner {
        use symbiote_adapter_cli::{
            CommandArgs, CommandSpec, CommandStdin, ProcessError, ProcessExit, ProcessOutput,
            ProcessRunner as _, ProgramName,
        };

        use super::super::SimProcessRunner;

        fn sample_spec(name: &str) -> Result<CommandSpec, String> {
            let program =
                ProgramName::try_new(name).map_err(|err| format!("valid program {name}: {err}"))?;
            Ok(CommandSpec {
                program,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            })
        }

        mod new {
            use super::*;

            #[test]
            fn constructs_empty_runner_with_no_recorded_commands() -> Result<(), String> {
                let mut runner = SimProcessRunner::new();
                assert_eq!(runner, SimProcessRunner::default());
                assert_eq!(runner.recorded(), []);
                let spec = sample_spec("codex")?;
                assert_eq!(runner.run(&spec), Err(ProcessError::NoScriptedResponse));
                Ok(())
            }
        }

        mod push_result {
            use super::*;

            #[test]
            fn enqueues_both_output_and_error_variants_in_fifo_order() -> Result<(), String> {
                let spec = sample_spec("codex")?;
                let out = ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new());
                let err = ProcessError::IoFailed("boom".to_owned());

                let mut runner = SimProcessRunner::new();
                runner.push_result(Ok(out.clone()));
                runner.push_result(Err(err.clone()));
                assert_eq!(runner.run(&spec), Ok(out));
                assert_eq!(runner.run(&spec), Err(err));
                Ok(())
            }
        }

        mod recorded {
            use super::*;

            #[test]
            fn returns_executed_command_specs_in_call_order() -> Result<(), String> {
                let spec_a = sample_spec("codex")?;
                let spec_b = sample_spec("agy")?;
                let mut runner = SimProcessRunner::new();
                assert_eq!(runner.recorded(), []);
                drop(runner.run(&spec_a));
                drop(runner.run(&spec_b));
                assert_eq!(runner.recorded(), &[spec_a, spec_b]);
                Ok(())
            }
        }

        mod process_runner {
            use super::*;

            mod run {
                use super::*;

                #[test]
                fn replays_scripted_outcomes_and_records_specs() -> Result<(), String> {
                    let spec = sample_spec("codex")?;
                    let out =
                        ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new());
                    let mut runner = SimProcessRunner::new();
                    runner.push_result(Ok(out.clone()));
                    runner.push_result(Err(ProcessError::IoFailed("boom".to_owned())));
                    assert_eq!(runner.run(&spec), Ok(out));
                    assert_eq!(runner.run(&spec), Err(ProcessError::IoFailed("boom".to_owned())));
                    assert_eq!(runner.recorded(), &[spec.clone(), spec]);
                    Ok(())
                }
            }

            mod prepare_threaded {
                use super::*;

                #[test]
                fn advances_shared_queue_and_records_on_parent() -> Result<(), String> {
                    let spec_a = sample_spec("codex")?;
                    let spec_b = sample_spec("agy")?;
                    let out =
                        ProcessOutput::new(ProcessExit::SUCCESS, "first".to_owned(), String::new());
                    let err = ProcessError::IoFailed("second".to_owned());

                    let mut parent = SimProcessRunner::new();
                    parent.push_result(Ok(out.clone()));
                    parent.push_result(Err(err.clone()));

                    let mut worker_a = parent.prepare_threaded(&spec_a);
                    let mut worker_b = parent.prepare_threaded(&spec_b);
                    assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                    assert_eq!(worker_a.run(&spec_a), Ok(out));
                    assert_eq!(worker_b.run(&spec_b), Err(err));
                    Ok(())
                }
            }

            mod prepare_threaded_with {
                use super::*;

                #[test]
                fn advances_shared_queue_and_records_on_parent_ignoring_fallback()
                -> Result<(), String> {
                    let spec_a = sample_spec("codex")?;
                    let spec_b = sample_spec("agy")?;
                    let out =
                        ProcessOutput::new(ProcessExit::SUCCESS, "first".to_owned(), String::new());
                    let err = ProcessError::IoFailed("second".to_owned());

                    let mut parent = SimProcessRunner::new();
                    parent.push_result(Ok(out.clone()));
                    parent.push_result(Err(err.clone()));

                    let mut worker_a =
                        parent.prepare_threaded_with(&spec_a, SimProcessRunner::new());
                    let mut worker_b =
                        parent.prepare_threaded_with(&spec_b, SimProcessRunner::new());
                    assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                    assert_eq!(worker_a.run(&spec_a), Ok(out));
                    assert_eq!(worker_b.run(&spec_b), Err(err));
                    Ok(())
                }
            }
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_http_transport {
        use symbiote_adapter_llm::{
            EndpointUrl, HttpBody, HttpHeaders, HttpRequest, HttpResponse, HttpStatusCode,
            HttpTransport as _, TimeoutSecs, TransportError,
        };

        use super::super::SimHttpTransport;

        fn sample_request(body_text: &str) -> Result<HttpRequest, String> {
            let url = EndpointUrl::try_new("https://api.example.test/v1/responses".to_owned())
                .map_err(|err| format!("valid url: {err}"))?;
            let body = HttpBody::try_new(body_text.to_owned())
                .map_err(|err| format!("valid body: {err}"))?;
            Ok(HttpRequest {
                url,
                headers: HttpHeaders::empty(),
                body,
                timeout_secs: TimeoutSecs::const_new::<30>(),
            })
        }

        mod new {
            use super::*;

            #[test]
            fn constructs_empty_transport_with_no_recorded_requests() -> Result<(), String> {
                let mut transport = SimHttpTransport::new();
                assert_eq!(transport, SimHttpTransport::default());
                assert_eq!(transport.recorded(), []);
                let req = sample_request("{\"ok\":true}")?;
                assert_eq!(transport.post_json(&req), Err(TransportError::NoScriptedResponse));
                Ok(())
            }
        }

        mod push_result {
            use super::*;

            #[test]
            fn enqueues_both_response_and_error_variants_in_fifo_order() -> Result<(), String> {
                let req = sample_request("{\"ok\":true}")?;
                let resp =
                    HttpResponse { status_code: HttpStatusCode::OK, body: "done".to_owned() };
                let err = TransportError::IoFailed("drop".to_owned());

                let mut transport = SimHttpTransport::new();
                transport.push_result(Ok(resp.clone()));
                transport.push_result(Err(err.clone()));
                assert_eq!(transport.post_json(&req), Ok(resp));
                assert_eq!(transport.post_json(&req), Err(err));
                Ok(())
            }
        }

        mod recorded {
            use super::*;

            #[test]
            fn returns_sent_requests_in_call_order() -> Result<(), String> {
                let req_a = sample_request("{\"req\":1}")?;
                let req_b = sample_request("{\"req\":2}")?;
                let mut transport = SimHttpTransport::new();
                assert_eq!(transport.recorded(), []);
                drop(transport.post_json(&req_a));
                drop(transport.post_json(&req_b));
                assert_eq!(transport.recorded(), &[req_a, req_b]);
                Ok(())
            }
        }

        mod http_transport {
            use super::*;

            mod post_json {
                use super::*;

                #[test]
                fn replays_scripted_responses_and_errors_and_records_requests() -> Result<(), String>
                {
                    let req = sample_request("{\"ok\":true}")?;
                    let resp =
                        HttpResponse { status_code: HttpStatusCode::OK, body: "done".to_owned() };
                    let mut transport = SimHttpTransport::new();
                    transport.push_result(Ok(resp.clone()));
                    transport.push_result(Err(TransportError::IoFailed("drop".to_owned())));
                    assert_eq!(transport.post_json(&req), Ok(resp));
                    assert_eq!(
                        transport.post_json(&req),
                        Err(TransportError::IoFailed("drop".to_owned()))
                    );
                    assert_eq!(transport.recorded(), &[req.clone(), req]);
                    Ok(())
                }
            }

            mod prepare_threaded {
                use super::*;

                #[test]
                fn advances_shared_queue_and_records_on_parent() -> Result<(), String> {
                    let req_a = sample_request("{\"req\":1}")?;
                    let req_b = sample_request("{\"req\":2}")?;
                    let resp =
                        HttpResponse { status_code: HttpStatusCode::OK, body: "first".to_owned() };
                    let err = TransportError::IoFailed("second".to_owned());

                    let mut parent = SimHttpTransport::new();
                    parent.push_result(Ok(resp.clone()));
                    parent.push_result(Err(err.clone()));

                    let mut worker_a = parent.prepare_threaded(&req_a);
                    let mut worker_b = parent.prepare_threaded(&req_b);
                    assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                    assert_eq!(worker_a.post_json(&req_a), Ok(resp));
                    assert_eq!(worker_b.post_json(&req_b), Err(err));
                    Ok(())
                }
            }

            mod prepare_threaded_with {
                use super::*;

                #[test]
                fn advances_shared_queue_and_records_on_parent_ignoring_fallback()
                -> Result<(), String> {
                    let req_a = sample_request("{\"req\":1}")?;
                    let req_b = sample_request("{\"req\":2}")?;
                    let resp =
                        HttpResponse { status_code: HttpStatusCode::OK, body: "first".to_owned() };
                    let err = TransportError::IoFailed("second".to_owned());

                    let mut parent = SimHttpTransport::new();
                    parent.push_result(Ok(resp.clone()));
                    parent.push_result(Err(err.clone()));

                    let mut worker_a =
                        parent.prepare_threaded_with(&req_a, SimHttpTransport::new());
                    let mut worker_b =
                        parent.prepare_threaded_with(&req_b, SimHttpTransport::new());
                    assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                    assert_eq!(worker_a.post_json(&req_a), Ok(resp));
                    assert_eq!(worker_b.post_json(&req_b), Err(err));
                    Ok(())
                }
            }
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_child_script {
        use symbiote_adapter_cli::{
            GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, ProcessExit,
        };

        use super::super::{SimChildScript, SimOutputPlan, SimStdinPlan};

        #[test]
        fn completed_and_running_builders_populate_expected_defaults() {
            let done =
                SimChildScript::completed(ProcessExit::SUCCESS, b"out".to_vec(), b"err".to_vec());
            assert_eq!(done.leader_polls.front(), Some(&Ok(LeaderPollStatus::ExitedUnreaped)));
            assert_eq!(done.try_wait_outcomes.front(), Some(&Ok(Some(ProcessExit::SUCCESS))));
            assert_eq!(done.group_kill_outcomes.front(), Some(&Ok(GroupKillOutcome::Signaled)));
            assert_eq!(done.direct_kill_outcomes.front(), Some(&Ok(())));
            assert_eq!(
                done.group_probe_outcomes.front(),
                Some(&Ok(GroupProbeStatus::NoLiveMembers))
            );
            assert_eq!(done.reaped_absent_outcomes.front(), Some(&Ok(true)));
            assert_eq!(done.stdin_plan, SimStdinPlan::FromSpec);
            assert_eq!(done.stdout_plan, SimOutputPlan::Bytes(b"out".to_vec()));
            assert_eq!(done.stderr_plan, SimOutputPlan::Bytes(b"err".to_vec()));

            let running = SimChildScript::running();
            assert!(running.leader_polls.is_empty());
            assert_eq!(running.try_wait_outcomes.front(), Some(&Ok(Some(ProcessExit::Signaled))));
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_managed_child {
        use std::collections::VecDeque;

        use symbiote_adapter_cli::{
            ChildEnvPolicy, CommandArgs, CommandSpec, CommandStdin, GroupKillOutcome,
            GroupProbeStatus, LeaderPollStatus, ManagedChildPort as _, ProcessControlPort as _,
            ProcessExit, ProgramName,
        };

        use super::super::{SimChildScript, SimProcessControlPort};

        #[test]
        fn replays_scripted_faults_and_disables_orphan_adoption_on_drop() -> Result<(), String> {
            let mut control = SimProcessControlPort::new();
            let mut script = SimChildScript::running();
            script.leader_polls =
                VecDeque::from([Ok(LeaderPollStatus::Running), Err("poll err".to_owned())]);
            script.try_wait_outcomes = VecDeque::from([
                Ok(None),
                Ok(Some(ProcessExit::Signaled)),
                Err("reap err".to_owned()),
            ]);
            script.group_kill_outcomes = VecDeque::from([
                Ok(GroupKillOutcome::PermissionDenied),
                Err("gkill err".to_owned()),
            ]);
            script.direct_kill_outcomes = VecDeque::from([Ok(()), Err("dkill err".to_owned())]);
            script.zombie_probe_outcomes = VecDeque::from([Ok(true), Err("zprobe err".to_owned())]);
            script.group_probe_outcomes = VecDeque::from([
                Ok(GroupProbeStatus::RestrictedVisibility),
                Err("gprobe err".to_owned()),
            ]);
            script.reaped_absent_outcomes =
                VecDeque::from([Ok(false), Err("absent err".to_owned())]);
            control.push_child(script);

            let spec = CommandSpec {
                program: ProgramName::try_new("agy".to_owned()).map_err(|err| err.to_string())?,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let mut child = control
                .spawn_child(&spec, &ChildEnvPolicy::minimal())
                .map_err(|err| err.to_string())?;
            assert!(!child.adopt_orphan_on_drop());
            assert_eq!(child.poll_leader_state().ok(), Some(LeaderPollStatus::Running));
            assert!(child.poll_leader_state().is_err());
            assert_eq!(child.poll_leader_state().ok(), Some(LeaderPollStatus::Running));

            assert_eq!(child.try_wait_exit().ok(), Some(None));
            assert_eq!(child.try_wait_exit().ok(), Some(Some(ProcessExit::Signaled)));
            assert!(child.try_wait_exit().is_err());
            assert_eq!(child.try_wait_exit().ok(), Some(None));

            assert_eq!(child.kill_process_group().ok(), Some(GroupKillOutcome::PermissionDenied));
            assert!(child.kill_process_group().is_err());
            assert_eq!(child.kill_process_group().ok(), Some(GroupKillOutcome::Signaled));

            assert!(child.kill_direct_child().is_ok());
            assert!(child.kill_direct_child().is_err());
            assert!(child.kill_direct_child().is_ok());

            assert_eq!(child.probe_group_has_only_zombies().ok(), Some(true));
            assert!(child.probe_group_has_only_zombies().is_err());
            assert_eq!(child.probe_group_has_only_zombies().ok(), Some(false));

            assert_eq!(
                child.probe_group_stopped().ok(),
                Some(GroupProbeStatus::RestrictedVisibility)
            );
            assert!(child.probe_group_stopped().is_err());
            assert_eq!(child.probe_group_stopped().ok(), Some(GroupProbeStatus::NoLiveMembers));

            assert_eq!(child.probe_reaped_group_absent().ok(), Some(false));
            assert!(child.probe_reaped_group_absent().is_err());
            assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));

            assert_eq!(control.spawn_count(), 1);
            assert_eq!(control.group_kill_calls(), 3);
            assert_eq!(control.direct_kill_calls(), 3);
            assert_eq!(control.zombie_probe_calls(), 3);
            assert_eq!(control.group_probe_calls(), 3);
            assert_eq!(control.reaped_absent_probe_calls(), 3);
            Ok(())
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_process_control_port {
        use std::sync::Arc;

        use symbiote_adapter_cli::{
            ChildEnvPolicy, CommandArgs, CommandSpec, CommandStdin, ProcessControlPort as _,
            ProcessError, ProcessExit, ProcessOutput, ProcessRunner as _, ProgramName,
            StdProcessRunner, StdinDeliveryState,
        };

        use super::super::{
            SimChildScript, SimClock, SimOutputPlan, SimProcessControlPort, SimStdinPlan,
        };

        fn sample_spec(stdin: &str) -> Result<CommandSpec, String> {
            Ok(CommandSpec {
                program: ProgramName::try_new("codex".to_owned()).map_err(|err| err.to_string())?,
                args: CommandArgs::empty(),
                stdin: CommandStdin::try_new(stdin.to_owned()).map_err(|err| err.to_string())?,
                working_dir: None,
            })
        }

        #[test]
        fn drives_std_process_runner_across_stdin_output_and_spawn_plans() -> Result<(), String> {
            let clock = Arc::new(SimClock::new());
            let mut control = SimProcessControlPort::new();
            control.push_child(SimChildScript::completed(
                ProcessExit::SUCCESS,
                b"a".to_vec(),
                Vec::new(),
            ));
            let mut broken_pipe =
                SimChildScript::completed(ProcessExit::SUCCESS, b"b".to_vec(), Vec::new());
            broken_pipe.stdin_plan = SimStdinPlan::BrokenPipe;
            control.push_child(broken_pipe);
            let mut write_err =
                SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new());
            write_err.stdin_plan = SimStdinPlan::WriteError("disk full".to_owned());
            control.push_child(write_err);
            let mut init_err =
                SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new());
            init_err.stdin_plan = SimStdinPlan::InitError("stdin init".to_owned());
            control.push_child(init_err);
            let mut stream_err =
                SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new());
            stream_err.stdout_plan = SimOutputPlan::StreamError("stdout read".to_owned());
            control.push_child(stream_err);
            let mut out_init_err =
                SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new());
            out_init_err.stderr_plan = SimOutputPlan::InitError("stderr init".to_owned());
            control.push_child(out_init_err);
            control.push_spawn_error("enoent");

            let mut runner = StdProcessRunner::with_clock_and_control(clock, control);
            let spec_nonempty = sample_spec("prompt")?;
            let spec_empty = sample_spec("")?;

            assert_eq!(
                runner.run(&spec_nonempty),
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "a", "")
                    .with_stdin_delivery(StdinDeliveryState::Delivered))
            );
            assert_eq!(
                runner.run(&spec_nonempty),
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "b", "")
                    .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly))
            );
            assert!(matches!(
                runner.run(&spec_nonempty),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("disk full")
            ));
            assert!(matches!(
                runner.run(&spec_empty),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("stdin init")
            ));
            assert!(matches!(
                runner.run(&spec_empty),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("stdout read")
            ));
            assert!(matches!(
                runner.run(&spec_empty),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("stderr init")
            ));
            assert!(matches!(
                runner.run(&spec_empty),
                Err(ProcessError::SpawnFailed { ref detail, .. }) if detail.contains("enoent")
            ));
            assert!(matches!(
                runner.run(&spec_empty),
                Err(ProcessError::SpawnFailed { ref detail, .. })
                    if detail.contains("no scripted child remaining")
            ));
            assert_eq!(runner.control().recorded_specs().len(), 8);
            assert_eq!(runner.control().recorded_env_policies().len(), 8);
            assert_eq!(runner.control().recorded_env_policies()[0], ChildEnvPolicy::minimal());

            // Also cover direct ProcessControlPort::start_stdin with empty stdin.
            let mut direct = SimProcessControlPort::new();
            direct.push_child(SimChildScript::completed(
                ProcessExit::SUCCESS,
                Vec::new(),
                Vec::new(),
            ));
            let mut child = direct
                .spawn_child(&spec_empty, &ChildEnvPolicy::minimal())
                .map_err(|err| err.to_string())?;
            assert!(
                direct
                    .start_stdin(&mut child, &spec_empty.stdin)
                    .map_err(|e| e.to_string())?
                    .is_none()
            );
            Ok(())
        }

        #[test]
        fn models_setsid_escape_under_full_containment_and_process_group_only() -> Result<(), String>
        {
            use std::collections::VecDeque;

            use symbiote_adapter_cli::{
                ConfirmedTermination, ContainmentTier, ManagedChildPort as _,
                ProcessControlPort as _, ProcessSpawner as _, SessionEscapeStatus,
                SpawnedProcess as _, TerminationProofBasis,
            };

            use super::super::SimSetsidBehavior;

            let program = ProgramName::try_new("codex".to_owned()).map_err(|e| e.to_string())?;
            let spec = CommandSpec {
                program,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };

            // 1. FullContainment terminates setsid escapee -> CgroupV2Empty + Contained + 0 survivors.
            let mut full_ctrl = SimProcessControlPort::new()
                .with_containment_tier(ContainmentTier::FullContainment);
            assert_eq!(full_ctrl.containment_tier(), ContainmentTier::FullContainment);
            let mut full_script = SimChildScript::running()
                .with_containment_tier(ContainmentTier::FullContainment)
                .with_setsid_escapee();
            assert_eq!(full_script.setsid_behavior, SimSetsidBehavior::EscapesViaSetsid);
            full_script.finalize_outcomes =
                VecDeque::from([Err("transient leaf busy".to_owned()), Ok(())]);
            full_ctrl.push_child(full_script);

            // Also test direct ManagedChildPort observation before kill under FullContainment.
            let mut direct_full = SimProcessControlPort::new()
                .with_containment_tier(ContainmentTier::FullContainment);
            direct_full.push_child(
                SimChildScript::running()
                    .with_containment_tier(ContainmentTier::FullContainment)
                    .with_setsid_escapee(),
            );
            let raw_full = direct_full
                .spawn_child(&spec, &ChildEnvPolicy::minimal())
                .map_err(|e| e.to_string())?;
            assert_eq!(raw_full.containment_tier(), ContainmentTier::FullContainment);
            assert_eq!(raw_full.session_escape_status(), SessionEscapeStatus::EscapeDetected);
            assert_eq!(direct_full.surviving_escaped_descendants(), 1);

            let mut full_runner =
                StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), full_ctrl);
            let mut h_full = full_runner.spawn(&spec).map_err(|e| e.to_string())?;
            assert_eq!(full_runner.control().surviving_escaped_descendants(), 1);
            assert!(h_full.kill().is_err());
            assert_eq!(h_full.kill(), Ok(()));
            let w_full = h_full.poll_stop_status().termination();
            assert_eq!(
                w_full.map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::CgroupV2Empty)
            );
            assert_eq!(
                w_full.map(ConfirmedTermination::containment_tier),
                Some(ContainmentTier::FullContainment)
            );
            assert_eq!(
                w_full.map(ConfirmedTermination::escape_status),
                Some(SessionEscapeStatus::Contained)
            );
            assert_eq!(full_runner.control().full_containment_kills(), 1);
            assert_eq!(full_runner.control().surviving_escaped_descendants(), 0);
            assert_eq!(full_runner.control().finalize_calls(), 2);

            // 2. ProcessGroupOnly leaves setsid escapee alive -> EscapeDetected (never Contained)
            //    and reports UnverifiedProcessGroupOnly for same-group children.
            let mut pg_ctrl = SimProcessControlPort::new();
            assert_eq!(pg_ctrl.containment_tier(), ContainmentTier::ProcessGroupOnly);
            pg_ctrl.push_child(SimChildScript::running().with_setsid_escapee());
            pg_ctrl.push_child(SimChildScript::running());
            let mut pg_runner =
                StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), pg_ctrl);

            let mut h_esc = pg_runner.spawn(&spec).map_err(|e| e.to_string())?;
            assert_eq!(h_esc.kill(), Ok(()));
            let w_esc = h_esc.poll_stop_status().termination();
            assert_eq!(
                w_esc.map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::LeaderAndGroupReaped)
            );
            assert_eq!(
                w_esc.map(ConfirmedTermination::containment_tier),
                Some(ContainmentTier::ProcessGroupOnly)
            );
            assert_eq!(
                w_esc.map(ConfirmedTermination::escape_status),
                Some(SessionEscapeStatus::EscapeDetected)
            );
            assert_eq!(pg_runner.control().surviving_escaped_descendants(), 1);
            assert_eq!(pg_runner.control().full_containment_kills(), 0);

            let mut h_same = pg_runner.spawn(&spec).map_err(|e| e.to_string())?;
            assert_eq!(h_same.kill(), Ok(()));
            let w_same = h_same.poll_stop_status().termination();
            assert_eq!(
                w_same.map(ConfirmedTermination::containment_tier),
                Some(ContainmentTier::ProcessGroupOnly)
            );
            assert_eq!(
                w_same.map(ConfirmedTermination::escape_status),
                Some(SessionEscapeStatus::UnverifiedProcessGroupOnly)
            );
            Ok(())
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_cgroup_v2_fs {
        use core::num::NonZeroU32;
        use std::io;
        use std::path::Path;

        use symbiote_adapter_cli::{
            CgroupControlFile, CgroupLeafName, CgroupProcsState, CgroupV2Error, CgroupV2Fs as _,
            CgroupV2Leaf, CgroupV2Root, is_delegated_cgroup_v2_root_ready,
        };

        use super::super::SimCgroupV2Fs;

        #[test]
        fn models_delegated_leaf_kill_descendant_cleanup_and_unsupported_kill_control() {
            let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                return;
            };
            let Ok(name) = CgroupLeafName::try_new("sim-leaf-1") else {
                return;
            };
            let Some(leader_pid) = NonZeroU32::new(100) else {
                return;
            };
            let Some(setsid_pid) = NonZeroU32::new(200) else {
                return;
            };

            let unsupported = SimCgroupV2Fs::without_kill_control();
            assert!(!is_delegated_cgroup_v2_root_ready(&root, &unsupported));
            assert!(matches!(
                CgroupV2Leaf::prepare(&root, &name, unsupported.clone()),
                Err(CgroupV2Error::KillControlUnsupported { .. })
            ));
            assert_eq!(unsupported.leaf_count(), 0);
            let manual_dir = Path::new("/sys/fs/cgroup/symbiote/manual");
            assert!(unsupported.create_leaf_dir(manual_dir).is_ok());
            assert!(matches!(
                unsupported.write_control_file(manual_dir, CgroupControlFile::Kill, b"1\n"),
                Err(err) if err.kind() == io::ErrorKind::Unsupported
            ));

            let fs = SimCgroupV2Fs::default();
            assert!(is_delegated_cgroup_v2_root_ready(&root, &fs));
            assert!(!fs.add_descendant_pid(Path::new("/sys/fs/cgroup/missing"), setsid_pid));
            assert!(
                fs.read_control_file(Path::new("/sys/fs/cgroup/missing"), CgroupControlFile::Procs)
                    .is_err()
            );
            assert!(
                fs.read_control_file(Path::new("/sys/fs/cgroup/missing"), CgroupControlFile::Kill)
                    .is_err()
            );
            assert!(
                fs.write_control_file(
                    Path::new("/sys/fs/cgroup/missing"),
                    CgroupControlFile::Procs,
                    b"1\n"
                )
                .is_err()
            );
            assert!(fs.remove_leaf_dir(Path::new("/sys/fs/cgroup/missing")).is_err());

            let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                return;
            };
            assert!(fs.create_leaf_dir(leaf.leaf_dir()).is_err());
            assert!(matches!(
                fs.write_control_file(leaf.leaf_dir(), CgroupControlFile::Procs, &[0xFF]),
                Err(err) if err.kind() == io::ErrorKind::InvalidData
            ));
            assert!(matches!(
                fs.write_control_file(leaf.leaf_dir(), CgroupControlFile::Procs, b"not-a-pid"),
                Err(err) if err.kind() == io::ErrorKind::InvalidInput
            ));
            assert_eq!(fs.leaf_count(), 1);
            assert_eq!(leaf.attach_pid(leader_pid), Ok(()));
            assert!(fs.add_descendant_pid(leaf.leaf_dir(), setsid_pid));
            assert_eq!(fs.total_live_pids(), 2);
            assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
            assert!(matches!(leaf.cleanup_leaf(), Err(CgroupV2Error::CleanupFailed { .. })));

            assert_eq!(leaf.kill_cgroup(), Ok(()));
            assert_eq!(fs.kill_writes(), 1);
            assert_eq!(fs.total_live_pids(), 0);
            assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
            assert_eq!(leaf.cleanup_leaf(), Ok(()));
            assert_eq!(fs.leaf_count(), 0);
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::time::Duration;

    use proptest::prelude::*;
    use symbiote_atlas::{composite_step, sequence};
    use symbiote_context::{Context, ContextId};
    use symbiote_event_log::{CausalDepth, EventId, ProducerId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, CreatedJobSummary, EpochMillis, ExecutionState, JobId,
        ROOT_SCOPE_ID, RevisionId, ScopeInstanceId, SessionId,
    };
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{
        ArtifactLookup, ArtifactStatus, ArtifactStore as _, ClockPort as _, ContextStoreSink as _,
        MonotonicInstant, RuntimeEnv as _,
    };
    use symbiote_scheduler::Ranker as _;

    use super::{SimArtifactStore, SimClock, SimContextStoreSink, SimEnv, SimRanker};
    use crate::fault::Percent;
    use crate::rng::{SimRng, SimSeed};

    fn sample_job(job_id: JobId) -> CreatedJobSummary {
        CreatedJobSummary {
            job_id,
            scope: ROOT_SCOPE_ID,
            revision: RevisionId::const_new::<1>(),
            transition: TransitionId::const_new::<1>(),
            capability: CapabilityId::const_new::<1>(),
            causal_depth: CausalDepth::ZERO,
        }
    }

    mod sim_clock {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn always_starts_at_zero_before_any_advance(delta_ms in 0u64..100_000) {
                    let clock = SimClock::new();
                    prop_assert_eq!(clock.now(), MonotonicInstant::ZERO);
                    prop_assert_eq!(clock.now_epoch_millis(), EpochMillis::ZERO);
                    let after = clock.advance(Duration::from_millis(delta_ms));
                    prop_assert_eq!(after.as_millis(), delta_ms);
                }
            }
        }

        mod with_origin {
            use super::*;

            proptest! {
                #[test]
                fn preserves_initial_and_origin_offset(
                    initial in 0u64..1_000_000,
                    origin in 0u64..1_000_000,
                ) {
                    let clock = SimClock::with_origin(
                        MonotonicInstant::from_millis(initial),
                        EpochMillis::from_millis(origin),
                    );
                    prop_assert_eq!(clock.now().as_millis(), initial);
                    prop_assert_eq!(clock.now_epoch_millis().as_millis(), origin + initial);
                }
            }
        }

        mod advance {
            use super::*;

            proptest! {
                #[test]
                fn advances_monotonically_by_requested_millis(
                    initial in 0u64..1_000_000,
                    delta in 0u64..100_000,
                ) {
                    let clock = SimClock::with_origin(
                        MonotonicInstant::from_millis(initial),
                        EpochMillis::ZERO,
                    );
                    let after = clock.advance(Duration::from_millis(delta));
                    prop_assert_eq!(after.as_millis(), initial + delta);
                    prop_assert_eq!(clock.now(), after);
                }
            }
        }

        mod clock_port {
            use super::*;

            mod now {
                use super::*;

                proptest! {
                    #[test]
                    fn reflects_initial_plus_all_advances(
                        initial in 0u64..1_000_000,
                        adv_ms in 0u64..100_000,
                    ) {
                        let clock = SimClock::with_origin(
                            MonotonicInstant::from_millis(initial),
                            EpochMillis::ZERO,
                        );
                        prop_assert_eq!(clock.now().as_millis(), initial);
                        let _ = clock.advance(Duration::from_millis(adv_ms));
                        prop_assert_eq!(clock.now().as_millis(), initial + adv_ms);
                    }
                }
            }

            mod now_epoch_millis {
                use super::*;

                proptest! {
                    #[test]
                    fn equals_origin_plus_current_monotonic_millis(
                        initial in 0u64..1_000_000,
                        origin in 0u64..1_000_000,
                        adv_ms in 0u64..100_000,
                    ) {
                        let clock = SimClock::with_origin(
                            MonotonicInstant::from_millis(initial),
                            EpochMillis::from_millis(origin),
                        );
                        let _ = clock.advance(Duration::from_millis(adv_ms));
                        prop_assert_eq!(
                            clock.now_epoch_millis().as_millis(),
                            origin + initial + adv_ms
                        );
                    }
                }
            }

            mod sleep {
                use super::*;

                proptest! {
                    #[test]
                    fn accumulates_virtual_sleep_duration_without_blocking(
                        initial in 0u64..1_000_000,
                        origin in 0u64..1_000_000,
                        sleep_ms in 0u64..100_000,
                    ) {
                        let clock = SimClock::with_origin(
                            MonotonicInstant::from_millis(initial),
                            EpochMillis::from_millis(origin),
                        );
                        clock.sleep(Duration::from_millis(sleep_ms));
                        prop_assert_eq!(clock.now().as_millis(), initial + sleep_ms);
                        prop_assert_eq!(
                            clock.now_epoch_millis().as_millis(),
                            origin + initial + sleep_ms
                        );
                    }
                }
            }
        }
    }

    mod sim_env {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn initializes_identical_fresh_envs(steps in 1usize..=8) {
                    let mut a = SimEnv::new();
                    let mut b = SimEnv::new();
                    prop_assert_eq!(&a, &b);
                    for _ in 0..steps {
                        prop_assert_eq!(a.next_job_id(), b.next_job_id());
                    }
                }
            }
        }

        mod runtime_env {
            use super::*;

            mod next_event_id {
                use super::*;

                proptest! {
                    #[test]
                    fn allocates_strictly_increasing_event_ids_per_producer(
                        producer_raw in 1u16..=100,
                        count in 1usize..=8,
                    ) {
                        let Ok(producer) = ProducerId::try_new(producer_raw) else {
                            return Err(TestCaseError::fail("valid producer id"));
                        };
                        let mut env = SimEnv::new();
                        let mut prev_seq = 0u64;
                        for _ in 0..count {
                            let Ok(ev) = env.next_event_id(producer) else {
                                return Err(TestCaseError::fail("expected event id"));
                            };
                            prop_assert_eq!(*ev.producer(), producer_raw);
                            prop_assert_eq!(*ev.seq(), prev_seq + 1);
                            prev_seq = *ev.seq();
                        }
                    }
                }
            }

            mod next_job_id {
                use super::*;

                proptest! {
                    #[test]
                    fn allocates_strictly_increasing_job_ids(count in 1usize..=8) {
                        let mut env = SimEnv::new();
                        let mut prev = 0u64;
                        for _ in 0..count {
                            let Ok(job) = env.next_job_id() else {
                                return Err(TestCaseError::fail("expected job id"));
                            };
                            prop_assert_eq!(job.into_inner(), prev + 1);
                            prev = job.into_inner();
                        }
                    }
                }
            }

            mod next_scope_id {
                use super::*;

                proptest! {
                    #[test]
                    fn allocates_strictly_increasing_scope_ids(count in 1usize..=8) {
                        let mut env = SimEnv::new();
                        let mut prev = 1u64;
                        for _ in 0..count {
                            let Ok(scope) = env.next_scope_id() else {
                                return Err(TestCaseError::fail("expected scope id"));
                            };
                            prop_assert_eq!(scope.as_u64(), prev + 1);
                            prev = scope.as_u64();
                        }
                    }
                }
            }

            mod next_revision_id {
                use super::*;

                proptest! {
                    #[test]
                    fn allocates_strictly_increasing_revision_ids(count in 1usize..=8) {
                        let mut env = SimEnv::new();
                        let mut prev = 1u64;
                        for _ in 0..count {
                            let Ok(rev) = env.next_revision_id() else {
                                return Err(TestCaseError::fail("expected revision id"));
                            };
                            prop_assert_eq!(rev.as_u64(), prev + 1);
                            prev = rev.as_u64();
                        }
                    }
                }
            }

            mod diagnostic_timestamp {
                use super::*;

                proptest! {
                    #[test]
                    fn increases_monotonically_with_allocations(count in 1usize..=8) {
                        let mut env = SimEnv::new();
                        let mut last = env.diagnostic_timestamp();
                        for _ in 0..count {
                            prop_assert!(env.next_job_id().is_ok());
                            let current = env.diagnostic_timestamp();
                            prop_assert!(current > last);
                            last = current;
                        }
                    }
                }
            }

            mod advance_past_state {
                use super::*;

                proptest! {
                    #[test]
                    fn skips_past_arbitrary_replayed_job_scope_and_event_ids(
                        ev_base in 1u64..=10_000,
                        job_raw in 2u64..=10_000,
                        scope_raw in 2u64..=10_000,
                    ) {
                        let Ok(inner) = sequence(vec![CapabilityId::const_new::<2>()]) else {
                            return Err(TestCaseError::fail("valid inner workflow"));
                        };
                        let Ok(wf) = composite_step(inner) else {
                            return Err(TestCaseError::fail("valid composite workflow"));
                        };
                        let Ok(ev_start) = EventId::try_new(1, ev_base) else {
                            return Err(TestCaseError::fail("valid start event"));
                        };
                        let Ok(ev_enter) = EventId::try_new(1, ev_base + 1) else {
                            return Err(TestCaseError::fail("valid enter event"));
                        };
                        let Ok(ev_job) = EventId::try_new(1, ev_base + 2) else {
                            return Err(TestCaseError::fail("valid job event"));
                        };
                        let Ok(job_id) = JobId::try_new(job_raw) else {
                            return Err(TestCaseError::fail("valid job id"));
                        };
                        let Ok(child_scope) = ScopeInstanceId::try_new(scope_raw) else {
                            return Err(TestCaseError::fail("valid scope id"));
                        };
                        let mut state = ExecutionState::new();
                        let Ok(a1) = state.apply(Proposal::new(
                            ev_start,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        )) else {
                            return Err(TestCaseError::fail("start session failed"));
                        };
                        drop(a1);
                        let Ok(a2) = state.apply(Proposal::new(
                            ev_enter,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                                entry_context_id: ContextId::const_new::<1>(),
                            },
                        )) else {
                            return Err(TestCaseError::fail("enter composite failed"));
                        };
                        drop(a2);
                        let Ok(a3) = state.apply(Proposal::new(
                            ev_job,
                            Command::CreateJob {
                                scope: child_scope,
                                job: job_id,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        )) else {
                            return Err(TestCaseError::fail("create job failed"));
                        };
                        drop(a3);

                        let mut env = SimEnv::new();
                        env.advance_past_state(&state.view());
                        let Ok(next_job) = env.next_job_id() else {
                            return Err(TestCaseError::fail("next job id failed"));
                        };
                        let Ok(next_scope) = env.next_scope_id() else {
                            return Err(TestCaseError::fail("next scope id failed"));
                        };
                        let Ok(next_ev) = env.next_event_id(ProducerId::const_new::<1>()) else {
                            return Err(TestCaseError::fail("next event id failed"));
                        };
                        prop_assert_eq!(next_job.into_inner(), job_raw + 1);
                        prop_assert_eq!(next_scope.as_u64(), scope_raw + 1);
                        prop_assert_eq!(*next_ev.seq(), ev_base + 3);
                    }
                }
            }
        }
    }

    mod sim_context_store_sink {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn initializes_empty_with_configured_seed_and_fault_schedule(
                    seed in any::<u64>(),
                    pct_raw in 0u8..=100,
                ) {
                    let Ok(pct) = Percent::try_new(pct_raw) else {
                        return Err(TestCaseError::fail("valid percent"));
                    };
                    let mut sink = SimContextStoreSink::<String>::new(SimSeed::new(seed), pct);
                    prop_assert_eq!(sink.persisted_count(), 0);
                    let mut expected_rng = SimRng::new(SimSeed::new(seed));
                    let mut expected_count = 0usize;
                    for offset in 1u64..=8 {
                        let Ok(id) = ContextId::try_new(offset) else {
                            return Err(TestCaseError::fail("valid context id"));
                        };
                        let Ok(ctx) = Context::try_new(vec![format!("init-{offset}")]) else {
                            return Err(TestCaseError::fail("valid context"));
                        };
                        let should_fail = expected_rng.chance_percent(pct.as_u8());
                        prop_assert_eq!(sink.persist_context(id, &ctx).is_err(), should_fail);
                        if !should_fail {
                            expected_count += 1;
                        }
                    }
                    prop_assert_eq!(sink.persisted_count(), expected_count);
                }
            }
        }

        mod persisted_count {
            use super::*;

            proptest! {
                #[test]
                fn equals_number_of_distinct_persisted_bindings(
                    seed in any::<u64>(),
                    count in 0u64..=6,
                ) {
                    let mut sink = SimContextStoreSink::new(SimSeed::new(seed), Percent::ZERO);
                    for idx in 1..=count {
                        let Ok(id) = ContextId::try_new(idx) else {
                            return Err(TestCaseError::fail("valid context id"));
                        };
                        let Ok(ctx) = Context::try_new(vec![format!("ctx-{idx}")]) else {
                            return Err(TestCaseError::fail("valid context"));
                        };
                        prop_assert_eq!(sink.persist_context(id, &ctx), Ok(()));
                    }
                    prop_assert_eq!(sink.persisted_count(), usize::try_from(count).unwrap_or(0));
                }
            }
        }

        mod context_store_sink {
            use super::*;

            mod persist_context {
                use super::*;

                proptest! {
                    #[test]
                    fn enforces_uniqueness_and_deterministic_seeded_intermediate_faults(
                        seed in any::<u64>(),
                        id_raw in 1u64..=10_000,
                        item in "[a-z0-9]{1,16}",
                        pct_raw in 1u8..=99,
                    ) {
                        let Ok(id_a) = ContextId::try_new(id_raw) else {
                            return Err(TestCaseError::fail("valid context id a"));
                        };
                        let Ok(id_b) = ContextId::try_new(id_raw + 1) else {
                            return Err(TestCaseError::fail("valid context id b"));
                        };
                        let Ok(id_c) = ContextId::try_new(id_raw + 2) else {
                            return Err(TestCaseError::fail("valid context id c"));
                        };
                        let Ok(ctx_a) = Context::try_new(vec![format!("a-{item}")]) else {
                            return Err(TestCaseError::fail("valid context a"));
                        };
                        let Ok(ctx_b) = Context::try_new(vec![format!("b-{item}")]) else {
                            return Err(TestCaseError::fail("valid context b"));
                        };
                        let mut clean = SimContextStoreSink::new(SimSeed::new(seed), Percent::ZERO);
                        prop_assert_eq!(clean.persist_context(id_a, &ctx_a), Ok(()));
                        prop_assert!(clean.persist_context(id_a, &ctx_a).is_err());
                        // Different value under an existing ID must fail the ID guard independently.
                        prop_assert!(clean.persist_context(id_a, &ctx_b).is_err());
                        prop_assert!(clean.persist_context(id_b, &ctx_a).is_err());
                        prop_assert_eq!(clean.persist_context(id_b, &ctx_b), Ok(()));
                        prop_assert!(clean.persist_context(id_c, &ctx_b).is_err());
                        prop_assert_eq!(clean.persisted_count(), 2);
                        prop_assert_eq!(clean.ensure_persisted(id_a, &ctx_a), Ok(()));
                        prop_assert_eq!(clean.ensure_persisted(id_b, &ctx_b), Ok(()));

                        let Ok(pct) = Percent::try_new(pct_raw) else {
                            return Err(TestCaseError::fail("valid intermediate percent"));
                        };
                        let mut seeded = SimContextStoreSink::new(SimSeed::new(seed), pct);
                        let mut expected_rng = SimRng::new(SimSeed::new(seed));
                        let mut expected_count = 0usize;
                        for offset in 0u64..8 {
                            let Ok(step_id) = ContextId::try_new(id_raw + 100 + offset) else {
                                return Err(TestCaseError::fail("valid step id"));
                            };
                            let Ok(step_ctx) =
                                Context::try_new(vec![format!("step-{offset}-{item}")])
                            else {
                                return Err(TestCaseError::fail("valid step context"));
                            };
                            let should_fail = expected_rng.chance_percent(pct.as_u8());
                            let outcome = seeded.persist_context(step_id, &step_ctx);
                            prop_assert_eq!(outcome.is_err(), should_fail);
                            if !should_fail {
                                expected_count += 1;
                            }
                        }
                        prop_assert_eq!(seeded.persisted_count(), expected_count);
                    }
                }
            }

            mod ensure_persisted {
                use super::*;

                proptest! {
                    #[test]
                    fn accepts_exact_match_and_rejects_missing_or_mismatched_bindings(
                        seed in any::<u64>(),
                        id_raw in 1u64..=10_000,
                        item in "[a-z0-9]{1,16}",
                    ) {
                        let Ok(id_a) = ContextId::try_new(id_raw) else {
                            return Err(TestCaseError::fail("valid context id a"));
                        };
                        let Ok(id_b) = ContextId::try_new(id_raw + 1) else {
                            return Err(TestCaseError::fail("valid context id b"));
                        };
                        let Ok(ctx_a) = Context::try_new(vec![format!("a-{item}")]) else {
                            return Err(TestCaseError::fail("valid context a"));
                        };
                        let Ok(ctx_b) = Context::try_new(vec![format!("b-{item}")]) else {
                            return Err(TestCaseError::fail("valid context b"));
                        };
                        let mut sink = SimContextStoreSink::new(SimSeed::new(seed), Percent::ZERO);
                        prop_assert!(sink.ensure_persisted(id_a, &ctx_a).is_err());
                        prop_assert_eq!(sink.persist_context(id_a, &ctx_a), Ok(()));
                        prop_assert_eq!(sink.ensure_persisted(id_a, &ctx_a), Ok(()));
                        prop_assert!(sink.ensure_persisted(id_a, &ctx_b).is_err());
                        prop_assert!(sink.ensure_persisted(id_b, &ctx_a).is_err());
                    }
                }
            }
        }
    }

    mod sim_artifact_store {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn initializes_deterministic_store_with_configured_seed_and_fault_schedule(
                    seed in any::<u64>(),
                    pct_raw in 0u8..=100,
                ) {
                    let Ok(pct) = Percent::try_new(pct_raw) else {
                        return Err(TestCaseError::fail("valid percent"));
                    };
                    let mut a = SimArtifactStore::new(SimSeed::new(seed), pct);
                    let b = SimArtifactStore::new(SimSeed::new(seed), pct);
                    prop_assert_eq!(&a, &b);
                    let mut expected_rng = SimRng::new(SimSeed::new(seed));
                    for step in 0u8..8 {
                        let should_fail = expected_rng.chance_percent(pct.as_u8());
                        let outcome = a.put(&[step]);
                        prop_assert_eq!(outcome.is_err(), should_fail);
                        if let Ok(digest) = outcome {
                            prop_assert_eq!(
                                a.get(&digest),
                                ArtifactLookup::Available(vec![step])
                            );
                        }
                    }
                }
            }
        }

        mod set_status_override {
            use super::*;

            proptest! {
                #[test]
                fn forces_lookup_to_return_overridden_status(
                    seed in any::<u64>(),
                    bytes in prop::collection::vec(any::<u8>(), 0..=32),
                ) {
                    let mut store = SimArtifactStore::new(SimSeed::new(seed), Percent::ZERO);
                    let Ok(digest) = store.put(&bytes) else {
                        return Err(TestCaseError::fail("zero-fault put failed"));
                    };
                    store.set_status_override(digest.clone(), ArtifactStatus::Invalid);
                    prop_assert_eq!(
                        store.get(&digest),
                        ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
                    );
                }
            }
        }

        mod artifact_store {
            use super::*;

            mod put {
                use super::*;

                proptest! {
                    #[test]
                    fn matches_seeded_intermediate_fault_schedule_and_stores_successes(
                        seed in any::<u64>(),
                        bytes in prop::collection::vec(any::<u8>(), 0..=32),
                        pct_raw in 1u8..=99,
                    ) {
                        let Ok(pct) = Percent::try_new(pct_raw) else {
                            return Err(TestCaseError::fail("valid intermediate percent"));
                        };
                        let mut seeded = SimArtifactStore::new(SimSeed::new(seed), pct);
                        let mut expected_rng = SimRng::new(SimSeed::new(seed));
                        for step in 0u8..8 {
                            let mut payload = bytes.clone();
                            payload.push(step);
                            let should_fail = expected_rng.chance_percent(pct.as_u8());
                            let outcome = seeded.put(&payload);
                            prop_assert_eq!(outcome.is_err(), should_fail);
                            if let Ok(digest) = outcome {
                                prop_assert_eq!(
                                    seeded.get(&digest),
                                    ArtifactLookup::Available(payload)
                                );
                            }
                        }
                    }
                }
            }

            mod get {
                use super::*;

                proptest! {
                    #[test]
                    fn round_trips_stored_payloads_and_reports_missing_on_empty_store(
                        seed in any::<u64>(),
                        bytes in prop::collection::vec(any::<u8>(), 0..=64),
                    ) {
                        let mut store = SimArtifactStore::new(SimSeed::new(seed), Percent::ZERO);
                        let Ok(digest) = store.put(&bytes) else {
                            return Err(TestCaseError::fail("zero-fault put must succeed"));
                        };
                        prop_assert_eq!(store.get(&digest), ArtifactLookup::Available(bytes));
                        let empty = SimArtifactStore::new(SimSeed::new(seed), Percent::ZERO);
                        prop_assert_eq!(
                            empty.get(&digest),
                            ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                        );
                    }
                }
            }
        }
    }

    mod sim_ranker {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn distinguishes_different_seeds_and_equates_identical_seeds(seed in any::<u64>()) {
                    let a = SimRanker::new(SimSeed::new(seed));
                    let b = SimRanker::new(SimSeed::new(seed));
                    let c = SimRanker::new(SimSeed::new(seed.wrapping_add(1)));
                    prop_assert_eq!(a, b);
                    prop_assert_ne!(a, c);
                }
            }
        }

        mod ranker {
            use super::*;

            mod rank {
                use super::*;

                proptest! {
                    #[test]
                    fn produces_deterministic_bijective_keys_across_jobs_and_seeds(
                        seed in any::<u64>(),
                        job_raw in 1u64..=1_000_000,
                    ) {
                        let Ok(job_id_a) = JobId::try_new(job_raw) else {
                            return Err(TestCaseError::fail("valid job id a"));
                        };
                        let Ok(job_id_b) = JobId::try_new(job_raw + 1) else {
                            return Err(TestCaseError::fail("valid job id b"));
                        };
                        let job_a = sample_job(job_id_a);
                        let job_b = sample_job(job_id_b);
                        let a = SimRanker::new(SimSeed::new(seed));
                        let b = SimRanker::new(SimSeed::new(seed));
                        let c = SimRanker::new(SimSeed::new(seed.wrapping_add(1)));
                        prop_assert_eq!(a.rank(&job_a), b.rank(&job_a));
                        prop_assert_ne!(a.rank(&job_a), a.rank(&job_b));
                        prop_assert_ne!(a.rank(&job_a), c.rank(&job_a));
                    }
                }
            }
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_process_runner {
        use symbiote_adapter_cli::{
            CommandArgs, CommandSpec, CommandStdin, ProcessError, ProcessExit, ProcessOutput,
            ProcessRunner as _, ProgramName,
        };

        use super::super::SimProcessRunner;
        use super::*;

        fn prop_spec(name: &str) -> Result<CommandSpec, TestCaseError> {
            let Ok(program) = ProgramName::try_new(name) else {
                return Err(TestCaseError::fail("valid program"));
            };
            Ok(CommandSpec {
                program,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            })
        }

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn starts_empty_and_returns_no_scripted_response(name in "[a-z]{1,8}") {
                    let spec = prop_spec(&name)?;
                    let mut runner = SimProcessRunner::new();
                    prop_assert_eq!(runner.recorded(), []);
                    prop_assert_eq!(runner.run(&spec), Err(ProcessError::NoScriptedResponse));
                }
            }
        }

        mod push_result {
            use super::*;

            proptest! {
                #[test]
                fn preserves_fifo_order_for_outputs_and_errors(
                    stdout in "[a-z0-9]{1,16}",
                    err_msg in "[a-z0-9]{1,16}",
                ) {
                    let spec = prop_spec("codex")?;
                    let out = ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new());
                    let err = ProcessError::IoFailed(err_msg);
                    let mut runner = SimProcessRunner::new();
                    runner.push_result(Ok(out.clone()));
                    runner.push_result(Err(err.clone()));
                    prop_assert_eq!(runner.run(&spec), Ok(out));
                    prop_assert_eq!(runner.run(&spec), Err(err));
                }
            }
        }

        mod recorded {
            use super::*;

            proptest! {
                #[test]
                fn captures_every_executed_spec_in_exact_order(
                    first in "[a-z]{1,8}",
                    second in "[a-z]{1,8}",
                ) {
                    let spec_a = prop_spec(&first)?;
                    let spec_b = prop_spec(&second)?;
                    let mut runner = SimProcessRunner::new();
                    drop(runner.run(&spec_a));
                    drop(runner.run(&spec_b));
                    prop_assert_eq!(runner.recorded(), &[spec_a, spec_b]);
                }
            }
        }

        mod process_runner {
            use super::*;

            mod run {
                use super::*;

                proptest! {
                    #[test]
                    fn replays_scripted_outcome_and_records_spec(stdout in "[a-z0-9]{1,16}") {
                        let spec = prop_spec("codex")?;
                        let out = ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new());
                        let mut runner = SimProcessRunner::new();
                        runner.push_result(Ok(out.clone()));
                        prop_assert_eq!(runner.run(&spec), Ok(out));
                        prop_assert_eq!(runner.recorded(), &[spec]);
                    }
                }
            }

            mod prepare_threaded {
                use super::*;

                proptest! {
                    #[test]
                    fn dispatches_distinct_queued_outcomes_in_order(
                        stdout in "[a-z0-9]{1,16}",
                        err_msg in "[a-z0-9]{1,16}",
                    ) {
                        let spec_a = prop_spec("codex")?;
                        let spec_b = prop_spec("agy")?;
                        let expected_out =
                            ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new());
                        let expected_err = ProcessError::IoFailed(err_msg);

                        let mut parent = SimProcessRunner::new();
                        parent.push_result(Ok(expected_out.clone()));
                        parent.push_result(Err(expected_err.clone()));

                        let mut worker_a = parent.prepare_threaded(&spec_a);
                        let mut worker_b = parent.prepare_threaded(&spec_b);
                        prop_assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                        prop_assert_eq!(worker_a.run(&spec_a), Ok(expected_out));
                        prop_assert_eq!(worker_b.run(&spec_b), Err(expected_err));
                    }
                }
            }

            mod prepare_threaded_with {
                use super::*;

                proptest! {
                    #[test]
                    fn advances_parent_queue_and_records_specs(
                        stdout in "[a-z0-9]{1,16}",
                        err_msg in "[a-z0-9]{1,16}",
                    ) {
                        let spec_a = prop_spec("codex")?;
                        let spec_b = prop_spec("agy")?;
                        let expected_out =
                            ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new());
                        let expected_err = ProcessError::IoFailed(err_msg);

                        let mut parent = SimProcessRunner::new();
                        parent.push_result(Ok(expected_out.clone()));
                        parent.push_result(Err(expected_err.clone()));

                        let mut worker_a =
                            parent.prepare_threaded_with(&spec_a, SimProcessRunner::new());
                        let mut worker_b =
                            parent.prepare_threaded_with(&spec_b, SimProcessRunner::new());
                        prop_assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                        prop_assert_eq!(worker_a.run(&spec_a), Ok(expected_out));
                        prop_assert_eq!(worker_b.run(&spec_b), Err(expected_err));
                    }
                }
            }
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_http_transport {
        use symbiote_adapter_llm::{
            EndpointUrl, HttpBody, HttpHeaders, HttpRequest, HttpResponse, HttpStatusCode,
            HttpTransport as _, TimeoutSecs, TransportError,
        };

        use super::super::SimHttpTransport;
        use super::*;

        fn prop_request(body_text: &str) -> Result<HttpRequest, TestCaseError> {
            let Ok(url) = EndpointUrl::try_new("https://api.example.test/v1/responses".to_owned())
            else {
                return Err(TestCaseError::fail("valid url"));
            };
            let Ok(body) = HttpBody::try_new(body_text.to_owned()) else {
                return Err(TestCaseError::fail("valid body"));
            };
            Ok(HttpRequest {
                url,
                headers: HttpHeaders::empty(),
                body,
                timeout_secs: TimeoutSecs::const_new::<30>(),
            })
        }

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn starts_empty_and_returns_no_scripted_response(tag in "[a-z0-9]{1,8}") {
                    let req = prop_request(&format!("{{\"tag\":\"{tag}\"}}"))?;
                    let mut transport = SimHttpTransport::new();
                    prop_assert_eq!(transport.recorded(), []);
                    prop_assert_eq!(
                        transport.post_json(&req),
                        Err(TransportError::NoScriptedResponse)
                    );
                }
            }
        }

        mod push_result {
            use super::*;

            proptest! {
                #[test]
                fn preserves_fifo_order_for_responses_and_errors(
                    body_out in "[a-z0-9]{1,16}",
                    err_msg in "[a-z0-9]{1,16}",
                ) {
                    let req = prop_request("{\"ok\":true}")?;
                    let resp = HttpResponse { status_code: HttpStatusCode::OK, body: body_out };
                    let err = TransportError::IoFailed(err_msg);
                    let mut transport = SimHttpTransport::new();
                    transport.push_result(Ok(resp.clone()));
                    transport.push_result(Err(err.clone()));
                    prop_assert_eq!(transport.post_json(&req), Ok(resp));
                    prop_assert_eq!(transport.post_json(&req), Err(err));
                }
            }
        }

        mod recorded {
            use super::*;

            proptest! {
                #[test]
                fn captures_every_posted_request_in_exact_order(
                    first in "[a-z0-9]{1,8}",
                    second in "[a-z0-9]{1,8}",
                ) {
                    let req_a = prop_request(&format!("{{\"a\":\"{first}\"}}"))?;
                    let req_b = prop_request(&format!("{{\"b\":\"{second}\"}}"))?;
                    let mut transport = SimHttpTransport::new();
                    drop(transport.post_json(&req_a));
                    drop(transport.post_json(&req_b));
                    prop_assert_eq!(transport.recorded(), &[req_a, req_b]);
                }
            }
        }

        mod http_transport {
            use super::*;

            mod post_json {
                use super::*;

                proptest! {
                    #[test]
                    fn replays_scripted_response_and_records_request(body_out in "[a-z0-9]{1,16}") {
                        let req = prop_request("{\"ok\":true}")?;
                        let resp = HttpResponse { status_code: HttpStatusCode::OK, body: body_out };
                        let mut transport = SimHttpTransport::new();
                        transport.push_result(Ok(resp.clone()));
                        prop_assert_eq!(transport.post_json(&req), Ok(resp));
                        prop_assert_eq!(transport.recorded(), &[req]);
                    }
                }
            }

            mod prepare_threaded {
                use super::*;

                proptest! {
                    #[test]
                    fn dispatches_distinct_queued_outcomes_in_order(
                        body_out in "[a-z0-9]{1,16}",
                        err_msg in "[a-z0-9]{1,16}",
                    ) {
                        let req_a = prop_request("{\"req\":1}")?;
                        let req_b = prop_request("{\"req\":2}")?;
                        let expected_resp =
                            HttpResponse { status_code: HttpStatusCode::OK, body: body_out };
                        let expected_err = TransportError::IoFailed(err_msg);

                        let mut parent = SimHttpTransport::new();
                        parent.push_result(Ok(expected_resp.clone()));
                        parent.push_result(Err(expected_err.clone()));

                        let mut worker_a = parent.prepare_threaded(&req_a);
                        let mut worker_b = parent.prepare_threaded(&req_b);
                        prop_assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                        prop_assert_eq!(worker_a.post_json(&req_a), Ok(expected_resp));
                        prop_assert_eq!(worker_b.post_json(&req_b), Err(expected_err));
                    }
                }
            }

            mod prepare_threaded_with {
                use super::*;

                proptest! {
                    #[test]
                    fn advances_parent_queue_and_records_requests(
                        body_out in "[a-z0-9]{1,16}",
                        err_msg in "[a-z0-9]{1,16}",
                    ) {
                        let req_a = prop_request("{\"req\":1}")?;
                        let req_b = prop_request("{\"req\":2}")?;
                        let expected_resp =
                            HttpResponse { status_code: HttpStatusCode::OK, body: body_out };
                        let expected_err = TransportError::IoFailed(err_msg);

                        let mut parent = SimHttpTransport::new();
                        parent.push_result(Ok(expected_resp.clone()));
                        parent.push_result(Err(expected_err.clone()));

                        let mut worker_a =
                            parent.prepare_threaded_with(&req_a, SimHttpTransport::new());
                        let mut worker_b =
                            parent.prepare_threaded_with(&req_b, SimHttpTransport::new());
                        prop_assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                        prop_assert_eq!(worker_a.post_json(&req_a), Ok(expected_resp));
                        prop_assert_eq!(worker_b.post_json(&req_b), Err(expected_err));
                    }
                }
            }
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_child_script {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{ExitCode, ProcessExit};

        use super::super::{SimChildScript, SimOutputPlan};

        proptest! {
            #[test]
            fn completed_preserves_exit_and_stream_payloads(
                code in any::<u8>(),
                stdout in prop::collection::vec(any::<u8>(), 0..=32),
                stderr in prop::collection::vec(any::<u8>(), 0..=32),
            ) {
                let exit = ProcessExit::Exited(ExitCode::new(code));
                let script = SimChildScript::completed(exit, stdout.clone(), stderr.clone());
                prop_assert_eq!(script.try_wait_outcomes.front(), Some(&Ok(Some(exit))));
                prop_assert_eq!(script.stdout_plan, SimOutputPlan::Bytes(stdout));
                prop_assert_eq!(script.stderr_plan, SimOutputPlan::Bytes(stderr));
            }
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_process_control_port {
        use std::sync::Arc;

        use proptest::prelude::*;
        use symbiote_adapter_cli::{
            CommandArgs, CommandSpec, CommandStdin, ProcessExit, ProcessOutput, ProcessRunner as _,
            ProgramName, StdProcessRunner, StdinDeliveryState,
        };

        use super::super::{SimChildScript, SimClock, SimProcessControlPort};

        proptest! {
            #[test]
            fn runs_queued_completed_scripts_in_fifo_order(
                payloads in prop::collection::vec("[a-z0-9]{1,16}", 1..=6),
            ) {
                let clock = Arc::new(SimClock::new());
                let mut control = SimProcessControlPort::new();
                for payload in &payloads {
                    control.push_child(SimChildScript::completed(
                        ProcessExit::SUCCESS,
                        payload.as_bytes().to_vec(),
                        Vec::new(),
                    ));
                }
                let mut runner = StdProcessRunner::with_clock_and_control(clock, control);
                if let Ok(program) = ProgramName::try_new("codex".to_owned()) {
                    let spec = CommandSpec {
                        program,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    for payload in &payloads {
                        prop_assert_eq!(
                            runner.run(&spec),
                            Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                payload.clone(),
                                String::new()
                            )
                            .with_stdin_delivery(StdinDeliveryState::NotProvided))
                        );
                    }
                    prop_assert_eq!(runner.control().spawn_count(), payloads.len());
                    prop_assert_eq!(runner.control().recorded_specs().len(), payloads.len());
                }
            }

            #[test]
            fn setsid_escape_survivors_drop_to_zero_only_under_full_containment(
                full in any::<bool>(),
                escapes in any::<bool>(),
            ) {
                use symbiote_adapter_cli::{
                    ConfirmedTermination, ContainmentTier, ProcessSpawner as _,
                    SessionEscapeStatus, SpawnedProcess as _,
                };

                let tier = if full {
                    ContainmentTier::FullContainment
                } else {
                    ContainmentTier::ProcessGroupOnly
                };
                let mut script = SimChildScript::running().with_containment_tier(tier);
                if escapes {
                    script = script.with_setsid_escapee();
                }
                let mut control = SimProcessControlPort::new().with_containment_tier(tier);
                control.push_child(script);
                let mut runner =
                    StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), control);
                if let Ok(program) = ProgramName::try_new("codex".to_owned()) {
                    let spec = CommandSpec {
                        program,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    if let Ok(mut handle) = runner.spawn(&spec) {
                        prop_assert_eq!(handle.kill(), Ok(()));
                        let witness = handle.poll_stop_status().termination();
                        prop_assert_eq!(witness.map(ConfirmedTermination::containment_tier), Some(tier));
                        if full {
                            prop_assert_eq!(runner.control().surviving_escaped_descendants(), 0);
                            prop_assert_eq!(
                                witness.map(ConfirmedTermination::escape_status),
                                Some(SessionEscapeStatus::Contained)
                            );
                        } else {
                            let expected_escape = if escapes {
                                SessionEscapeStatus::EscapeDetected
                            } else {
                                SessionEscapeStatus::UnverifiedProcessGroupOnly
                            };
                            prop_assert_eq!(
                                witness.map(ConfirmedTermination::escape_status),
                                Some(expected_escape)
                            );
                            prop_assert_eq!(
                                runner.control().surviving_escaped_descendants(),
                                usize::from(escapes)
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_cgroup_v2_fs {
        use core::num::NonZeroU32;

        use proptest::prelude::*;
        use symbiote_adapter_cli::{CgroupLeafName, CgroupProcsState, CgroupV2Leaf, CgroupV2Root};

        use super::super::SimCgroupV2Fs;

        proptest! {
            #[test]
            fn atomic_cgroup_kill_clears_leader_and_all_escaped_descendants(
                leader_raw in 1u32..50_000,
                descendants in prop::collection::vec(1u32..50_000, 1..=5),
            ) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(leader) = NonZeroU32::new(leader_raw) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(leader, 0);
                let fs = SimCgroupV2Fs::new();
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) {
                    prop_assert_eq!(leaf.attach_pid(leader), Ok(()));
                    for raw in &descendants {
                        if let Some(pid) = NonZeroU32::new(*raw) {
                            prop_assert!(fs.add_descendant_pid(leaf.leaf_dir(), pid));
                        }
                    }
                    prop_assert_eq!(fs.total_live_pids(), 1 + descendants.len());
                    prop_assert_eq!(leaf.kill_cgroup(), Ok(()));
                    prop_assert_eq!(fs.total_live_pids(), 0);
                    prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
                    prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                    prop_assert_eq!(fs.leaf_count(), 0);
                }
            }
        }
    }
}
