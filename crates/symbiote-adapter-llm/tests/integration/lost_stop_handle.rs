//! The only stop handle of a threaded call isn't lost when nobody waits for the call any more.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use symbiote_adapter_llm::{
    BoxedSpawnedHttpRequest, EndpointUrl, HttpBody, HttpHeaders, HttpRequest, HttpResponse,
    HttpStopStatus, HttpTransport, HttpTransportSpawner as _, ModelName, OpenResponsesConfig,
    OpenResponsesWorkerPort, SpawnedHttpRequest, ThreadedHttpTransportSpawner, TimeoutSecs,
    TransportError, TransportFailure,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{DispatchedJob, WorkerJobOwnership, WorkerPort as _, WorkerReport};

const LIMIT: Duration = Duration::from_secs(10);

/// Counts its cancels. It never says that it has stopped, so it stays in the pool.
struct Stop(Arc<AtomicUsize>);

impl SpawnedHttpRequest for Stop {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        Err(TransportError::NoScriptedResponse)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        let _ = self.0.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

/// Waits until it is told to go on, and then leaves an exchange behind that may still run.
#[derive(Clone)]
struct Leaves {
    entered: SyncSender<()>,
    go_on: Arc<Mutex<Receiver<()>>>,
    cancels: Arc<AtomicUsize>,
    alive: Arc<()>,
}

impl HttpTransport for Leaves {
    fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, TransportError> {
        Err(TransportError::NoScriptedResponse)
    }

    fn post_json_with_stop_handle(
        &mut self,
        _: &HttpRequest,
        _: Option<u64>,
        _: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, TransportFailure> {
        let _waited_for = self.entered.send(());
        if let Ok(go_on) = self.go_on.lock() {
            let _told = go_on.recv_timeout(LIMIT);
        }
        Err(TransportFailure::with_unconfirmed_stop(
            TransportError::UnconfirmedTermination("may run".to_owned()),
            BoxedSpawnedHttpRequest::new(Box::new(Stop(Arc::clone(&self.cancels)))),
        ))
    }
}

fn request() -> Option<HttpRequest> {
    Some(HttpRequest {
        url: EndpointUrl::from_str("https://api.example.com/v1/").ok()?,
        headers: HttpHeaders::try_new(Vec::new()).ok()?,
        body: HttpBody::from_str("{}").ok()?,
        timeout_secs: TimeoutSecs::const_new::<30>(),
    })
}

/// When the handle of the run is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dropped {
    BeforeTheRunEnds,
    WhenTheEndIsUnread,
    AfterTheEndWasRead,
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < LIMIT, "not in time: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn only_stop_handle_is_used_whenever_its_run_is_dropped() {
    use Dropped::{AfterTheEndWasRead, BeforeTheRunEnds, WhenTheEndIsUnread};

    for dropped in [BeforeTheRunEnds, WhenTheEndIsUnread, AfterTheEndWasRead] {
        let checked = (|| -> Option<()> {
            let (entered, has_entered) = sync_channel(1);
            let (go_on, told) = sync_channel(1);
            let leaves = Leaves {
                entered,
                go_on: Arc::new(Mutex::new(told)),
                cancels: Arc::default(),
                alive: Arc::new(()),
            };
            let (cancels, alive) = (Arc::clone(&leaves.cancels), Arc::clone(&leaves.alive));
            let mut spawner = ThreadedHttpTransportSpawner::new(leaves);
            let mut handle = spawner.spawn_post_json(&request()?).ok()?;
            drop(spawner);
            // A run that is dropped before that would be skipped, and leave nothing behind.
            has_entered.recv_timeout(LIMIT).ok()?;
            if dropped == BeforeTheRunEnds {
                drop(handle);
                go_on.send(()).ok()?;
            } else {
                go_on.send(()).ok()?;
                // One is ours. The thread has dropped the other one after it sent the end.
                wait_until("end of the thread", || Arc::strong_count(&alive) == 1);
                if dropped == AfterTheEndWasRead {
                    wait_until("status", || {
                        handle.poll_stop_status() != HttpStopStatus::StillRunning
                    });
                    assert_eq!(cancels.load(Ordering::Acquire), 0);
                }
                drop(handle);
            }
            wait_until("use of the stop handle", || cancels.load(Ordering::Acquire) > 0);
            Some(())
        })();
        assert_eq!(checked, Some(()), "{dropped:?}");
    }
}

/// The worker holds the handle of a run whose stop isn't confirmed.
#[test]
fn only_stop_handle_is_used_when_the_worker_that_holds_it_is_dropped() {
    let checked = (|| -> Option<()> {
        let (entered, _has_entered) = sync_channel(1);
        let (go_on, told) = sync_channel(1);
        go_on.send(()).ok()?;
        let leaves = Leaves {
            entered,
            go_on: Arc::new(Mutex::new(told)),
            cancels: Arc::default(),
            alive: Arc::new(()),
        };
        let (cancels, alive) = (Arc::clone(&leaves.cancels), Arc::clone(&leaves.alive));
        let url = EndpointUrl::from_str("https://api.example.com/v1/").ok()?;
        let config = OpenResponsesConfig::new(url, ModelName::from_str("model").ok()?);
        let mut worker = OpenResponsesWorkerPort::new(config, leaves, Vec::new());
        let job = JobId::const_new::<1>();
        worker
            .dispatch(DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            })
            .ok()?;
        assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(worker.poll_report(), None);
        assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Owned);
        assert_eq!(cancels.load(Ordering::Acquire), 0);
        drop(worker);
        assert_eq!(Arc::strong_count(&alive), 1);
        wait_until("use of the stop handle", || cancels.load(Ordering::Acquire) > 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
