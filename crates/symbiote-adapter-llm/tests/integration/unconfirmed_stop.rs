//! An HTTP `Job` whose transport can't prove that its exchange stopped keeps its capacity.

#![forbid(unsafe_code)]

use core::str::FromStr as _;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use symbiote_adapter_llm::{
    ConcurrentOpenResponsesWorkerPort, EndpointUrl, HttpBody, HttpHeaders, HttpRequest,
    HttpResponse, HttpStopStatus, HttpTransport, HttpTransportSpawner, ModelName,
    OpenResponsesConfig, SharedHttpTransport, SpawnedHttpRequest, ThreadedHttpHandle,
    ThreadedHttpTransportSpawner, TimeoutSecs, TransportError, TransportFailure,
};
use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_context::{Context, ContextStore, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, JobPhase, ROOT_SCOPE_ID, SessionId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, InMemoryEventLogStore, TickKind,
    WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

const JOB: JobId = JobId::const_new::<1>();
const OTHER: JobId = JobId::const_new::<2>();
const LIMIT: Duration = Duration::from_secs(10);

/// A way to end a run without proof that the exchange stopped.
#[derive(Debug, Clone, Copy)]
enum LostRun {
    /// The failure says "terminal", but its error says "not confirmed".
    WrongTerminal,
    Panic,
}

impl LostRun {
    fn end(self) -> Result<Option<HttpResponse>, TransportFailure> {
        match self {
            Self::WrongTerminal => Err(TransportFailure::Terminal(
                TransportError::UnconfirmedTermination("the exchange may still run".to_owned()),
            )),
            Self::Panic => std::panic::resume_unwind(Box::new("planted transport panic")),
        }
    }
}

#[derive(Debug, Clone)]
struct LosingTransport(LostRun);

impl HttpTransport for LosingTransport {
    fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        Err(TransportError::NoScriptedResponse)
    }

    fn post_json_with_stop_handle(
        &mut self,
        _request: &HttpRequest,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, TransportFailure> {
        self.0.end()
    }
}

type LosingWorker = ConcurrentOpenResponsesWorkerPort<EndSignal<LosingTransport>>;
type LosingCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    LosingWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

/// A spawner that counts the calls whose end the worker has seen.
#[derive(Debug)]
struct EndSignal<T> {
    inner: ThreadedHttpTransportSpawner<T>,
    ended: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct SignalingHandle {
    inner: ThreadedHttpHandle,
    ended: Arc<AtomicUsize>,
}

impl SpawnedHttpRequest for SignalingHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        let polled = self.inner.try_poll();
        if polled.is_err() {
            let _ = self.ended.fetch_add(1, Ordering::AcqRel);
        }
        polled
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        self.inner.cancel()
    }

    fn poll_stop_status(&mut self) -> HttpStopStatus {
        self.inner.poll_stop_status()
    }
}

impl<T: HttpTransport + Clone + Send + 'static> HttpTransportSpawner for EndSignal<T> {
    type Handle = SignalingHandle;

    fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Self::Handle, TransportError> {
        let inner = self.inner.spawn_post_json(request)?;
        Ok(SignalingHandle { inner, ended: Arc::clone(&self.ended) })
    }
}

fn port<T: HttpTransport + Clone + Send + 'static>(
    transport: T,
) -> Option<(ConcurrentOpenResponsesWorkerPort<EndSignal<T>>, Arc<AtomicUsize>)> {
    let url = EndpointUrl::from_str("https://api.example.com/v1/").ok()?;
    let config = OpenResponsesConfig::new(url, ModelName::from_str("model").ok()?);
    let ended = Arc::new(AtomicUsize::new(0));
    let spawner = EndSignal {
        inner: ThreadedHttpTransportSpawner::new(transport),
        ended: Arc::clone(&ended),
    };
    Some((ConcurrentOpenResponsesWorkerPort::new(config, spawner, Vec::new()), ended))
}

fn policy() -> SchedulerPolicy<CausalFifoRanker> {
    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker)
}

/// Start a session with one `Job`, and tick until its run has ended.
fn coordinator_after_lost_run(lost: LostRun) -> Option<LosingCoordinator> {
    let (worker, ended) = port(LosingTransport(lost))?;
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        worker,
        DeterministicEnv::new(),
        policy(),
        ContextStore::new(),
    );
    let workflow = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    drop(coord.start_session(SessionId::const_new::<1>(), workflow, Context::empty(), tag).ok()?);
    let started = Instant::now();
    while ended.load(Ordering::Acquire) == 0 {
        assert!(started.elapsed() < LIMIT, "the run did not end");
        drop(coord.tick().ok()?);
    }
    // Take in what the worker may have reported about the end.
    while coord.tick().ok()?.kind() == TickKind::Progressed {}
    Some(coord)
}

fn phase(coord: &LosingCoordinator) -> Option<JobPhase> {
    coord.view().job(JOB).map(symbiote_kernel::JobRecord::phase)
}

