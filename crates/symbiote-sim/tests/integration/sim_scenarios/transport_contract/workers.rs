//! HTTP trait defaults, lock serialization, and channel-controlled worker lifetimes.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, Receiver, SyncSender},
};

use symbiote_adapter_llm::{
    BoxedSpawnedHttpRequest, FakeHttpTransport as Fake, HttpStopStatus as Status, HttpTransport,
    HttpTransportSpawner, SharedHttpTransport as Shared, SpawnedHttpRequest, ThreadedHttpHandle,
    ThreadedHttpTransportSpawner as Threaded, TransportFailure as Failure,
};
use symbiote_runtime::{ClockPort as _, SystemClock};

use super::{
    Check, Clock, Duration, Error, Exchange, HttpRequest, HttpResponse, TimeoutSecs, check,
};

const WAIT: Duration = Duration::from_secs(30);
const NO_EXIT: &str = "worker did not exit";

pub(super) fn until<T>(mut ready: impl FnMut() -> Option<T>) -> Check<T> {
    let clock = SystemClock::new();
    let start = clock.now();
    loop {
        if let Some(value) = ready() {
            return Ok(value);
        }
        let waited = clock.now().as_millis().saturating_sub(start.as_millis());
        if Duration::from_millis(waited) > WAIT {
            return Err(NO_EXIT);
        }
        std::thread::yield_now();
    }
}

fn received<T>(from: &Receiver<T>) -> Check<T> {
    from.recv_timeout(WAIT).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => NO_EXIT,
        mpsc::RecvTimeoutError::Disconnected => "worker sent nothing",
    })
}

#[derive(Clone)]
struct Minimal(Result<Option<HttpResponse>, Error>);

impl HttpTransport for Minimal {
    fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, Error> {
        self.0.clone()?.ok_or(Error::NoScriptedResponse)
    }
}

impl HttpTransportSpawner for Minimal {
    type Handle = Self;
    fn spawn_post_json(&mut self, _: &HttpRequest) -> Result<Self, Error> {
        Ok(self.clone())
    }
}

