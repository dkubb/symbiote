//! Deterministic simulator port implementations for `symbiote-sim`.
//!
//! Supplies zero-I/O simulation doubles for injectable runtime, scheduler, and
//! adapter port traits so every declared `Port` has an in-tree simulator
//! implementation in `crates/symbiote-sim`.

use core::time::Duration;
use std::collections::BTreeMap;

#[cfg(feature = "adapters")]
use symbiote_adapter_cli::{
    CommandSpec, FakeProcessRunner, ProcessError, ProcessOutput, ProcessRunner,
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
                let out = ProcessOutput {
                    exit: ProcessExit::SUCCESS,
                    stdout: "ok".to_owned(),
                    stderr: String::new(),
                };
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
                    let out = ProcessOutput {
                        exit: ProcessExit::SUCCESS,
                        stdout: "ok".to_owned(),
                        stderr: String::new(),
                    };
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
                    let out = ProcessOutput {
                        exit: ProcessExit::SUCCESS,
                        stdout: "first".to_owned(),
                        stderr: String::new(),
                    };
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
                    let out = ProcessOutput {
                        exit: ProcessExit::SUCCESS,
                        stdout: "first".to_owned(),
                        stderr: String::new(),
                    };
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
                    let out = ProcessOutput {
                        exit: ProcessExit::SUCCESS,
                        stdout,
                        stderr: String::new(),
                    };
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
                        let out = ProcessOutput {
                            exit: ProcessExit::SUCCESS,
                            stdout,
                            stderr: String::new(),
                        };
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
                        let expected_out = ProcessOutput {
                            exit: ProcessExit::SUCCESS,
                            stdout,
                            stderr: String::new(),
                        };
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
                        let expected_out = ProcessOutput {
                            exit: ProcessExit::SUCCESS,
                            stdout,
                            stderr: String::new(),
                        };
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
}