fn keeps_its_capacity_until_a_new_worker_takes_over(lost: LostRun) {
    let checked = (|| -> Option<()> {
        let mut coord = coordinator_after_lost_run(lost)?;
        assert_eq!(phase(&coord), Some(JobPhase::Running));
        assert_eq!(coord.worker().job_ownership(JOB), WorkerJobOwnership::Owned);
        assert_eq!(coord.worker().in_flight_count(), 1);

        // A cancel can't confirm the stop either. The session waits, but each tick returns.
        drop(coord.request_cancel(JOB).ok()?);
        for _ in 0..100 {
            assert_eq!(coord.tick().ok()?.kind(), TickKind::Blocked);
        }
        assert_eq!(phase(&coord), Some(JobPhase::Running));
        assert_eq!(coord.worker().in_flight_count(), 1);

        // The process of the session ends, and the next one has a new worker.
        let (store, contexts) = (coord.store().clone(), coord.contexts().clone());
        drop(coord);
        let mut recovered = Coordinator::recover(
            store,
            InMemoryPatternCatalog::new(),
            port(LosingTransport(lost))?.0,
            DeterministicEnv::new(),
            policy(),
            contexts,
        )
        .ok()?;
        assert_eq!(recovered.tick().ok()?.kind(), TickKind::Progressed);
        assert_eq!(phase(&recovered), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn job_with_a_wrong_terminal_failure_keeps_its_capacity() {
    keeps_its_capacity_until_a_new_worker_takes_over(LostRun::WrongTerminal);
}

#[test]
fn job_whose_transport_panicked_keeps_its_capacity() {
    keeps_its_capacity_until_a_new_worker_takes_over(LostRun::Panic);
}

/// Tells when it runs, waits, and then fails or panics.
#[derive(Debug, Clone)]
struct Gated {
    panics: bool,
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
}

impl HttpTransport for Gated {
    fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let _ = self.entered.wait();
        let _ = self.release.wait();
        if self.panics {
            std::panic::resume_unwind(Box::new("planted transport panic"))
        }
        Err(TransportError::NoScriptedResponse)
    }
}

fn is_failure_of(report: &WorkerReport<String>, of: JobId) -> bool {
    matches!(report, WorkerReport::Failed { job, .. } if *job == of)
}

fn gated(panics: bool) -> (SharedHttpTransport<Gated>, Arc<Barrier>, Arc<Barrier>) {
    let (entered, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let gated = Gated { panics, entered: Arc::clone(&entered), release: Arc::clone(&release) };
    (SharedHttpTransport::new(gated), entered, release)
}

#[test]
fn panic_under_a_shared_lock_ends_the_waiting_job_and_keeps_the_panicked_one() {
    let checked = (|| -> Option<()> {
        let (transport, entered, release) = gated(true);
        let (mut port, calls_ended) = port(transport)?;
        let dispatch = |job_id| DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: None,
        };
        assert_eq!(port.dispatch(dispatch(JOB)), Ok(()));
        let _ = entered.wait();
        assert_eq!(port.dispatch(dispatch(OTHER)), Ok(()));
        let _ = release.wait();

        let mut ended = Vec::new();
        let started = Instant::now();
        while !ended.iter().any(|report| is_failure_of(report, OTHER))
            || calls_ended.load(Ordering::Acquire) < 2
        {
            assert!(started.elapsed() < LIMIT, "ended: {ended:?}");
            ended.extend(port.poll_report());
        }

        // The exchange of the waiting job never started, so its end is known.
        ended.retain(|report| !matches!(report, WorkerReport::Started { .. }));
        assert_eq!(
            ended,
            vec![WorkerReport::Failed { job: OTHER, reason: FailureKind::CapabilityError }]
        );
        assert_eq!(port.job_ownership(OTHER), WorkerJobOwnership::Unknown);
        assert_eq!(port.job_ownership(JOB), WorkerJobOwnership::Owned);
        assert_eq!(port.in_flight_count(), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn stop_status(handle: &mut ThreadedHttpHandle) -> HttpStopStatus {
    let started = Instant::now();
    loop {
        match handle.poll_stop_status() {
            HttpStopStatus::StillRunning if started.elapsed() < LIMIT => {
                std::thread::yield_now();
            }
            status => return status,
        }
    }
}

fn request() -> Option<HttpRequest> {
    Some(HttpRequest {
        url: EndpointUrl::from_str("https://api.example.com/v1/responses").ok()?,
        headers: HttpHeaders::try_new(Vec::new()).ok()?,
        body: HttpBody::from_str("{}").ok()?,
        timeout_secs: TimeoutSecs::const_new::<30>(),
    })
}

#[test]
fn run_that_was_cancelled_before_it_started_is_a_confirmed_stop() {
    let checked = (|| -> Option<()> {
        let (transport, entered, release) = gated(false);
        let mut spawner = ThreadedHttpTransportSpawner::new(transport);
        let mut first = spawner.spawn_post_json(&request()?).ok()?;
        let _ = entered.wait();
        let mut skipped = spawner.spawn_post_json(&request()?).ok()?;
        // It waits for the lock or has not started yet, so this only marks it as cancelled.
        assert!(
            skipped.cancel().is_err()
                || skipped.poll_stop_status() == HttpStopStatus::ConfirmedStopped
        );
        let _ = release.wait();

        // If it had started, it would wait for a second release that never comes.
        assert_eq!(stop_status(&mut skipped), HttpStopStatus::ConfirmedStopped);
        assert_eq!(stop_status(&mut first), HttpStopStatus::ConfirmedStopped);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn exchange_that_panicked_is_not_a_confirmed_stop() {
    let checked = (|| -> Option<()> {
        let (transport, entered, release) = gated(true);
        let mut spawner = ThreadedHttpTransportSpawner::new(transport);
        let mut handle = spawner.spawn_post_json(&request()?).ok()?;
        let _ = entered.wait();
        let _ = release.wait();

        let started = Instant::now();
        let mut polled = handle.try_poll();
        while polled == Ok(None) && started.elapsed() < LIMIT {
            std::thread::yield_now();
            polled = handle.try_poll();
        }
        assert_eq!(polled, Err(TransportError::TransportPanicked));
        assert_eq!(stop_status(&mut handle), HttpStopStatus::Inconclusive);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