impl SpawnedHttpRequest for Minimal {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, Error> {
        self.0.clone()
    }
    fn cancel(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

fn defaults(x: &Exchange) -> Check {
    let req = &x.request;
    let response = Some(x.response.clone());
    let mut m = Minimal(Ok(response.clone()));
    check(
        HttpTransport::max_timeout_secs(&m).is_none()
            && HttpTransportSpawner::max_timeout_secs(&m).is_none(),
        "default cap",
    )?;
    let active = AtomicBool::new(false);
    let cancelled = AtomicBool::new(true);
    for budget in [None, Some(x.budget)] {
        for flag in [None, Some(&active), Some(&cancelled)] {
            let want = if flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                None
            } else {
                response.clone()
            };
            check(
                m.post_json_with_stop_handle(req, budget, flag).ok() == Some(want),
                "default send",
            )?;
        }
        let mut handle =
            m.spawn_post_json_with_stop_handle(req, budget).map_err(|_| "default spawn")?;
        check(
            handle.poll_stop_status_after_cancel_exhaustion()
                == Status::ConfirmedWithResponse(x.response.clone()),
            "default response",
        )?;
    }
    let mut missing = Minimal(Ok(None));
    check(
        missing.poll_stop_status() == Status::StillRunning
            && m.prepare_threaded_with(req, missing).post_json(req)
                == Err(Error::NoScriptedResponse)
            && m.prepare_threaded(req).post_json(req) == Ok(x.response.clone()),
        "default fallback",
    )?;
    let mut failed = Minimal(Err(Error::UnconfirmedTermination("busy".into())));
    check(
        failed.poll_stop_status() == Status::Inconclusive
            && matches!(
                failed.post_json_with_stop_handle(req, None, None),
                Err(Failure::Unconfirmed {
                    error: Error::UnconfirmedTermination(detail),
                    stop_handle: None,
                }) if detail == "busy"
            ),
        "default error",
    )?;
    let mut other = req.clone();
    other.headers = super::HttpHeaders::empty();
    let mut fake = Fake::new();
    fake.push_error(Error::InsecureAuthorizationEndpoint);
    fake.push_json_ok(x.response.body.clone());
    let mut timeout = x.response.clone();
    timeout.status_code = super::HttpStatusCode::REQUEST_TIMEOUT;
    fake.push_response(timeout.clone());
    let mut worker = fake.prepare_threaded_with(req, Fake::new());
    check(
        fake.remaining() == 2
            && worker.remaining() == 1
            && worker.post_json(req) == Err(Error::InsecureAuthorizationEndpoint)
            && fake.post_json(&other) == Ok(x.response.clone())
            && fake.post_json(req) == Ok(timeout)
            && fake.post_json(&other) == Err(Error::NoScriptedResponse)
            && fake.recorded() == [req.clone(), other.clone(), req.clone(), other]
            && fake.remaining() == 0,
        "fake FIFO",
    )
}

#[derive(Clone)]
struct Recorder {
    response: HttpResponse,
    sent: Vec<(Option<u64>, bool)>,
}

impl HttpTransport for Recorder {
    fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
        Some(TimeoutSecs::const_new::<4>())
    }
    fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, Error> {
        Err(Error::NoScriptedResponse)
    }
    fn post_json_with_budget(&mut self, _: &HttpRequest, ms: u64) -> Result<HttpResponse, Error> {
        self.sent.push((Some(ms), false));
        Ok(self.response.clone())
    }
    fn post_json_with_stop_handle(
        &mut self,
        _: &HttpRequest,
        ms: Option<u64>,
        flag: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, Failure> {
        self.sent.push((ms, flag.is_some()));
        Ok(Some(self.response.clone()))
    }
}

fn exhausted() -> Error {
    Error::TimedOut("request deadline budget exhausted".into())
}

fn shared(x: &Exchange) -> Check {
    let req = &x.request;
    let recorder = Recorder { response: x.response.clone(), sent: vec![] };
    let shared = Shared::with_clock(recorder.clone(), Clock::new(x.elapsed));
    let mut sender = shared.clone();
    let flag = AtomicBool::new(false);
    let full = Some(4000 - x.elapsed);
    let limited = Some(x.budget - x.elapsed);
    check(
        sender.clock().step == x.elapsed
            && sender.max_timeout_secs() == Some(TimeoutSecs::const_new::<4>())
            && sender.post_json(req) == Ok(x.response.clone())
            && sender.post_json_with_budget(req, x.budget) == Ok(x.response.clone())
            && sender.post_json_cancellable(req, &flag) == Ok(Some(x.response.clone()))
            && sender.post_json_cancellable_with_budget(req, x.budget, &flag)
                == Ok(Some(x.response.clone())),
        "shared delegation",
    )?;
    check(
        sender.post_json_with_budget(req, x.elapsed) == Err(exhausted())
            && sender.post_json_cancellable_with_budget(req, x.elapsed, &flag) == Err(exhausted())
            && shared.inspect(|inner| inner.sent.clone()).ok().as_deref()
                == Some(&[(full, false), (limited, false), (full, true), (limited, true)]),
        "shared budget",
    )?;

    let cancel = Arc::new(AtomicBool::new(false));
    let clock = Clock { cancel: Some(cancel.clone()), ..Clock::new(1) };
    let mut queued = Shared::with_clock(recorder, clock);
    check(
        queued.post_json_cancellable(req, &cancel) == Ok(None)
            && cancel.load(Ordering::Acquire)
            && queued.post_json_cancellable(req, &cancel) == Ok(None)
            && queued.clock().elapsed.load(Ordering::Relaxed) == 1
            && queued.inspect(|inner| inner.sent.is_empty()) == Ok(true),
        "shared cancellation before and after lock",
    )?;

    let mut poison = Shared::new(Fake::new());
    let poisoned = std::panic::catch_unwind(|| {
        drop(
            poison
                .inspect::<()>(|_| std::panic::resume_unwind(Box::new("poison shared transport"))),
        );
    });
    let error = Error::IoFailed("shared HTTP transport lock poisoned".into());
    check(
        poisoned.is_err()
            && poison.inspect(Fake::remaining) == Err(error.clone())
            && poison.post_json(req) == Err(error.clone())
            && poison.post_json_cancellable(req, &flag) == Err(error.clone()),
        "poisoned shared lock",
    )?;
    let cancel = Arc::new(AtomicBool::new(false));
    let clock = Clock { cancel: Some(cancel.clone()), ..Clock::new(1) };
    let mut poison = Shared::with_clock(Fake::new(), clock);
    let poisoned = std::panic::catch_unwind(|| {
        drop(
            poison
                .inspect::<()>(|_| std::panic::resume_unwind(Box::new("poison shared transport"))),
        );
    });
    check(
        poisoned.is_err()
            && poison.post_json_cancellable(req, &cancel) == Err(error)
            && poison.post_json_cancellable(req, &cancel) == Ok(None),
        "cancellation is checked again after the lock",
    )
}

fn completed(handle: &mut ThreadedHttpHandle) -> Check<Result<HttpResponse, Error>> {
    until(|| handle.try_poll().transpose())
}

fn completion(x: &Exchange) -> Check {
    let mut spawner = Threaded::with_clock(Fake::new(), Clock::new(x.elapsed));
    spawner.transport_mut().push_response(x.response.clone());
    spawner.transport_mut().push_error(Error::NoScriptedResponse);
    check(
        spawner.clock().step == x.elapsed && spawner.max_timeout_secs().is_none(),
        "worker configuration",
    )?;
    for (ms, want) in [
        (x.budget, Ok(x.response.clone())),
        (x.budget, Err(Error::NoScriptedResponse)),
        (x.elapsed, Err(exhausted())),
    ] {
        let mut h =
            spawner.spawn_post_json_with_budget(&x.request, ms).map_err(|_| "worker spawn")?;
        check(
            completed(&mut h)? == want
                && !h.is_cancelled()
                && h.try_poll() == Err(Error::IoFailed("HTTP handle already completed".into()))
                && h.poll_stop_status() == Status::ConfirmedStopped
                && h.cancel() == Ok(())
                && h.is_cancelled()
                && h.cancel() == Ok(()),
            "worker completion",
        )?;
    }
    check(
        spawner.transport().remaining() == 0
            && spawner.transport().recorded() == vec![x.request.clone(); 3],
        "worker queue",
    )
}

#[derive(Clone)]
struct Gate {
    entered: SyncSender<Option<u64>>,
    release: Arc<Mutex<Receiver<()>>>,
    observed: SyncSender<bool>,
    response: Option<HttpResponse>,
}

impl HttpTransport for Gate {
    fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, Error> {
        Err(Error::NoScriptedResponse)
    }
    fn post_json_with_stop_handle(
        &mut self,
        _: &HttpRequest,
        ms: Option<u64>,
        flag: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, Failure> {
        let _ = self.entered.try_send(ms);
        if self.release.lock().is_ok_and(|rx| rx.recv_timeout(WAIT.saturating_mul(2)).is_ok()) {
            let _ = self.observed.try_send(flag.is_some_and(|f| f.load(Ordering::Acquire)));
        }
        Ok(self.response.clone())
    }
}

#[derive(Clone, Copy)]
enum Finish {
    Drop,
    Probe,
    RetryCancel,
}

fn running(x: &Exchange, finish: Finish) -> Check {
    let (entered, start) = mpsc::sync_channel(1);
    let (release, rx) = mpsc::sync_channel(1);
    let (observed, done) = mpsc::sync_channel(1);
    let gate = Gate {
        entered,
        release: Arc::new(Mutex::new(rx)),
        observed,
        response: matches!(finish, Finish::Drop).then(|| x.response.clone()),
    };
    let mut spawner = Threaded::with_clock(gate, Clock::new(x.elapsed));
    let mut h =
        spawner.spawn_post_json_with_budget(&x.request, x.budget).map_err(|_| "gated spawn")?;
    let budget = received(&start)?;
    check(
        budget == Some(x.budget - x.elapsed)
            && h.try_poll() == Ok(None)
            && !h.is_cancelled()
            && h.poll_stop_status() == Status::StillRunning
            && format!("{h:?}").contains("completed: false"),
        "running worker",
    )?;
    if matches!(finish, Finish::Drop) {
        drop(h);
        release.try_send(()).map_err(|_| "release dropped worker")?;
    } else {
        let pending = Error::IoFailed(
            "cooperative cancellation requested while HTTP worker thread is still executing".into(),
        );
        check(h.cancel() == Err(pending.clone()) && h.is_cancelled(), "running cancellation")?;
        release.try_send(()).map_err(|_| "release cancelled worker")?;
        if matches!(finish, Finish::RetryCancel) {
            let result = until(|| match h.cancel() {
                Err(error) if error == pending => None,
                other @ (Ok(()) | Err(_)) => Some(other),
            })?;
            check(result == Ok(()), "cancel acknowledges worker exit")?;
        } else {
            let status = until(|| {
                let status = h.poll_stop_status();
                (status != Status::StillRunning).then_some(status)
            })?;
            check(status == Status::ConfirmedStopped, "cancelled worker probe")?;
        }
        check(
            h.poll_stop_status() == Status::ConfirmedStopped && h.cancel() == Ok(()),
            "cancelled worker stopped",
        )?;
    }
    check(received(&done)?, "worker saw cancellation")
}

#[derive(Clone)]
struct Panics;

impl HttpTransport for Panics {
    fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, Error> {
        std::panic::resume_unwind(Box::new("worker panic"))
    }
}

fn panic_exit(x: &Exchange) -> Check {
    let mut spawner = Threaded::with_clock(Panics, Clock::default());
    let mut h = spawner.spawn_post_json(&x.request).map_err(|_| "panic spawn")?;
    check(
        completed(&mut h)? == Err(Error::TransportPanicked)
            && h.poll_stop_status_after_cancel_exhaustion() == Status::Inconclusive
            && h.cancel().is_err(),
        "worker panic",
    )
}

struct Stop {
    stopped: SyncSender<()>,
    cancels: Arc<AtomicUsize>,
    attempted: bool,
    confirmed: bool,
}

impl SpawnedHttpRequest for Stop {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, Error> {
        if self.attempted { Err(Error::NoScriptedResponse) } else { Ok(None) }
    }
    fn cancel(&mut self) -> Result<(), Error> {
        let _ = self.cancels.fetch_add(1, Ordering::AcqRel);
        if !self.attempted {
            self.attempted = true;
            return Err(Error::IoFailed("retry".into()));
        }
        self.confirmed = true;
        let _ = self.stopped.try_send(());
        Ok(())
    }
    fn poll_stop_status(&mut self) -> Status {
        match (self.confirmed, self.attempted) {
            (true, _) => Status::ConfirmedStopped,
            (false, true) => Status::Inconclusive,
            (false, false) => Status::StillRunning,
        }
    }
    fn poll_stop_status_after_cancel_exhaustion(&mut self) -> Status {
        Status::ConfirmedStopped
    }
}

#[derive(Clone)]
struct Busy(Option<SyncSender<()>>, Arc<AtomicUsize>);

impl HttpTransport for Busy {
    fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, Error> {
        Err(Error::NoScriptedResponse)
    }
    fn post_json_with_stop_handle(
        &mut self,
        _: &HttpRequest,
        _: Option<u64>,
        _: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, Failure> {
        let stop_handle = self.0.clone().map(|stopped| {
            let cancels = self.1.clone();
            BoxedSpawnedHttpRequest::new(Box::new(Stop {
                stopped,
                cancels,
                attempted: false,
                confirmed: false,
            }))
        });
        Err(Failure::Unconfirmed {
            error: Error::UnconfirmedTermination("busy".into()),
            stop_handle,
        })
    }
}

fn unconfirmed(x: &Exchange) -> Check {
    let (tx, rx) = mpsc::sync_channel(1);
    let busy = Busy(Some(tx), Arc::default());
    let error = Error::UnconfirmedTermination("busy".into());
    let mut shared = Shared::with_clock(busy.clone(), Clock::default());
    let answer = shared.post_json_cancellable(&x.request, &AtomicBool::new(false));
    check(answer == Err(error.clone()), "unconfirmed answer")?;
    received(&rx)?;
    for (transport, exhaust) in
        [(Busy(None, Arc::default()), false), (busy.clone(), true), (busy, false)]
    {
        let retain = transport.0.is_some();
        let cancels = transport.1.clone();
        let before = cancels.load(Ordering::Acquire);
        let mut spawner = Threaded::with_clock(transport, Clock::default());
        let mut handle = spawner.spawn_post_json(&x.request).map_err(|_| "busy spawn")?;
        check(
            completed(&mut handle)? == Err(error.clone())
                && handle.try_poll()
                    == Err(Error::UnconfirmedTermination(
                        "HTTP exchange termination remains unconfirmed".into(),
                    ))
                && format!("{handle:?}").contains("has_unconfirmed_stop: true"),
            "unconfirmed outcome",
        )?;
        if exhaust {
            check(
                handle.poll_stop_status_after_cancel_exhaustion() == Status::ConfirmedStopped
                    && cancels.load(Ordering::Acquire) == before
                    && handle.cancel() == Ok(())
                    && rx.try_recv() == Err(mpsc::TryRecvError::Empty),
                "exhausted stop probe",
            )?;
        } else if !retain {
            check(
                handle.poll_stop_status() == Status::Inconclusive
                    && handle.cancel()
                        == Err(Error::UnconfirmedTermination(
                            "HTTP exchange termination remains unconfirmed without a stop handle"
                                .into(),
                        )),
                "permanent uncertainty",
            )?;
        } else {
            check(handle.poll_stop_status() == Status::StillRunning, "retained worker")?;
            check(
                handle.cancel() == Err(Error::IoFailed("retry".into()))
                    && handle.poll_stop_status() == Status::Inconclusive
                    && handle.cancel() == Ok(()),
                "retained cancellation",
            )?;
            check(
                rx.try_recv() == Ok(()) && handle.poll_stop_status() == Status::ConfirmedStopped,
                "retained stop",
            )?;
        }
    }
    Ok(())
}

pub(super) fn run(x: &Exchange, seed: u64) -> Check {
    defaults(x)?;
    shared(x)?;
    match seed % 6 {
        0 => completion(x),
        1 => running(x, Finish::Probe),
        2 => running(x, Finish::Drop),
        3 => panic_exit(x),
        4 => unconfirmed(x),
        _ => {
            let spawner = Threaded::new(Fake::new());
            check(
                spawner.max_timeout_secs().is_none() && spawner.transport().remaining() == 0,
                "threaded defaults",
            )?;
            running(x, Finish::RetryCancel)
        }
    }
}
