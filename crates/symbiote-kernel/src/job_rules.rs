//! Proved rules for what may happen to one `Job`: which commands are refused and why, and
//! which lifecycle state or counts follow.

use symbiote_event_log::EventId;
#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

use crate::domain::{
    EpochMillis, JobLifecycle, JobPhase, LateNotificationCount, RetryEvidenceCount,
    SessionLateNotificationCount,
};
use crate::proofs::{
    LifecycleAction, check_phase_transition, check_retry_evidence_allowed,
    check_session_late_notification_allowed, event_ids_match,
};
#[cfg(verus_keep_ghost)]
use crate::proofs::{
    spec_accepts_late_notification_phase, spec_event_ids_match, spec_valid_transition,
};

verin::verus! {
    /// Whether a command is new or comes from the log.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ValidationMode {
        /// A new command: every limit applies.
        Live,
        /// A command from an accepted fact. Logs from before a limit stay readable.
        Replay,
    }

    /// Why a `Job` may not record retry evidence, most basic reason first.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum EvidenceRefusal {
        /// The `Job` is not `InDoubt`.
        Phase,
        /// Its cancellation was asked for.
        CancelRequested,
        /// It has no room for more evidence.
        Limit,
    }

    /// Admit one more record of retry evidence and return the doubt event and new count.
    pub(crate) fn admit_retry_evidence(
        mode: ValidationMode,
        lifecycle: JobLifecycle,
        recorded: RetryEvidenceCount,
    ) -> (out: Result<(EventId, RetryEvidenceCount), EvidenceRefusal>)
        ensures
            match out {
                Err(EvidenceRefusal::Phase) => lifecycle.spec_phase() != JobPhase::InDoubt,
                Err(EvidenceRefusal::CancelRequested) => {
                    lifecycle.spec_phase() == JobPhase::InDoubt
                        && mode == ValidationMode::Live
                        && lifecycle.spec_is_cancel_requested()
                }
                Err(EvidenceRefusal::Limit) => {
                    lifecycle.spec_phase() == JobPhase::InDoubt
                        && mode == ValidationMode::Live
                        && !lifecycle.spec_is_cancel_requested()
                        && !recorded.spec_can_record()
                }
                Ok((in_doubt_event, next)) => {
                    lifecycle matches JobLifecycle::InDoubt {
                        in_doubt_event: ev,
                        cancel_request,
                    }
                        && in_doubt_event == ev
                        && (mode == ValidationMode::Live
                            ==> cancel_request is None && recorded.spec_can_record())
                        && next@ == if recorded.spec_can_record() {
                            recorded@ + 1
                        } else {
                            recorded@ as int
                        }
                }
            },
    {
        let JobLifecycle::InDoubt { in_doubt_event, cancel_request } = lifecycle else {
            return Err(EvidenceRefusal::Phase);
        };
        match mode {
            ValidationMode::Live => match check_retry_evidence_allowed(lifecycle, recorded) {
                Some(next) => Ok((in_doubt_event, next)),
                None if cancel_request.is_some() => Err(EvidenceRefusal::CancelRequested),
                None => Err(EvidenceRefusal::Limit),
            },
            ValidationMode::Replay => match recorded.increment() {
                Some(next) => Ok((in_doubt_event, next)),
                None => Ok((in_doubt_event, recorded)),
            },
        }
    }

    /// Why a `Job` may not be retried, most basic reason first.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum RetryRefusal {
        /// The `Job` is neither `InDoubt` nor `Failed`.
        Phase,
        /// Its cancellation was asked for.
        CancelRequested,
        /// The cited event is not evidence.
        NoEvidence,
    }

    /// Return the causal event for the retry. Late notifications do not advance
    /// `latest_event`, so for a failed job it still identifies that job's failure.
    pub(crate) fn admit_retry(
        lifecycle: JobLifecycle,
        latest_event: EventId,
        evidence_event: EventId,
        has_doubt_evidence: bool,
    ) -> (out: Result<EventId, RetryRefusal>)
        ensures
            ({
                let failed = lifecycle.spec_phase() == JobPhase::Failed;
                let evidence = if failed {
                    spec_event_ids_match(evidence_event, latest_event)
                } else {
                    has_doubt_evidence
                };
                let eligible = failed || lifecycle.spec_phase() == JobPhase::InDoubt;
                &&& (out is Ok <==> spec_valid_transition(
                    lifecycle, evidence, LifecycleAction::Retry,
                ) is Some)
                &&& match out {
                    Err(RetryRefusal::Phase) => !eligible,
                    Err(RetryRefusal::CancelRequested) => eligible && lifecycle.spec_is_cancel_requested(),
                    Err(RetryRefusal::NoEvidence) => lifecycle.spec_can_retry() && !evidence,
                    Ok(cause) => lifecycle.spec_can_retry() && if failed {
                        cause == latest_event && spec_event_ids_match(evidence_event, latest_event)
                    } else {
                        lifecycle.spec_in_doubt_event() == Some(cause) && has_doubt_evidence
                    },
                }
            }),
    {
        let (cause, has_evidence) = match lifecycle {
            JobLifecycle::InDoubt { in_doubt_event, .. } => (in_doubt_event, has_doubt_evidence),
            JobLifecycle::Failed { .. } => (latest_event, event_ids_match(evidence_event, latest_event)),
            _ => return Err(RetryRefusal::Phase),
        };
        if lifecycle.is_cancel_requested() {
            Err(RetryRefusal::CancelRequested)
        } else if has_evidence {
            Ok(cause)
        } else {
            Err(RetryRefusal::NoEvidence)
        }
    }

    /// Why the cancellation of a `Job` may not be asked for.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum CancelRefusal {
        /// The `Job` is neither `Submitted` nor `Running`.
        Phase,
        /// Its cancellation was asked for before.
        AlreadyRequested,
    }

    /// Admit the wish to cancel a `Submitted` or `Running` `Job` and return the next lifecycle.
    pub(crate) fn admit_cancel_request(
        lifecycle: JobLifecycle,
        cancel_event: EventId,
    ) -> (out: Result<JobLifecycle, CancelRefusal>)
        ensures
            ({
                let is_open = lifecycle.spec_phase() == JobPhase::Submitted
                    || lifecycle.spec_phase() == JobPhase::Running;
                match out {
                    Err(CancelRefusal::Phase) => !is_open,
                    Err(CancelRefusal::AlreadyRequested) => {
                        is_open && lifecycle.spec_is_cancel_requested()
                    }
                    Ok(next) => {
                        is_open
                            && !lifecycle.spec_is_cancel_requested()
                            && (spec_valid_transition(
                                lifecycle,
                                false,
                                LifecycleAction::RequestCancel(cancel_event),
                            ) matches Some(outcome) && outcome.next_lifecycle == next)
                    }
                }
            }),
    {
        match check_phase_transition(
            lifecycle,
            false,
            LifecycleAction::RequestCancel(cancel_event),
        ) {
            Some(outcome) => Ok(outcome.next_lifecycle),
            None => match lifecycle {
                JobLifecycle::Submitted { cancel_request: Some(_) }
                | JobLifecycle::Running { cancel_request: Some(_) } => {
                    Err(CancelRefusal::AlreadyRequested)
                }
                _ => Err(CancelRefusal::Phase),
            },
        }
    }

    /// Why a cancellation may not be acknowledged, most basic reason first.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum AcknowledgeRefusal {
        /// The `Job` is not `Running`.
        Phase,
        /// Its cancellation was never asked for.
        NotRequested,
        /// The worker names another event than the one that asked for it.
        Mismatch {
            /// The event that asked for the cancellation.
            expected: EventId,
            /// The event that the worker names.
            supplied: EventId,
        },
    }

    /// Admit the acknowledgement of a cancellation and return the expected cancellation event
    /// and next lifecycle state.
    pub(crate) fn admit_cancel_acknowledgement(
        lifecycle: JobLifecycle,
        cancel_event: EventId,
        ack_event: EventId,
        bounding_deadline: Option<EpochMillis>,
    ) -> (out: Result<(EventId, JobLifecycle), AcknowledgeRefusal>)
        ensures
            match out {
                Err(AcknowledgeRefusal::Phase) => lifecycle.spec_phase() != JobPhase::Running,
                Err(AcknowledgeRefusal::NotRequested) => {
                    lifecycle == JobLifecycle::Running { cancel_request: None }
                }
                Err(AcknowledgeRefusal::Mismatch { expected, supplied }) => {
                    lifecycle == JobLifecycle::Running { cancel_request: Some(expected) }
                        && supplied == cancel_event
                        && !spec_event_ids_match(cancel_event, expected)
                }
                Ok((expected, next)) => {
                    lifecycle == JobLifecycle::Running { cancel_request: Some(expected) }
                        && spec_event_ids_match(cancel_event, expected)
                        && (spec_valid_transition(
                            lifecycle,
                            false,
                            LifecycleAction::AcknowledgeCancel {
                                cancel_event,
                                ack_event,
                                bounding_deadline,
                            },
                        ) matches Some(outcome) && outcome.next_lifecycle == next)
                }
            },
    {
        let expected = match lifecycle {
            JobLifecycle::Running { cancel_request: Some(expected) } => expected,
            JobLifecycle::Running { cancel_request: None } => {
                return Err(AcknowledgeRefusal::NotRequested);
            }
            _ => return Err(AcknowledgeRefusal::Phase),
        };
        match check_phase_transition(
            lifecycle,
            false,
            LifecycleAction::AcknowledgeCancel { cancel_event, ack_event, bounding_deadline },
        ) {
            Some(outcome) => Ok((expected, outcome.next_lifecycle)),
            None => Err(AcknowledgeRefusal::Mismatch { expected, supplied: cancel_event }),
        }
    }

    /// Why a late notification may not be recorded, most basic reason first.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum LateRefusal {
        /// The `Job` has not ended without success.
        Phase,
        /// The `Job` has no room for more.
        JobLimit,
        /// The `Session` has no room for more.
        SessionLimit,
    }

    /// Admit one more late notification and return the new counts of the `Job` and `Session`.
    pub(crate) fn admit_late_notification(
        mode: ValidationMode,
        phase: JobPhase,
        job: LateNotificationCount,
        session: SessionLateNotificationCount,
    ) -> (out: Result<(LateNotificationCount, SessionLateNotificationCount), LateRefusal>)
        ensures
            match out {
                Err(LateRefusal::Phase) => !spec_accepts_late_notification_phase(phase),
                Err(LateRefusal::JobLimit) => spec_accepts_late_notification_phase(phase)
                    && !job.spec_can_record(),
                Err(LateRefusal::SessionLimit) => spec_accepts_late_notification_phase(phase)
                    && job.spec_can_record() && !session.spec_can_record()
                    && mode == ValidationMode::Live,
                Ok((next_job, next_session)) => spec_accepts_late_notification_phase(phase)
                    && next_job@ == job@ + 1
                    && (mode == ValidationMode::Live ==> session.spec_can_record())
                    && next_session@ == if session.spec_can_record() {
                        session@ + 1
                    } else {
                        session@ as int
                    },
            },
    {
        if !matches!(phase, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled) {
            return Err(LateRefusal::Phase);
        }
        match (mode, check_session_late_notification_allowed(phase, job, session)) {
            (_, Some(next)) => Ok(next),
            (ValidationMode::Live, None) => {
                if job.can_record() {
                    Err(LateRefusal::SessionLimit)
                } else {
                    Err(LateRefusal::JobLimit)
                }
            }
            (ValidationMode::Replay, None) => match job.increment() {
                Some(next_job) => Ok((next_job, session)),
                None => Err(LateRefusal::JobLimit),
            },
        }
    }
}
