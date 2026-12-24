use symbiote_event_log::EventId;

use super::ValidationMode::{Live, Replay};
use super::{
    AcknowledgeRefusal, CancelRefusal, EvidenceRefusal, LateRefusal, RetryRefusal,
    admit_cancel_acknowledgement, admit_cancel_request, admit_late_notification, admit_retry,
    admit_retry_evidence,
};
use crate::domain::{
    EpochMillis, JobLifecycle, JobPhase, LateNotificationCount, RetryEvidenceCount,
    SessionLateNotificationCount,
};

#[test]
fn retry_evidence_reports_the_most_basic_refusal_and_replay_keeps_old_logs_readable() {
    let checked = (|| -> Option<()> {
        let doubt = EventId::try_new(1, 1).ok()?;
        let cancel = EventId::try_new(1, 2).ok()?;
        let (none, one) = (RetryEvidenceCount::ZERO, RetryEvidenceCount::const_new::<1>());
        let full = RetryEvidenceCount::MAX;
        let in_doubt = JobLifecycle::InDoubt { in_doubt_event: doubt, cancel_request: None };
        let in_doubt_cancelled =
            JobLifecycle::InDoubt { in_doubt_event: doubt, cancel_request: Some(cancel) };
        let running = JobLifecycle::Running { cancel_request: Some(cancel) };

        assert_eq!(admit_retry_evidence(Live, in_doubt, none), Ok((doubt, one)));
        for mode in [Live, Replay] {
            let refused = admit_retry_evidence(mode, running, full);
            assert_eq!(refused, Err(EvidenceRefusal::Phase));
        }
        assert_eq!(
            admit_retry_evidence(Live, in_doubt_cancelled, full),
            Err(EvidenceRefusal::CancelRequested)
        );
        assert_eq!(admit_retry_evidence(Live, in_doubt, full), Err(EvidenceRefusal::Limit));
        assert_eq!(admit_retry_evidence(Replay, in_doubt_cancelled, none), Ok((doubt, one)));
        for lifecycle in [in_doubt, in_doubt_cancelled] {
            assert_eq!(admit_retry_evidence(Replay, lifecycle, full), Ok((doubt, full)));
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn retry_reports_phase_then_cancellation_then_missing_evidence() {
    let checked = (|| -> Option<()> {
        let doubt = EventId::try_new(1, 1).ok()?;
        let cancel = EventId::try_new(1, 2).ok()?;
        let in_doubt = JobLifecycle::InDoubt { in_doubt_event: doubt, cancel_request: None };
        let in_doubt_cancelled =
            JobLifecycle::InDoubt { in_doubt_event: doubt, cancel_request: Some(cancel) };
        let running = JobLifecycle::Running { cancel_request: Some(cancel) };

        assert_eq!(admit_retry(in_doubt, true), Ok(doubt));
        assert_eq!(admit_retry(running, false), Err(RetryRefusal::Phase));
        for has_evidence in [false, true] {
            assert_eq!(
                admit_retry(in_doubt_cancelled, has_evidence),
                Err(RetryRefusal::CancelRequested)
            );
        }
        assert_eq!(admit_retry(in_doubt, false), Err(RetryRefusal::NoEvidence));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn cancellation_is_requested_once_and_acknowledged_by_its_own_request() {
    let checked = (|| -> Option<()> {
        let event = |producer, seq| EventId::try_new(producer, seq).ok();
        let request = event(1, 1)?;
        let ack = event(1, 2)?;
        let doubt = event(1, 3)?;
        let deadline = Some(EpochMillis::from_millis(5_000));

        assert_eq!(
            admit_cancel_request(JobLifecycle::Submitted { cancel_request: None }, request),
            Ok(JobLifecycle::Submitted { cancel_request: Some(request) })
        );
        assert_eq!(
            admit_cancel_request(JobLifecycle::Running { cancel_request: None }, request),
            Ok(JobLifecycle::Running { cancel_request: Some(request) })
        );
        assert_eq!(
            admit_cancel_request(JobLifecycle::Submitted { cancel_request: Some(request) }, ack),
            Err(CancelRefusal::AlreadyRequested)
        );
        assert_eq!(
            admit_cancel_request(JobLifecycle::Running { cancel_request: Some(request) }, ack),
            Err(CancelRefusal::AlreadyRequested)
        );
        assert_eq!(
            admit_cancel_request(
                JobLifecycle::InDoubt { in_doubt_event: doubt, cancel_request: Some(request) },
                ack,
            ),
            Err(CancelRefusal::Phase)
        );

        let running_unrequested = JobLifecycle::Running { cancel_request: None };
        let running_requested = JobLifecycle::Running { cancel_request: Some(request) };
        assert_eq!(
            admit_cancel_acknowledgement(running_unrequested, request, ack, deadline),
            Err(AcknowledgeRefusal::NotRequested)
        );
        assert_eq!(
            admit_cancel_acknowledgement(running_requested, request, ack, deadline),
            Ok((
                request,
                JobLifecycle::CancelObserved {
                    cancel_event: request,
                    ack_event: ack,
                    bounding_deadline: deadline,
                }
            ))
        );
        for other in [event(1, 9)?, event(2, 1)?] {
            assert_eq!(
                admit_cancel_acknowledgement(running_requested, other, ack, deadline),
                Err(AcknowledgeRefusal::Mismatch { expected: request, supplied: other })
            );
            assert_eq!(
                admit_cancel_acknowledgement(running_unrequested, other, ack, deadline),
                Err(AcknowledgeRefusal::NotRequested)
            );
        }
        assert_eq!(
            admit_cancel_acknowledgement(
                JobLifecycle::Submitted { cancel_request: Some(request) },
                request,
                ack,
                deadline,
            ),
            Err(AcknowledgeRefusal::Phase)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn late_notification_reports_the_job_limit_before_the_session_limit() {
    let (job, session) = (LateNotificationCount::ZERO, SessionLateNotificationCount::ZERO);
    let (full_job, full_session) = (LateNotificationCount::MAX, SessionLateNotificationCount::MAX);
    let next_job = LateNotificationCount::const_new::<1>();
    let next = (next_job, SessionLateNotificationCount::const_new::<1>());
    let late = |mode, job, session| admit_late_notification(mode, JobPhase::Failed, job, session);

    for mode in [Live, Replay] {
        assert_eq!(late(mode, job, session), Ok(next));
        assert_eq!(late(mode, full_job, full_session), Err(LateRefusal::JobLimit));
        let open = admit_late_notification(mode, JobPhase::Succeeded, full_job, full_session);
        assert_eq!(open, Err(LateRefusal::Phase));
    }
    assert_eq!(late(Live, job, full_session), Err(LateRefusal::SessionLimit));
    assert_eq!(late(Replay, job, full_session), Ok((next_job, full_session)));
}
