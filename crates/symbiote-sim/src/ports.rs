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

    use symbiote_atlas::sequence;
    use symbiote_context::{Context, ContextId};
    use symbiote_event_log::{CausalDepth, EventId, ProducerId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, CreatedJobSummary, EpochMillis, ExecutionState, JobId,
        ROOT_SCOPE_ID, RevisionId, SessionId,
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

    mod sim_clock {
        use super::*;

        #[test]
        fn advances_deterministically_across_sleep_and_origin() {
            let default_clock = SimClock::default();
            assert_eq!(default_clock.now(), MonotonicInstant::ZERO);
            assert_eq!(default_clock.now_epoch_millis(), EpochMillis::ZERO);

            let clock = SimClock::with_origin(
                MonotonicInstant::from_millis(10),
                EpochMillis::from_millis(1_000),
            );
            assert_eq!(clock.now(), MonotonicInstant::from_millis(10));
            assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(1_010));
            clock.sleep(Duration::from_millis(25));
            assert_eq!(clock.now(), MonotonicInstant::from_millis(35));
            let after = clock.advance(Duration::from_millis(15));
            assert_eq!(after, MonotonicInstant::from_millis(50));
            assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(1_050));
        }
    }

    mod sim_env {
        use super::*;

        #[test]
        fn allocates_monotonic_ids_and_advances_past_state() -> Result<(), String> {
            let mut env = SimEnv::new();
            let producer = ProducerId::const_new::<1>();
            let ev1 = env.next_event_id(producer);
            let ev2 = env.next_event_id(producer);
            assert!(ev1.is_ok() && ev2.is_ok() && ev1 != ev2);

            let job1 = env.next_job_id();
            let job2 = env.next_job_id();
            assert!(job1.is_ok() && job2.is_ok() && job1 != job2);

            let scope1 = env.next_scope_id();
            let scope2 = env.next_scope_id();
            assert!(scope1.is_ok() && scope2.is_ok() && scope1 != scope2);

            let rev1 = env.next_revision_id();
            let rev2 = env.next_revision_id();
            assert!(rev1.is_ok() && rev2.is_ok() && rev1 != rev2);

            let ts = env.diagnostic_timestamp();
            assert_eq!(ts, env.diagnostic_timestamp());

            let wf = sequence(vec![CapabilityId::const_new::<1>()])
                .map_err(|err| format!("valid workflow: {err}"))?;
            let ev_start =
                EventId::try_new(1, 7).map_err(|err| format!("valid event id: {err}"))?;
            let ev_job = EventId::try_new(1, 8).map_err(|err| format!("valid event id: {err}"))?;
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
                        ev_job,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<12>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ))
                    .map_err(|err| format!("create job: {err}"))?,
            );

            let mut recovered = SimEnv::new();
            recovered.advance_past_state(&state.view());
            assert_eq!(recovered.next_job_id(), Ok(JobId::const_new::<13>()));
            assert_eq!(
                recovered.next_event_id(producer),
                EventId::try_new(1, 9)
                    .map_err(|err| format!("expected event id: {err}"))
                    .map_or_else(
                        |_| Err(symbiote_runtime::EnvError::EventSeqExhausted(producer)),
                        Ok,
                    )
            );
            Ok(())
        }
    }

    mod sim_context_store_sink {
        use super::*;

        #[test]
        fn rejects_duplicate_ids_duplicate_values_conflicts_and_faults() -> Result<(), String> {
            let ctx_a = Context::try_new(vec!["a".to_owned()])
                .map_err(|err| format!("valid context a: {err}"))?;
            let ctx_b = Context::try_new(vec!["b".to_owned()])
                .map_err(|err| format!("valid context b: {err}"))?;
            let id_1 = ContextId::const_new::<1>();
            let id_2 = ContextId::const_new::<2>();

            let mut sink = SimContextStoreSink::new(SimSeed::new(7), Percent::ZERO);
            assert_eq!(sink.persisted_count(), 0);
            assert!(matches!(sink.ensure_persisted(id_1, &ctx_a), Err(StoreError::Backend(_))));

            assert_eq!(sink.persist_context(id_1, &ctx_a), Ok(()));
            assert_eq!(sink.persisted_count(), 1);
            // Repeated persistence of the same id is rejected, matching FileContextLog.
            assert!(matches!(sink.persist_context(id_1, &ctx_a), Err(StoreError::Backend(_))));
            assert!(matches!(sink.persist_context(id_1, &ctx_b), Err(StoreError::Backend(_))));
            // Duplicate context value under a distinct id is rejected, matching FileContextLog.
            assert!(matches!(sink.persist_context(id_2, &ctx_a), Err(StoreError::Backend(_))));
            assert_eq!(sink.persisted_count(), 1);
            assert!(matches!(sink.ensure_persisted(id_2, &ctx_a), Err(StoreError::Backend(_))));
            // Distinct context value under a distinct id succeeds.
            assert_eq!(sink.persist_context(id_2, &ctx_b), Ok(()));
            assert_eq!(sink.persisted_count(), 2);
            assert_eq!(sink.ensure_persisted(id_1, &ctx_a), Ok(()));
            assert_eq!(sink.ensure_persisted(id_2, &ctx_b), Ok(()));
            assert!(matches!(sink.ensure_persisted(id_1, &ctx_b), Err(StoreError::Backend(_))));

            let mut faulty = SimContextStoreSink::new(SimSeed::new(7), Percent::HUNDRED);
            assert!(matches!(faulty.persist_context(id_1, &ctx_a), Err(StoreError::Backend(_))));
            assert_eq!(faulty.persisted_count(), 0);

            let half = Percent::try_new(50).map_err(|err| format!("valid 50% rate: {err}"))?;
            let mut seeded = SimContextStoreSink::new(SimSeed::new(19), half);
            let mut rng = SimRng::new(SimSeed::new(19));
            for offset in 10u64..18 {
                let id = ContextId::try_new(offset).map_err(|err| format!("valid id: {err}"))?;
                let ctx = Context::try_new(vec![format!("item-{offset}")])
                    .map_err(|err| format!("valid ctx: {err}"))?;
                assert_eq!(seeded.persist_context(id, &ctx).is_err(), rng.chance_percent(50));
            }
            Ok(())
        }
    }

    mod sim_artifact_store {
        use super::*;

        #[test]
        fn stores_looks_up_overrides_and_injects_faults() -> Result<(), String> {
            let mut store = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
            let digest =
                store.put(b"payload").map_err(|err| format!("zero-fault put failed: {err}"))?;
            assert_eq!(store.get(&digest), ArtifactLookup::Available(b"payload".to_vec()));

            store.set_status_override(digest.clone(), ArtifactStatus::Redacted);
            assert_eq!(store.get(&digest), ArtifactLookup::Unavailable(ArtifactStatus::Redacted));

            let mut faulty = SimArtifactStore::new(SimSeed::new(11), Percent::HUNDRED);
            assert!(faulty.put(b"payload").is_err());

            let half = Percent::try_new(50).map_err(|err| format!("valid 50% rate: {err}"))?;
            let mut seeded = SimArtifactStore::new(SimSeed::new(23), half);
            let mut rng = SimRng::new(SimSeed::new(23));
            for step in 0u8..8 {
                assert_eq!(seeded.put(&[step]).is_err(), rng.chance_percent(50));
            }
            Ok(())
        }
    }

    mod sim_ranker {
        use super::*;

        #[test]
        fn ranks_deterministically_for_identical_seed_and_job() {
            let job_a = CreatedJobSummary {
                job_id: JobId::const_new::<42>(),
                scope: ROOT_SCOPE_ID,
                revision: RevisionId::const_new::<1>(),
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
                causal_depth: CausalDepth::ZERO,
            };
            let job_b = CreatedJobSummary {
                job_id: JobId::const_new::<43>(),
                scope: ROOT_SCOPE_ID,
                revision: RevisionId::const_new::<1>(),
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
                causal_depth: CausalDepth::ZERO,
            };
            let r1 = SimRanker::new(SimSeed::new(99));
            let r2 = SimRanker::new(SimSeed::new(99));
            let r3 = SimRanker::new(SimSeed::new(100));
            assert_eq!(r1.rank(&job_a), r2.rank(&job_a));
            assert_ne!(r1.rank(&job_a), r3.rank(&job_a));
            assert_ne!(r1.rank(&job_a), r1.rank(&job_b));
            assert_ne!(r1.rank(&job_a), 99);
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_process_runner {
        use symbiote_adapter_cli::{
            CommandArgs, CommandSpec, CommandStdin, ProcessError, ProcessExit, ProcessOutput,
            ProcessRunner as _, ProgramName,
        };

        use super::super::SimProcessRunner;

        #[test]
        fn replays_scripted_outputs_and_errors_and_records_specs() -> Result<(), String> {
            let program =
                ProgramName::try_new("codex").map_err(|err| format!("valid program: {err}"))?;
            let spec = CommandSpec {
                program,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let out = ProcessOutput {
                exit: ProcessExit::SUCCESS,
                stdout: "ok".to_owned(),
                stderr: String::new(),
            };

            let mut runner = SimProcessRunner::default();
            runner.push_result(Ok(out.clone()));
            runner.push_result(Err(ProcessError::IoFailed("boom".to_owned())));
            assert_eq!(runner.run(&spec), Ok(out));
            assert_eq!(runner.run(&spec), Err(ProcessError::IoFailed("boom".to_owned())));
            assert_eq!(runner.recorded(), &[spec.clone(), spec]);
            Ok(())
        }

        #[test]
        fn prepare_threaded_advances_shared_queue_and_records_on_parent() -> Result<(), String> {
            let program_a =
                ProgramName::try_new("codex").map_err(|err| format!("valid program a: {err}"))?;
            let program_b =
                ProgramName::try_new("agy").map_err(|err| format!("valid program b: {err}"))?;
            let spec_a = CommandSpec {
                program: program_a,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let spec_b = CommandSpec {
                program: program_b,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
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
            let mut worker_b = parent.prepare_threaded_with(&spec_b, SimProcessRunner::new());
            assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
            assert_eq!(worker_a.run(&spec_a), Ok(out));
            assert_eq!(worker_b.run(&spec_b), Err(err));
            Ok(())
        }
    }

    #[cfg(feature = "adapters")]
    mod sim_http_transport {
        use symbiote_adapter_llm::{
            EndpointUrl, HttpBody, HttpHeaders, HttpRequest, HttpResponse, HttpStatusCode,
            HttpTransport as _, TimeoutSecs, TransportError,
        };

        use super::super::SimHttpTransport;

        #[test]
        fn replays_scripted_responses_and_errors_and_records_requests() -> Result<(), String> {
            let url = EndpointUrl::try_new("https://api.example.test/v1/responses".to_owned())
                .map_err(|err| format!("valid url: {err}"))?;
            let body = HttpBody::try_new("{\"ok\":true}".to_owned())
                .map_err(|err| format!("valid body: {err}"))?;
            let req = HttpRequest {
                url,
                headers: HttpHeaders::empty(),
                body,
                timeout_secs: TimeoutSecs::const_new::<30>(),
            };
            let resp = HttpResponse { status_code: HttpStatusCode::OK, body: "done".to_owned() };

            let mut transport = SimHttpTransport::default();
            transport.push_result(Ok(resp.clone()));
            transport.push_result(Err(TransportError::IoFailed("drop".to_owned())));
            assert_eq!(transport.post_json(&req), Ok(resp));
            assert_eq!(transport.post_json(&req), Err(TransportError::IoFailed("drop".to_owned())));
            assert_eq!(transport.recorded(), &[req.clone(), req]);
            Ok(())
        }

        #[test]
        fn prepare_threaded_advances_shared_queue_and_records_on_parent() -> Result<(), String> {
            let url = EndpointUrl::try_new("https://api.example.test/v1/responses".to_owned())
                .map_err(|err| format!("valid url: {err}"))?;
            let body_a = HttpBody::try_new("{\"req\":1}".to_owned())
                .map_err(|err| format!("valid body a: {err}"))?;
            let body_b = HttpBody::try_new("{\"req\":2}".to_owned())
                .map_err(|err| format!("valid body b: {err}"))?;
            let req_a = HttpRequest {
                url: url.clone(),
                headers: HttpHeaders::empty(),
                body: body_a,
                timeout_secs: TimeoutSecs::const_new::<30>(),
            };
            let req_b = HttpRequest {
                url,
                headers: HttpHeaders::empty(),
                body: body_b,
                timeout_secs: TimeoutSecs::const_new::<30>(),
            };
            let resp = HttpResponse { status_code: HttpStatusCode::OK, body: "first".to_owned() };
            let err = TransportError::IoFailed("second".to_owned());

            let mut parent = SimHttpTransport::new();
            parent.push_result(Ok(resp.clone()));
            parent.push_result(Err(err.clone()));

            let mut worker_a = parent.prepare_threaded(&req_a);
            let mut worker_b = parent.prepare_threaded_with(&req_b, SimHttpTransport::new());
            assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
            assert_eq!(worker_a.post_json(&req_a), Ok(resp));
            assert_eq!(worker_b.post_json(&req_b), Err(err));
            Ok(())
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::time::Duration;

    use proptest::prelude::*;
    use symbiote_context::{Context, ContextId};
    use symbiote_event_log::{CausalDepth, ProducerId};
    use symbiote_kernel::{
        CapabilityId, CreatedJobSummary, EpochMillis, JobId, ROOT_SCOPE_ID, RevisionId,
    };
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{
        ArtifactLookup, ArtifactStore as _, ClockPort as _, ContextStoreSink as _,
        MonotonicInstant, RuntimeEnv as _,
    };
    use symbiote_scheduler::Ranker as _;

    use super::{SimArtifactStore, SimClock, SimContextStoreSink, SimEnv, SimRanker};
    use crate::fault::Percent;
    use crate::rng::{SimRng, SimSeed};

    mod sim_clock {
        use super::*;

        proptest! {
            #[test]
            fn sleep_and_advance_accumulate_monotonically(
                initial in 0u64..1_000_000,
                origin in 0u64..1_000_000,
                sleep_ms in 0u64..100_000,
                adv_ms in 0u64..100_000,
            ) {
                let clock = SimClock::with_origin(
                    MonotonicInstant::from_millis(initial),
                    EpochMillis::from_millis(origin),
                );
                clock.sleep(Duration::from_millis(sleep_ms));
                let after = clock.advance(Duration::from_millis(adv_ms));
                let expected = initial + sleep_ms + adv_ms;
                prop_assert_eq!(after.as_millis(), expected);
                prop_assert_eq!(clock.now().as_millis(), expected);
                prop_assert_eq!(clock.now_epoch_millis().as_millis(), origin + expected);
            }
        }
    }

    mod sim_env {
        use super::*;

        proptest! {
            #[test]
            fn allocates_distinct_identifiers_per_call(producer_raw in 1u16..=100) {
                let mut env = SimEnv::new();
                let Ok(producer) = ProducerId::try_new(producer_raw) else {
                    return Err(TestCaseError::fail("valid producer id"));
                };
                let e1 = env.next_event_id(producer);
                let e2 = env.next_event_id(producer);
                prop_assert!(e1.is_ok() && e2.is_ok() && e1 != e2);
                let j1 = env.next_job_id();
                let j2 = env.next_job_id();
                prop_assert!(j1.is_ok() && j2.is_ok() && j1 != j2);
            }
        }
    }

    mod sim_context_store_sink {
        use super::*;

        proptest! {
            #[test]
            fn rejects_duplicate_id_and_duplicate_value_across_distinct_ids(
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
                prop_assert_eq!(sink.persist_context(id_a, &ctx_a), Ok(()));
                prop_assert!(sink.persist_context(id_a, &ctx_a).is_err());
                prop_assert!(sink.persist_context(id_b, &ctx_a).is_err());
                prop_assert_eq!(sink.persist_context(id_b, &ctx_b), Ok(()));
                prop_assert_eq!(sink.ensure_persisted(id_a, &ctx_a), Ok(()));
                prop_assert_eq!(sink.ensure_persisted(id_b, &ctx_b), Ok(()));
                prop_assert_eq!(sink.persisted_count(), 2);

                let Ok(half) = Percent::try_new(50) else {
                    return Err(TestCaseError::fail("valid 50% fault rate"));
                };
                let mut seeded = SimContextStoreSink::new(SimSeed::new(seed), half);
                let mut expected_rng = SimRng::new(SimSeed::new(seed));
                let mut expected_persisted = 0usize;
                for offset in 0u64..8 {
                    let Ok(step_id) = ContextId::try_new(id_raw + 100 + offset) else {
                        return Err(TestCaseError::fail("valid step id"));
                    };
                    let Ok(step_ctx) = Context::try_new(vec![format!("step-{offset}-{item}")]) else {
                        return Err(TestCaseError::fail("valid step context"));
                    };
                    let should_fail = expected_rng.chance_percent(half.as_u8());
                    let outcome = seeded.persist_context(step_id, &step_ctx);
                    prop_assert_eq!(outcome.is_err(), should_fail);
                    if !should_fail {
                        expected_persisted += 1;
                    }
                }
                prop_assert_eq!(seeded.persisted_count(), expected_persisted);
            }
        }
    }

    mod sim_artifact_store {
        use super::*;

        proptest! {
            #[test]
            fn zero_fault_round_trips_arbitrary_bytes(
                seed in any::<u64>(),
                bytes in prop::collection::vec(any::<u8>(), 0..=64),
            ) {
                let mut store = SimArtifactStore::new(SimSeed::new(seed), Percent::ZERO);
                let Ok(digest) = store.put(&bytes) else {
                    return Err(TestCaseError::fail("zero-fault put must succeed"));
                };
                prop_assert_eq!(store.get(&digest), ArtifactLookup::Available(bytes.clone()));

                let Ok(half) = Percent::try_new(50) else {
                    return Err(TestCaseError::fail("valid 50% fault rate"));
                };
                let mut seeded = SimArtifactStore::new(SimSeed::new(seed), half);
                let mut expected_rng = SimRng::new(SimSeed::new(seed));
                for step in 0u8..8 {
                    let mut payload = bytes.clone();
                    payload.push(step);
                    let should_fail = expected_rng.chance_percent(half.as_u8());
                    let outcome = seeded.put(&payload);
                    prop_assert_eq!(outcome.is_err(), should_fail);
                    if let Ok(d) = outcome {
                        prop_assert_eq!(seeded.get(&d), ArtifactLookup::Available(payload));
                    }
                }
            }
        }
    }

    mod sim_ranker {
        use super::*;

        proptest! {
            #[test]
            fn produces_deterministic_keys_for_any_seed_and_job(
                seed in any::<u64>(),
                job_raw in 1u64..=1_000_000,
            ) {
                let Ok(job_id_a) = JobId::try_new(job_raw) else {
                    return Err(TestCaseError::fail("valid job id a"));
                };
                let Ok(job_id_b) = JobId::try_new(job_raw + 1) else {
                    return Err(TestCaseError::fail("valid job id b"));
                };
                let job_a = CreatedJobSummary {
                    job_id: job_id_a,
                    scope: ROOT_SCOPE_ID,
                    revision: RevisionId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                    causal_depth: CausalDepth::ZERO,
                };
                let job_b = CreatedJobSummary {
                    job_id: job_id_b,
                    scope: ROOT_SCOPE_ID,
                    revision: RevisionId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                    causal_depth: CausalDepth::ZERO,
                };
                let a = SimRanker::new(SimSeed::new(seed));
                let b = SimRanker::new(SimSeed::new(seed));
                prop_assert_eq!(a.rank(&job_a), b.rank(&job_a));
                prop_assert_ne!(a.rank(&job_a), a.rank(&job_b));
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

        proptest! {
            #[test]
            fn prepare_threaded_dispatches_distinct_queued_outcomes_in_order(
                stdout in "[a-z0-9]{1,16}",
                err_msg in "[a-z0-9]{1,16}",
            ) {
                let Ok(prog_a) = ProgramName::try_new("codex") else {
                    return Err(TestCaseError::fail("valid program a"));
                };
                let Ok(prog_b) = ProgramName::try_new("agy") else {
                    return Err(TestCaseError::fail("valid program b"));
                };
                let spec_a = CommandSpec {
                    program: prog_a,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                let spec_b = CommandSpec {
                    program: prog_b,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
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
                let mut worker_b = parent.prepare_threaded_with(&spec_b, SimProcessRunner::new());
                prop_assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                prop_assert_eq!(worker_a.run(&spec_a), Ok(expected_out));
                prop_assert_eq!(worker_b.run(&spec_b), Err(expected_err));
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

        proptest! {
            #[test]
            fn prepare_threaded_dispatches_distinct_queued_outcomes_in_order(
                body_out in "[a-z0-9]{1,16}",
                err_msg in "[a-z0-9]{1,16}",
            ) {
                let Ok(url) = EndpointUrl::try_new("https://api.example.test/v1/responses".to_owned()) else {
                    return Err(TestCaseError::fail("valid url"));
                };
                let Ok(body_a) = HttpBody::try_new("{\"req\":1}".to_owned()) else {
                    return Err(TestCaseError::fail("valid body a"));
                };
                let Ok(body_b) = HttpBody::try_new("{\"req\":2}".to_owned()) else {
                    return Err(TestCaseError::fail("valid body b"));
                };
                let req_a = HttpRequest {
                    url: url.clone(),
                    headers: HttpHeaders::empty(),
                    body: body_a,
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                let req_b = HttpRequest {
                    url,
                    headers: HttpHeaders::empty(),
                    body: body_b,
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                let expected_resp = HttpResponse { status_code: HttpStatusCode::OK, body: body_out };
                let expected_err = TransportError::IoFailed(err_msg);

                let mut parent = SimHttpTransport::new();
                parent.push_result(Ok(expected_resp.clone()));
                parent.push_result(Err(expected_err.clone()));

                let mut worker_a = parent.prepare_threaded(&req_a);
                let mut worker_b = parent.prepare_threaded_with(&req_b, SimHttpTransport::new());
                prop_assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                prop_assert_eq!(worker_a.post_json(&req_a), Ok(expected_resp));
                prop_assert_eq!(worker_b.post_json(&req_b), Err(expected_err));
            }
        }
    }
}
