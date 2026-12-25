//! What the end of a transport call proves about the exchange that it may have started.

use symbiote_adapter_cli::LastStop;

use crate::transport::{
    BoxedSpawnedHttpRequest, HttpResponse, HttpStopStatus, SpawnedHttpRequest as _, TransportError,
    TransportFailure,
};

/// Proof that nothing of an exchange is left running.
///
/// The field is private, so only this module can make one, and only from what a call or the
/// status of a stop handle said. That the thread of the call is gone proves nothing: it may have
/// panicked. A cancel that succeeded is not enough: if the status of the handle contradicts it,
/// the status decides.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExchangeStopped(());

impl ExchangeStopped {
    /// Ask `stop` whether its exchange has stopped.
    ///
    /// Returns the response too, if the status has one, or the status if it doesn't confirm a stop.
    pub(crate) fn by_status(
        stop: &mut BoxedSpawnedHttpRequest,
    ) -> Result<(Self, Option<HttpResponse>), HttpStopStatus> {
        Self::of_status(stop.poll_stop_status())
    }

    /// As [`Self::by_status`], after the last attempt to cancel the exchange.
    pub(crate) fn by_status_after_cancel_exhaustion(
        stop: &mut BoxedSpawnedHttpRequest,
    ) -> Result<(Self, Option<HttpResponse>), HttpStopStatus> {
        Self::of_status(stop.poll_stop_status_after_cancel_exhaustion())
    }

    /// Cancel the exchange behind `stop`, and then ask whether it has stopped.
    pub(crate) fn by_cancel(
        stop: &mut BoxedSpawnedHttpRequest,
    ) -> Result<(Self, Option<HttpResponse>), TransportError> {
        stop.cancel()?;
        Self::by_status(stop).map_err(|_| {
            TransportError::UnconfirmedTermination(
                "stop handle did not confirm termination after cancel".to_owned(),
            )
        })
    }

    fn of_status(status: HttpStopStatus) -> Result<(Self, Option<HttpResponse>), HttpStopStatus> {
        match status {
            HttpStopStatus::ConfirmedStopped => Ok((Self(()), None)),
            HttpStopStatus::ConfirmedWithResponse(response) => Ok((Self(()), Some(response))),
            HttpStopStatus::StillRunning | HttpStopStatus::Inconclusive => Err(status),
        }
    }
}

/// A call that may have left its exchange behind.
#[derive(Debug)]
pub(crate) struct UnconfirmedExchange {
    pub(crate) error: TransportError,
    pub(crate) stop_handle: LastStop<BoxedSpawnedHttpRequest>,
}

impl TransportError {
    /// Return `true` when the error itself says that nothing is left running.
    ///
    /// There is no wildcard here, so that each new error must be judged.
    pub(crate) const fn confirms_stop(&self) -> bool {
        match self {
            Self::TimedOut(_)
            | Self::IoFailed(_)
            | Self::InvalidResponse(_)
            | Self::InsecureAuthorizationEndpoint
            | Self::RequestBodyTooLarge { .. }
            | Self::NoScriptedResponse => true,
            Self::UnconfirmedTermination(_) | Self::TransportPanicked => false,
        }
    }
}

impl TransportFailure {
    /// Return the error if this failure proves that nothing is left running.
    ///
    /// All code that frees the capacity of a failed exchange must ask here. A
    /// [`TransportFailure::Terminal`] is not enough: anyone can build one around an error that
    /// says the opposite.
    pub(crate) fn confirm_stop(
        self,
    ) -> Result<(TransportError, ExchangeStopped), UnconfirmedExchange> {
        match self {
            Self::Terminal(error) if error.confirms_stop() => Ok((error, ExchangeStopped(()))),
            Self::Terminal(error) => {
                Err(UnconfirmedExchange { error, stop_handle: LastStop::new(None) })
            }
            Self::Unconfirmed { error, stop_handle } => {
                Err(UnconfirmedExchange { error, stop_handle: LastStop::new(stop_handle) })
            }
        }
    }
}

/// How a transport call on a background thread ended.
///
/// The proof is what the call returned. A panic after that, such as in the `Drop` of the
/// transport, doesn't take it back: the call had already said that nothing is left of the exchange.
pub(crate) enum ExchangeEnd {
    /// Nothing is left running. There is no result if the call was skipped or cancelled.
    Stopped(ExchangeStopped, Option<Result<HttpResponse, TransportError>>),
    /// The exchange may still run.
    Unconfirmed(UnconfirmedExchange),
}

impl ExchangeEnd {
    /// Take in what a transport call returned. `Ok(None)` also stands for a skipped call.
    pub(crate) fn of_call(returned: Result<Option<HttpResponse>, TransportFailure>) -> Self {
        match returned.map_err(TransportFailure::confirm_stop) {
            Ok(response) => Self::Stopped(ExchangeStopped(()), response.map(Ok)),
            Err(Ok((error, stopped))) => Self::Stopped(stopped, Some(Err(error))),
            Err(Err(exchange)) => Self::Unconfirmed(exchange),
        }
    }

    /// Return the end of a call that never returned.
    pub(crate) const fn panicked() -> Self {
        Self::Unconfirmed(UnconfirmedExchange {
            error: TransportError::TransportPanicked,
            stop_handle: LastStop::new(None),
        })
    }

    /// Drop the result of a call whose cancel came before its thread had looked at the result, but
    /// keep what is known about its exchange. A cancel that comes later must not use this.
    pub(crate) fn without_result(self) -> Self {
        match self {
            Self::Stopped(stopped, _) => Self::Stopped(stopped, None),
            Self::Unconfirmed(exchange) => Self::Unconfirmed(exchange),
        }
    }
}

#[cfg(test)]
#[path = "../tests/property/exchange_end.rs"]
mod proptests;
