//! What the end of a transport call proves about the exchange that it may have started.

use crate::transport::{BoxedSpawnedHttpRequest, HttpResponse, TransportError, TransportFailure};

/// A call that may have left its exchange behind.
#[derive(Debug)]
pub(crate) struct UnconfirmedExchange {
    pub(crate) error: TransportError,
    pub(crate) stop_handle: Option<BoxedSpawnedHttpRequest>,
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
    pub(crate) fn confirm_stop(self) -> Result<TransportError, UnconfirmedExchange> {
        match self {
            Self::Terminal(error) if error.confirms_stop() => Ok(error),
            Self::Terminal(error) => Err(UnconfirmedExchange { error, stop_handle: None }),
            Self::Unconfirmed { error, stop_handle } => {
                Err(UnconfirmedExchange { error, stop_handle })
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
    Stopped(Option<Result<HttpResponse, TransportError>>),
    /// The exchange may still run.
    Unconfirmed(UnconfirmedExchange),
}

impl ExchangeEnd {
    /// Take in what a transport call returned. `Ok(None)` also stands for a skipped call.
    pub(crate) fn of_call(returned: Result<Option<HttpResponse>, TransportFailure>) -> Self {
        match returned.map_err(TransportFailure::confirm_stop) {
            Ok(response) => Self::Stopped(response.map(Ok)),
            Err(Ok(error)) => Self::Stopped(Some(Err(error))),
            Err(Err(exchange)) => Self::Unconfirmed(exchange),
        }
    }

    /// Return the end of a call that never returned.
    pub(crate) const fn panicked() -> Self {
        Self::Unconfirmed(UnconfirmedExchange {
            error: TransportError::TransportPanicked,
            stop_handle: None,
        })
    }

    /// Drop the result of a cancelled call, but keep what is known about its exchange.
    pub(crate) fn without_result(self) -> Self {
        match self {
            Self::Stopped(_) => Self::Stopped(None),
            Self::Unconfirmed(exchange) => Self::Unconfirmed(exchange),
        }
    }
}
