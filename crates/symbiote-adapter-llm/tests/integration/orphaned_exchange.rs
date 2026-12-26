//! An orphaned exchange that panics must not cost the others their end.
//!
//! In a file of its own: the pool is one per process, and the orphan that panics stays in it.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::panic::resume_unwind;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use symbiote_adapter_llm::{
    BoxedSpawnedHttpRequest, EndpointUrl, HttpBody, HttpHeaders, HttpRequest, HttpResponse,
    HttpTransport, SharedHttpTransport, SpawnedHttpRequest, TimeoutSecs, TransportError,
    TransportFailure,
};

const LIMIT: Duration = Duration::from_secs(10);

/// What an orphan does when it is cancelled.
#[derive(Clone)]
enum Does {
    /// Says that it was entered, and returns when the test has left the next orphans behind.
    HoldsTheRound(SyncSender<()>, Arc<Mutex<Receiver<()>>>),
    Panics,
    Stops(Arc<AtomicUsize>),
}

struct Orphan(Does);

impl SpawnedHttpRequest for Orphan {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        match &self.0 {
            Does::HoldsTheRound(entered, go_on) => {
                let _sent = entered.try_send(());
                if let Ok(go_on) = go_on.lock() {
                    let _told = go_on.recv_timeout(LIMIT);
                }
            }
            Does::Panics => resume_unwind(Box::new("planted panic of an exchange")),
            Does::Stops(cancels) => {
                let _ = cancels.fetch_add(1, Ordering::AcqRel);
            }
        }
        Ok(())
    }
}

/// Leaves an exchange behind that may still run.
#[derive(Clone)]
struct Leaves(Does);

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
        Err(TransportFailure::Unconfirmed {
            error: TransportError::UnconfirmedTermination("may run".to_owned()),
            stop_handle: Some(BoxedSpawnedHttpRequest::new(Box::new(Orphan(self.0.clone())))),
        })
    }
}

fn leave_behind(does: Does) -> Option<()> {
    let request = HttpRequest {
        url: EndpointUrl::from_str("https://api.example.com/v1/").ok()?,
        headers: HttpHeaders::try_new(Vec::new()).ok()?,
        body: HttpBody::from_str("{}").ok()?,
        timeout_secs: TimeoutSecs::const_new::<30>(),
    };
    let mut transport = SharedHttpTransport::new(Leaves(does));
    transport.post_json_cancellable(&request, &AtomicBool::new(false)).err().map(drop)
}

#[test]
fn orphan_in_the_round_of_one_that_panics_is_cancelled() {
    let checked = (|| -> Option<()> {
        let (entered, was_entered) = sync_channel(1);
        let (go_on, told) = sync_channel(1);
        let cancels = Arc::new(AtomicUsize::new(0));
        leave_behind(Does::HoldsTheRound(entered, Arc::new(Mutex::new(told))))?;
        was_entered.recv_timeout(LIMIT).ok()?;
        // The pool is busy with the first one, so these two wait for the next round together.
        leave_behind(Does::Panics)?;
        leave_behind(Does::Stops(Arc::clone(&cancels)))?;
        go_on.send(()).ok()?;
        let started = Instant::now();
        while cancels.load(Ordering::Acquire) == 0 {
            assert!(started.elapsed() < LIMIT, "the orphan was never cancelled");
            std::thread::sleep(Duration::from_millis(1));
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
