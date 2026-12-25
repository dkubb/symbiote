use proptest::prelude::*;

use super::{ExchangeEnd, ExchangeStopped};
use crate::transport::{
    BoxedSpawnedHttpRequest, HttpResponse, HttpResponseBody, HttpStatusCode, HttpStopStatus,
    SpawnedHttpRequest, TransportError, TransportFailure,
};

struct ScriptedStopHandle {
    cancel_ok: bool,
    status_kind: u8,
    exhausted_kind: u8,
    response_body: HttpResponseBody,
}

impl ScriptedStopHandle {
    fn status_for(&self, kind: u8) -> HttpStopStatus {
        match kind % 4 {
            0 => HttpStopStatus::ConfirmedStopped,
            1 => HttpStopStatus::ConfirmedWithResponse(HttpResponse {
                status_code: HttpStatusCode::OK,
                body: self.response_body.clone(),
            }),
            2 => HttpStopStatus::StillRunning,
            _ => HttpStopStatus::Inconclusive,
        }
    }
}

impl SpawnedHttpRequest for ScriptedStopHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        if self.cancel_ok { Ok(()) } else { Err(TransportError::IoFailed("cancel io".to_owned())) }
    }

    fn poll_stop_status(&mut self) -> HttpStopStatus {
        self.status_for(self.status_kind)
    }

    fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
        self.status_for(self.exhausted_kind)
    }
}

fn error_for_variant(kind: u8, msg: &str) -> TransportError {
    match kind % 8 {
        0 => TransportError::TimedOut(msg.to_owned()),
        1 => TransportError::IoFailed(msg.to_owned()),
        2 => TransportError::InvalidResponse(msg.to_owned()),
        3 => TransportError::InsecureAuthorizationEndpoint,
        4 => TransportError::RequestBodyTooLarge { actual: 100, max: 50 },
        5 => TransportError::NoScriptedResponse,
        6 => TransportError::UnconfirmedTermination(msg.to_owned()),
        _ => TransportError::TransportPanicked,
    }
}

mod exchange_end_contracts {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn stop_proof_confirm_stop_and_exchange_end_enforce_fail_closed_invariants(
            body in "[a-z0-9]{1,24}",
            msg in "[a-z0-9 ]{1,16}",
        ) {
            let Ok(ok_body) = HttpResponseBody::try_new(body) else {
                return Err(TestCaseError::fail("valid response body"));
            };

            // ExchangeStopped::by_status, by_status_after_cancel_exhaustion, and by_cancel across all status/cancel combinations.
            for status_kind in 0u8..4 {
                for cancel_ok in [true, false] {
                    let mut stop = BoxedSpawnedHttpRequest::new(Box::new(ScriptedStopHandle {
                        cancel_ok,
                        status_kind,
                        exhausted_kind: status_kind,
                        response_body: ok_body.clone(),
                    }));
                    let by_s = ExchangeStopped::by_status(&mut stop);
                    let by_ex = ExchangeStopped::by_status_after_cancel_exhaustion(&mut stop);
                    let by_c = ExchangeStopped::by_cancel(&mut stop);
                    match status_kind {
                        0 => {
                            prop_assert!(matches!(by_s, Ok((_, None))));
                            prop_assert!(matches!(by_ex, Ok((_, None))));
                            prop_assert_eq!(by_c.is_ok(), cancel_ok);
                        }
                        1 => {
                            prop_assert!(matches!(by_s, Ok((_, Some(_)))));
                            prop_assert!(matches!(by_ex, Ok((_, Some(_)))));
                            prop_assert_eq!(by_c.is_ok(), cancel_ok);
                        }
                        2 => {
                            prop_assert_eq!(by_s, Err(HttpStopStatus::StillRunning));
                            prop_assert_eq!(by_ex, Err(HttpStopStatus::StillRunning));
                            prop_assert!(by_c.is_err());
                        }
                        _ => {
                            prop_assert_eq!(by_s, Err(HttpStopStatus::Inconclusive));
                            prop_assert_eq!(by_ex, Err(HttpStopStatus::Inconclusive));
                            prop_assert!(by_c.is_err());
                        }
                    }
                }
            }

            // TransportError::confirms_stop and TransportFailure::confirm_stop across all 8 variants.
            for kind in 0u8..8 {
                let err = error_for_variant(kind, &msg);
                let expected_confirms = kind < 6;
                prop_assert_eq!(err.confirms_stop(), expected_confirms);
                let term = TransportFailure::Terminal(err.clone()).confirm_stop();
                prop_assert_eq!(term.is_ok(), expected_confirms);
                let unconf = TransportFailure::Unconfirmed { error: err, stop_handle: None }.confirm_stop();
                prop_assert!(unconf.is_err());
            }

            // ExchangeEnd::of_call, panicked, and without_result preserve stop proof while dropping only results.
            let resp = HttpResponse { status_code: HttpStatusCode::OK, body: ok_body };
            let end_ok = ExchangeEnd::of_call(Ok(Some(resp)));
            prop_assert!(matches!(end_ok, ExchangeEnd::Stopped(_, Some(Ok(_)))));
            prop_assert!(matches!(end_ok.without_result(), ExchangeEnd::Stopped(_, None)));

            let end_none = ExchangeEnd::of_call(Ok(None));
            prop_assert!(matches!(end_none, ExchangeEnd::Stopped(_, None)));

            let end_term = ExchangeEnd::of_call(Err(TransportFailure::Terminal(
                TransportError::TimedOut(msg.clone()),
            )));
            prop_assert!(matches!(end_term, ExchangeEnd::Stopped(_, Some(Err(TransportError::TimedOut(_))))));
            prop_assert!(matches!(end_term.without_result(), ExchangeEnd::Stopped(_, None)));

            let end_unconf = ExchangeEnd::of_call(Err(TransportFailure::Terminal(
                TransportError::UnconfirmedTermination(msg),
            )));
            prop_assert!(matches!(end_unconf, ExchangeEnd::Unconfirmed(_)));
            prop_assert!(matches!(end_unconf.without_result(), ExchangeEnd::Unconfirmed(_)));

            let end_panic = ExchangeEnd::panicked();
            prop_assert!(matches!(
                end_panic,
                ExchangeEnd::Unconfirmed(ref ex) if ex.error == TransportError::TransportPanicked
            ));
            prop_assert!(matches!(end_panic.without_result(), ExchangeEnd::Unconfirmed(_)));
        }
    }
}
