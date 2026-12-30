//! Verus-verified lifecycle transition laws and revision ordering proofs for `symbiote-kernel`.

use symbiote_context::{ContextId, MAX_CONTEXT_ITEMS};
use symbiote_event_log::{CausalDepth, EventCapacity, EventId};
use symbiote_petri::{ExitOutputFanout, GuardTag, PlaceId, PortKind};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Map, Seq, SpecBitOr, SpecBitXor, SpecNeg, int, nat, old, seq};

use crate::domain::{
    CoordinatorSteeringState, EpochMillis, ExpansionState, FailureKind, JobLifecycle, JobPhase,
    LateNotificationCount, MAX_PENDING_STEERING_GUIDANCE, RetryEvidenceCount, RevisionId,
    ScopeOutputState, SessionId, SessionLateNotificationCount, SessionStatus, SpliceAdmissibility,
};

const _: () = assert!(KERNEL_MAX_CONTEXT_ITEMS == MAX_CONTEXT_ITEMS);
const _: () = assert!(KERNEL_MAX_EVENTS == EventCapacity::MAX.as_u32() as usize);

/// Default outcome `GuardTag` (`1`) derived when entering a zero-port composite `Transition`.
pub const DEFAULT_COMPOSITE_ENTRY_OUTCOME: GuardTag = GuardTag::const_new::<1>();

/// One consumed input token: the kind of its port, the event that made it, and its context.
pub(crate) type ConsumedInput = (PortKind, EventId, ContextId);

verin::verus! {

    /// Closed transition input for a materialized `Job` lifecycle check.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum LifecycleAction {
        /// Submit a `Created` `Job`.
        Submit,
        /// Mark a `Submitted` `Job` as `Running`.
        MarkRunning,
        /// Mark a `Submitted` or `Running` `Job` as `InDoubt` with its `Fact::JobInDoubt` `EventId`.
        MarkInDoubt(EventId),
        /// Reconcile an `InDoubt` `Job` back to `Running`.
        ReconcileRunning,
        /// Record a cooperative cancellation signal on a `Submitted` or `Running` `Job`.
        RequestCancel(EventId),
        /// Acknowledge an active cancellation signal on a `Running` `Job`.
        AcknowledgeCancel {
            /// Correlated `Fact::CancelRequested` `EventId` echoed by the worker.
            cancel_event: EventId,
            /// Accepted `Fact::CancelAcknowledged` `EventId`.
            ack_event: EventId,
            /// Optional bounding wall-clock deadline carried onto `CancelObserved`.
            bounding_deadline: Option<EpochMillis>,
        },
        /// Complete a `Running` `Job` with an output `Token`.
        Succeed,
        /// Terminate an open `Job` without emitting data tokens.
        Fail(FailureKind),
        /// Supersede an uncancelled `InDoubt` or `Failed` `Job` with its evidence.
        Retry,
    }

    /// Verified output of one `Job` lifecycle transition.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct TransitionOutcome {
        /// Next [`JobLifecycle`] after the transition fires.
        pub next_lifecycle: JobLifecycle,
        /// `true` only when the transition authorizes emitting data tokens.
        pub emits_data_tokens: bool,
        /// Exact signed change to the active admission count (`-1`, `0`, or `+1`).
        pub admission_delta: i8,
    }

    impl TransitionOutcome {
        /// Return the projected coarse [`JobPhase`] of [`Self::next_lifecycle`].
        #[inline]
        #[must_use]
        pub const fn next_phase(self) -> (out: JobPhase)
            ensures
                out == self.next_lifecycle.spec_phase(),
        {
            self.next_lifecycle.phase()
        }
    }

    /// Closed structural role of a `ScopeInstance` for scope validation checks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ScopeRole {
        /// Root `ScopeInstance` installed by `StartSession`.
        Root,
        /// Child `ScopeInstance` opened by `EnterComposite`.
        Child,
    }

    /// Closed kernel operation targeting a `ScopeInstance`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ScopeAction {
        /// Materialize an atomic `Transition` into a `Created` `Job`.
        CreateJob,
        /// Enter a composite `Transition` to open a nested child `ScopeInstance`.
        EnterComposite,
        /// Reject entering a composite `Transition` without opening a child `ScopeInstance`.
        RejectCompositeEntry,
        /// Admit a pending dynamic `Splice` expansion into the scope's `WorkflowNet`.
        AdmitSplice,
        /// Reject an inadmissible pending dynamic `Splice` expansion in the scope.
        RejectSplice,
        /// Return a child `ScopeInstance`'s `exit` `Token` to its parent scope.
        ExitComposite,
    }

    /// Closed terminal resolution action targeting a pending dynamic `Splice` expansion.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ExpansionAction {
        /// Admit an admissible pending `Splice` under a strictly greater `RevisionId`.
        Admit,
        /// Reject an inadmissible pending `Splice` without mutating the `WorkflowNet`.
        Reject,
    }

    /// Admission capacity weight (`1` for admitted phases, `0` otherwise).
    pub open spec fn spec_admitted_weight(phase: JobPhase) -> int {
        if phase.spec_is_admitted() {
            1
        } else {
            0
        }
    }

    /// Spec equality predicate on two [`EventId`] values by producer and local sequence.
    pub open spec fn spec_event_ids_match(a: EventId, b: EventId) -> bool {
        a.spec_producer() == b.spec_producer() && a.spec_seq() == b.spec_seq()
    }

    /// Exec equality check on two [`EventId`] values verified against `spec_event_ids_match`.
    #[inline]
    #[must_use]
    pub const fn event_ids_match(a: EventId, b: EventId) -> (out: bool)
        ensures
            out == spec_event_ids_match(a, b),
    {
        *a.producer() == *b.producer() && *a.seq() == *b.seq()
    }

    /// Canonical specification of valid lowered `Job` lifecycle transitions.
    pub open spec fn spec_valid_transition(
        lifecycle: JobLifecycle,
        has_retry_evidence: bool,
        action: LifecycleAction,
    ) -> Option<TransitionOutcome> {
        match (lifecycle, action) {
            (JobLifecycle::Created, LifecycleAction::Submit) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Submitted { cancel_request: None },
                emits_data_tokens: false,
                admission_delta: 1i8,
            }),
            (JobLifecycle::Submitted { cancel_request }, LifecycleAction::MarkRunning)
            | (JobLifecycle::InDoubt { cancel_request, .. }, LifecycleAction::ReconcileRunning) => {
                Some(TransitionOutcome {
                    next_lifecycle: JobLifecycle::Running { cancel_request },
                    emits_data_tokens: false,
                    admission_delta: 0i8,
                })
            }
            (
                JobLifecycle::Submitted { cancel_request }
                | JobLifecycle::Running { cancel_request },
                LifecycleAction::MarkInDoubt(in_doubt_event),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::InDoubt { in_doubt_event, cancel_request },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobLifecycle::Submitted { cancel_request: None },
                LifecycleAction::RequestCancel(cancel_event),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Submitted { cancel_request: Some(cancel_event) },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobLifecycle::Running { cancel_request: None },
                LifecycleAction::RequestCancel(cancel_event),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Running { cancel_request: Some(cancel_event) },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobLifecycle::Running { cancel_request: Some(expected) },
                LifecycleAction::AcknowledgeCancel { cancel_event, ack_event, bounding_deadline },
            ) if spec_event_ids_match(cancel_event, expected) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::CancelObserved {
                    cancel_event: expected,
                    ack_event,
                    bounding_deadline,
                },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (JobLifecycle::Running { cancel_request }, LifecycleAction::Succeed) => {
                Some(TransitionOutcome {
                    next_lifecycle: JobLifecycle::Succeeded { cancel_request },
                    emits_data_tokens: true,
                    admission_delta: -1i8,
                })
            }
            (
                JobLifecycle::CancelObserved { cancel_event, .. },
                LifecycleAction::Fail(FailureKind::Cancelled),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Cancelled { cancel_request: Some(cancel_event) },
                emits_data_tokens: false,
                admission_delta: -1i8,
            }),
            (
                JobLifecycle::CancelObserved { cancel_event, .. },
                LifecycleAction::Fail(FailureKind::TimedOut),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Failed { cancel_request: Some(cancel_event) },
                emits_data_tokens: false,
                admission_delta: -1i8,
            }),
            (JobLifecycle::Created, LifecycleAction::Fail(reason)) => Some(TransitionOutcome {
                next_lifecycle: match reason {
                    FailureKind::Cancelled => JobLifecycle::Cancelled { cancel_request: None },
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut => JobLifecycle::Failed { cancel_request: None },
                },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobLifecycle::Submitted { cancel_request }
                | JobLifecycle::Running { cancel_request }
                | JobLifecycle::InDoubt { cancel_request, .. },
                LifecycleAction::Fail(reason),
            ) => Some(TransitionOutcome {
                next_lifecycle: match reason {
                    FailureKind::Cancelled => JobLifecycle::Cancelled { cancel_request },
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut => JobLifecycle::Failed { cancel_request },
                },
                emits_data_tokens: false,
                admission_delta: -1i8,
            }),
            (JobLifecycle::Failed { cancel_request: None }, LifecycleAction::Retry)
                if has_retry_evidence =>
            {
                Some(TransitionOutcome {
                    next_lifecycle: JobLifecycle::Retried,
                    emits_data_tokens: false,
                    admission_delta: 0i8,
                })
            }
            (JobLifecycle::InDoubt { cancel_request: None, .. }, LifecycleAction::Retry)
                if has_retry_evidence =>
            {
                Some(TransitionOutcome {
                    next_lifecycle: JobLifecycle::Retried,
                    emits_data_tokens: false,
                    admission_delta: -1i8,
                })
            }
            _ => None,
        }
    }

    /// Check one lowered `Job` lifecycle transition and return its verified outcome.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "Verus transition table and specification clauses span over 100 source lines"
    )]
    pub const fn check_phase_transition(
        lifecycle: JobLifecycle,
        has_retry_evidence: bool,
        action: LifecycleAction,
    ) -> (out: Option<TransitionOutcome>)
        ensures
            out == spec_valid_transition(lifecycle, has_retry_evidence, action),
            out matches Some(res) ==> (res.emits_data_tokens ==> action == LifecycleAction::Succeed),
            (lifecycle.spec_phase() == JobPhase::CancelObserved && action == LifecycleAction::Succeed)
                ==> out is None,
            (lifecycle.spec_phase() == JobPhase::CancelObserved
                && action matches LifecycleAction::MarkInDoubt(_))
                ==> out is None,
            (action == LifecycleAction::Retry && !has_retry_evidence) ==> out is None,
            (action == LifecycleAction::Retry && lifecycle.spec_is_cancel_requested()) ==> out is None,
            out matches Some(res) ==> (
                res.next_lifecycle.spec_phase() == JobPhase::Running
                    ==> (lifecycle.spec_phase() == JobPhase::Submitted
                        || lifecycle.spec_phase() == JobPhase::InDoubt
                        || (lifecycle.spec_phase() == JobPhase::Running
                            && action matches LifecycleAction::RequestCancel(_)))
            ),
            out matches Some(res) ==> (
                spec_admitted_weight(res.next_lifecycle.spec_phase())
                    - spec_admitted_weight(lifecycle.spec_phase())
                    == res.admission_delta as int
            ),
    {
        match (lifecycle, action) {
            (JobLifecycle::Created, LifecycleAction::Submit) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Submitted { cancel_request: None },
                emits_data_tokens: false,
                admission_delta: 1i8,
            }),
            (JobLifecycle::Submitted { cancel_request }, LifecycleAction::MarkRunning)
            | (JobLifecycle::InDoubt { cancel_request, .. }, LifecycleAction::ReconcileRunning) => {
                Some(TransitionOutcome {
                    next_lifecycle: JobLifecycle::Running { cancel_request },
                    emits_data_tokens: false,
                    admission_delta: 0i8,
                })
            }
            (
                JobLifecycle::Submitted { cancel_request }
                | JobLifecycle::Running { cancel_request },
                LifecycleAction::MarkInDoubt(in_doubt_event),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::InDoubt { in_doubt_event, cancel_request },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobLifecycle::Submitted { cancel_request: None },
                LifecycleAction::RequestCancel(cancel_event),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Submitted { cancel_request: Some(cancel_event) },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobLifecycle::Running { cancel_request: None },
                LifecycleAction::RequestCancel(cancel_event),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Running { cancel_request: Some(cancel_event) },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobLifecycle::Running { cancel_request: Some(expected) },
                LifecycleAction::AcknowledgeCancel { cancel_event, ack_event, bounding_deadline },
            ) if event_ids_match(cancel_event, expected) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::CancelObserved {
                    cancel_event: expected,
                    ack_event,
                    bounding_deadline,
                },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (JobLifecycle::Running { cancel_request }, LifecycleAction::Succeed) => {
                Some(TransitionOutcome {
                    next_lifecycle: JobLifecycle::Succeeded { cancel_request },
                    emits_data_tokens: true,
                    admission_delta: -1i8,
                })
            }
            (
                JobLifecycle::CancelObserved { cancel_event, .. },
                LifecycleAction::Fail(FailureKind::Cancelled),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Cancelled { cancel_request: Some(cancel_event) },
                emits_data_tokens: false,
                admission_delta: -1i8,
            }),
            (
                JobLifecycle::CancelObserved { cancel_event, .. },
                LifecycleAction::Fail(FailureKind::TimedOut),
            ) => Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Failed { cancel_request: Some(cancel_event) },
                emits_data_tokens: false,
                admission_delta: -1i8,
            }),
            (JobLifecycle::Created, LifecycleAction::Fail(reason)) => Some(TransitionOutcome {
                next_lifecycle: match reason {
                    FailureKind::Cancelled => JobLifecycle::Cancelled { cancel_request: None },
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut => JobLifecycle::Failed { cancel_request: None },
                },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobLifecycle::Submitted { cancel_request }
                | JobLifecycle::Running { cancel_request }
                | JobLifecycle::InDoubt { cancel_request, .. },
                LifecycleAction::Fail(reason),
            ) => Some(TransitionOutcome {
                next_lifecycle: match reason {
                    FailureKind::Cancelled => JobLifecycle::Cancelled { cancel_request },
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut => JobLifecycle::Failed { cancel_request },
                },
                emits_data_tokens: false,
                admission_delta: -1i8,
            }),
            (JobLifecycle::Failed { cancel_request: None }, LifecycleAction::Retry)
                if has_retry_evidence =>
            {
                Some(TransitionOutcome {
                    next_lifecycle: JobLifecycle::Retried,
                    emits_data_tokens: false,
                    admission_delta: 0i8,
                })
            }
            (JobLifecycle::InDoubt { cancel_request: None, .. }, LifecycleAction::Retry)
                if has_retry_evidence =>
            {
                Some(TransitionOutcome {
                    next_lifecycle: JobLifecycle::Retried,
                    emits_data_tokens: false,
                    admission_delta: -1i8,
                })
            }
            _ => None,
        }
    }

    /// Spec predicate: `true` iff `lifecycle` is `CancelObserved` with a bounding
    /// deadline that has been reached or passed by `now`.
    pub open spec fn spec_cancel_observed_deadline_expired(
        lifecycle: JobLifecycle,
        now: EpochMillis,
    ) -> bool {
        match lifecycle {
            JobLifecycle::CancelObserved { bounding_deadline: Some(deadline), .. } => {
                now.spec_millis() >= deadline.spec_millis()
            }
            _ => false,
        }
    }

    /// Return `true` iff `lifecycle` is `CancelObserved` with a bounding deadline
    /// reached or passed by `now`.
    #[inline]
    #[must_use]
    pub const fn check_cancel_observed_deadline_expired(
        lifecycle: JobLifecycle,
        now: EpochMillis,
    ) -> (out: bool)
        ensures
            out == spec_cancel_observed_deadline_expired(lifecycle, now),
    {
        match lifecycle {
            JobLifecycle::CancelObserved { bounding_deadline: Some(deadline), .. } => {
                now.has_reached(deadline)
            }
            _ => false,
        }
    }

    /// Check that `proposed` is strictly greater than `current`.
    #[inline]
    #[must_use]
    pub const fn check_revision_strictly_increasing(
        current: RevisionId,
        proposed: RevisionId,
    ) -> (out: bool)
        ensures
            out <==> proposed@ > current@,
    {
        proposed.as_u64() > current.as_u64()
    }

    /// Prove that only `LifecycleAction::Succeed` authorizes emitting data tokens.
    pub proof fn only_succeed_emits_data_tokens(
        lifecycle: JobLifecycle,
        has_retry_evidence: bool,
        action: LifecycleAction,
    )
        ensures
            spec_valid_transition(lifecycle, has_retry_evidence, action)
                matches Some(res) ==> (
                    res.emits_data_tokens
                        ==> (action == LifecycleAction::Succeed
                            && res.next_lifecycle.spec_phase() == JobPhase::Succeeded)
                ),
    {
    }

    /// Prove that `JobLifecycle::CancelObserved` forbids `LifecycleAction::Succeed`.
    pub proof fn observed_cancel_forbids_success(
        cancel_event: EventId,
        ack_event: EventId,
        bounding_deadline: Option<EpochMillis>,
        has_retry_evidence: bool,
    )
        ensures
            spec_valid_transition(
                JobLifecycle::CancelObserved { cancel_event, ack_event, bounding_deadline },
                has_retry_evidence,
                LifecycleAction::Succeed,
            ) is None,
    {
    }

    /// Prove that `JobLifecycle::CancelObserved` forbids `LifecycleAction::MarkInDoubt`
    /// so observed cancellation cannot re-enter `Running` through `InDoubt`.
    pub proof fn observed_cancel_forbids_in_doubt(
        cancel_event: EventId,
        ack_event: EventId,
        bounding_deadline: Option<EpochMillis>,
        in_doubt_event: EventId,
        has_retry_evidence: bool,
    )
        ensures
            spec_valid_transition(
                JobLifecycle::CancelObserved { cancel_event, ack_event, bounding_deadline },
                has_retry_evidence,
                LifecycleAction::MarkInDoubt(in_doubt_event),
            ) is None,
    {
    }

    /// Prove that `LifecycleAction::Retry` requires accepted retry safety evidence.
    pub proof fn retry_requires_accepted_evidence(lifecycle: JobLifecycle)
        ensures
            spec_valid_transition(lifecycle, false, LifecycleAction::Retry) is None,
    {
    }

    /// Only eligible jobs can be replaced. The superseded job has no further transitions.
    pub proof fn retry_is_final(
        lifecycle: JobLifecycle,
        evidence: bool,
        next: LifecycleAction,
    )
        ensures
            (spec_valid_transition(lifecycle, evidence, LifecycleAction::Retry) is Some)
                <==> lifecycle.spec_can_retry() && evidence,
            spec_valid_transition(lifecycle, evidence, LifecycleAction::Retry)
                matches Some(result) ==> (
                    result.next_lifecycle == JobLifecycle::Retried
                    && !result.emits_data_tokens
                    && spec_valid_transition(result.next_lifecycle, true, next) is None
                    && spec_valid_transition(result.next_lifecycle, false, next) is None
                ),
            matches!(lifecycle.spec_phase(), JobPhase::Succeeded | JobPhase::Cancelled | JobPhase::Retried)
                ==> spec_valid_transition(lifecycle, evidence, LifecycleAction::Retry) is None,
    {
    }

    /// Prove that an active `CancelRequested` signal forbids `LifecycleAction::Retry`
    /// so no replacement `Job` can descend from a cancelled `Job` lineage.
    pub proof fn cancel_requested_forbids_retry(
        lifecycle: JobLifecycle,
        has_retry_evidence: bool,
    )
        requires
            lifecycle.spec_is_cancel_requested(),
        ensures
            spec_valid_transition(lifecycle, has_retry_evidence, LifecycleAction::Retry) is None,
    {
    }

    /// Prove that `LifecycleAction::AcknowledgeCancel` requires a matching held
    /// `Fact::CancelRequested` `EventId` on a `Running` `Job`.
    pub proof fn cancel_ack_requires_matching_request(
        lifecycle: JobLifecycle,
        cancel_event: EventId,
        ack_event: EventId,
        bounding_deadline: Option<EpochMillis>,
        has_retry_evidence: bool,
    )
        ensures
            spec_valid_transition(
                lifecycle,
                has_retry_evidence,
                LifecycleAction::AcknowledgeCancel { cancel_event, ack_event, bounding_deadline },
            ) matches Some(res) ==> (
                lifecycle matches JobLifecycle::Running { cancel_request: Some(expected) }
                    && spec_event_ids_match(cancel_event, expected)
                    && res.next_lifecycle == JobLifecycle::CancelObserved {
                        cancel_event: expected,
                        ack_event,
                        bounding_deadline,
                    }
            ),
    {
    }

    /// Prove that any `CancelObserved` `Job` whose bounding deadline has been reached
    /// terminates cleanly via `LifecycleAction::Fail(FailureKind::TimedOut)` and frees
    /// its admission unit without emitting data tokens.
    pub proof fn expired_cancel_observed_terminates_as_timed_out(
        lifecycle: JobLifecycle,
        now: EpochMillis,
        has_retry_evidence: bool,
    )
        requires
            spec_cancel_observed_deadline_expired(lifecycle, now),
        ensures
            spec_valid_transition(
                lifecycle,
                has_retry_evidence,
                LifecycleAction::Fail(FailureKind::TimedOut),
            ) matches Some(res)
                && res.next_lifecycle.spec_phase() == JobPhase::Failed
                && !res.next_lifecycle.spec_is_open()
                && !res.emits_data_tokens
                && res.admission_delta == -1i8,
    {
    }

    /// Specification predicate: `true` when `phase` is a terminal non-success phase
    /// eligible to audit late worker notifications (`Retried`, `Failed`, or `Cancelled`).
    pub open spec fn spec_accepts_late_notification_phase(phase: JobPhase) -> bool {
        matches!(phase, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled)
    }

    /// Canonical specification of bounded per-job late notification admission.
    pub open spec fn spec_valid_late_notification(
        phase: JobPhase,
        recorded_count: LateNotificationCount,
    ) -> bool {
        spec_accepts_late_notification_phase(phase) && recorded_count.spec_can_record()
    }

    /// Check whether a `Job` in `phase` with `recorded_count` late notifications may
    /// record one more durable late notification, returning the incremented count when valid.
    #[inline]
    #[must_use]
    pub fn check_late_notification_allowed(
        phase: JobPhase,
        recorded_count: LateNotificationCount,
    ) -> (out: Option<LateNotificationCount>)
        ensures
            spec_valid_late_notification(phase, recorded_count) <==> out is Some,
            out matches Some(next) ==> (
                spec_accepts_late_notification_phase(phase)
                    && next@ == recorded_count@ + 1
                    && next@ <= 64
            ),
            !spec_accepts_late_notification_phase(phase) ==> out is None,
            !recorded_count.spec_can_record() ==> out is None,
    {
        if matches!(phase, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled) {
            recorded_count.increment()
        } else {
            None
        }
    }

    /// Prove that non-terminal and `Succeeded` phases forbid recording late notifications.
    pub proof fn late_notification_requires_terminal_non_success(
        phase: JobPhase,
        recorded_count: LateNotificationCount,
    )
        requires
            !spec_accepts_late_notification_phase(phase),
        ensures
            !spec_valid_late_notification(phase, recorded_count),
    {
    }

    /// Prove that reaching `LateNotificationCount::MAX` (`64`) forbids additional late notifications.
    pub proof fn late_notification_respects_per_job_bound(
        phase: JobPhase,
        recorded_count: LateNotificationCount,
    )
        requires
            !recorded_count.spec_can_record(),
        ensures
            !spec_valid_late_notification(phase, recorded_count),
    {
    }

    /// Canonical specification of bounded per-job and session-wide late notification admission.
    pub open spec fn spec_valid_session_late_notification(
        phase: JobPhase,
        job_count: LateNotificationCount,
        session_count: SessionLateNotificationCount,
    ) -> bool {
        spec_valid_late_notification(phase, job_count) && session_count.spec_can_record()
    }

    /// Check whether a `Job` in `phase` with `job_count` per-job and `session_count`
    /// session-wide late notifications may record one more durable late notification.
    #[inline]
    #[must_use]
    pub fn check_session_late_notification_allowed(
        phase: JobPhase,
        job_count: LateNotificationCount,
        session_count: SessionLateNotificationCount,
    ) -> (out: Option<(LateNotificationCount, SessionLateNotificationCount)>)
        ensures
            spec_valid_session_late_notification(phase, job_count, session_count) <==> out is Some,
            out matches Some((next_job, next_session)) ==> (
                spec_accepts_late_notification_phase(phase)
                    && next_job@ == job_count@ + 1
                    && next_job@ <= 64
                    && next_session@ == session_count@ + 1
                    && next_session@ <= 512
            ),
            !spec_accepts_late_notification_phase(phase) ==> out is None,
            !job_count.spec_can_record() ==> out is None,
            !session_count.spec_can_record() ==> out is None,
    {
        match (check_late_notification_allowed(phase, job_count), session_count.increment()) {
            (Some(next_job), Some(next_session)) => Some((next_job, next_session)),
            _ => None,
        }
    }

    /// Prove that reaching `SessionLateNotificationCount::MAX` (`512`) forbids additional
    /// late notifications across the entire session regardless of per-job count.
    pub proof fn late_notification_respects_session_bound(
        phase: JobPhase,
        job_count: LateNotificationCount,
        session_count: SessionLateNotificationCount,
    )
        requires
            !session_count.spec_can_record(),
        ensures
            !spec_valid_session_late_notification(phase, job_count, session_count),
    {
    }

    /// Canonical specification of bounded per-job retry-safety evidence admission.
    pub open spec fn spec_valid_retry_evidence(
        lifecycle: JobLifecycle,
        recorded_count: RetryEvidenceCount,
    ) -> bool {
        lifecycle.spec_phase() == JobPhase::InDoubt && lifecycle.spec_can_retry()
            && recorded_count.spec_can_record()
    }

    /// Check whether a `Job` in `lifecycle` with `recorded_count` evidence records may
    /// record one more durable `RetryEvidenceRecorded` fact, returning the incremented
    /// count when valid.
    #[inline]
    #[must_use]
    pub fn check_retry_evidence_allowed(
        lifecycle: JobLifecycle,
        recorded_count: RetryEvidenceCount,
    ) -> (out: Option<RetryEvidenceCount>)
        ensures
            spec_valid_retry_evidence(lifecycle, recorded_count) <==> out is Some,
            out matches Some(next) ==> (
                lifecycle.spec_can_retry()
                    && next@ == recorded_count@ + 1
                    && next@ <= 16
            ),
            !lifecycle.spec_can_retry() ==> out is None,
            !recorded_count.spec_can_record() ==> out is None,
    {
        if matches!(lifecycle, JobLifecycle::InDoubt { cancel_request: None, .. }) {
            recorded_count.increment()
        } else {
            None
        }
    }

    /// Prove that non-`InDoubt` lifecycle states forbid recording retry-safety evidence.
    pub proof fn retry_evidence_requires_in_doubt(
        lifecycle: JobLifecycle,
        recorded_count: RetryEvidenceCount,
    )
        requires
            lifecycle.spec_phase() != JobPhase::InDoubt,
        ensures
            !spec_valid_retry_evidence(lifecycle, recorded_count),
    {
    }

    /// Prove that an active `CancelRequested` signal forbids recording retry-safety evidence.
    pub proof fn retry_evidence_forbids_cancel_requested(
        lifecycle: JobLifecycle,
        recorded_count: RetryEvidenceCount,
    )
        requires
            lifecycle.spec_is_cancel_requested(),
        ensures
            !spec_valid_retry_evidence(lifecycle, recorded_count),
    {
    }

    /// Prove that reaching `RetryEvidenceCount::MAX` (`16`) forbids additional evidence records.
    pub proof fn retry_evidence_respects_per_job_bound(
        lifecycle: JobLifecycle,
        recorded_count: RetryEvidenceCount,
    )
        requires
            !recorded_count.spec_can_record(),
        ensures
            !spec_valid_retry_evidence(lifecycle, recorded_count),
    {
    }

    /// Prove that reaching `JobPhase::Running` from another phase requires `Submitted` or `InDoubt`.
    pub proof fn running_requires_submitted_or_in_doubt(
        lifecycle: JobLifecycle,
        has_retry_evidence: bool,
        action: LifecycleAction,
    )
        ensures
            spec_valid_transition(lifecycle, has_retry_evidence, action)
                matches Some(res) ==> (
                    res.next_lifecycle.spec_phase() == JobPhase::Running
                        ==> (lifecycle.spec_phase() == JobPhase::Submitted
                            || lifecycle.spec_phase() == JobPhase::InDoubt
                            || (lifecycle.spec_phase() == JobPhase::Running
                                && action matches LifecycleAction::RequestCancel(_)))
                ),
    {
    }

    /// Prove that every valid transition preserves exact admission count delta.
    pub proof fn admission_delta_exact(
        lifecycle: JobLifecycle,
        has_retry_evidence: bool,
        action: LifecycleAction,
    )
        ensures
            spec_valid_transition(lifecycle, has_retry_evidence, action)
                matches Some(res)
                ==> spec_admitted_weight(res.next_lifecycle.spec_phase())
                    - spec_admitted_weight(lifecycle.spec_phase())
                    == res.admission_delta as int,
    {
    }

    /// Canonical specification of valid `ScopeInstance` operations by role and output-return state.
    ///
    /// `ExitComposite` requires `ScopeRole::Child` and is valid in both
    /// `ScopeOutputState::Pending` and `ScopeOutputState::Returned`, advancing
    /// monotonically to `ScopeOutputState::Returned` so multi-token child `exit`
    /// places forward every `Token` isomorphically to root and `Splice`. All
    /// remaining operations (`CreateJob`, `EnterComposite`, `RejectCompositeEntry`,
    /// `AdmitSplice`, `RejectSplice`) preserve the current `ScopeOutputState` so
    /// nested `Terminal` side-branches and concurrent sibling branches execute
    /// identically to the root `WorkflowNet`.
    pub open spec fn spec_valid_scope_action(
        output_state: ScopeOutputState,
        role: ScopeRole,
        action: ScopeAction,
    ) -> Option<ScopeOutputState> {
        match action {
            ScopeAction::CreateJob
            | ScopeAction::EnterComposite
            | ScopeAction::RejectCompositeEntry
            | ScopeAction::AdmitSplice
            | ScopeAction::RejectSplice => Some(output_state),
            ScopeAction::ExitComposite => match role {
                ScopeRole::Child => Some(ScopeOutputState::Returned),
                ScopeRole::Root => None,
            },
        }
    }

    /// Check one `ScopeInstance` operation and return the next [`ScopeOutputState`] if valid.
    #[inline]
    #[must_use]
    pub const fn check_scope_action(
        output_state: ScopeOutputState,
        role: ScopeRole,
        action: ScopeAction,
    ) -> (out: Option<ScopeOutputState>)
        ensures
            out == spec_valid_scope_action(output_state, role, action),
            (action == ScopeAction::ExitComposite && role == ScopeRole::Root) ==> out is None,
            (action == ScopeAction::ExitComposite && role == ScopeRole::Child)
                ==> out == Some(ScopeOutputState::Returned),
            (action != ScopeAction::ExitComposite) ==> out == Some(output_state),
    {
        match action {
            ScopeAction::CreateJob
            | ScopeAction::EnterComposite
            | ScopeAction::RejectCompositeEntry
            | ScopeAction::AdmitSplice
            | ScopeAction::RejectSplice => Some(output_state),
            ScopeAction::ExitComposite => match role {
                ScopeRole::Child => Some(ScopeOutputState::Returned),
                ScopeRole::Root => None,
            },
        }
    }

    /// Prove that `ExitComposite` on a child `ScopeInstance` is valid in both
    /// `Pending` and `Returned` states and transitions monotonically to `Returned`.
    pub proof fn child_exit_monotone_returned(output_state: ScopeOutputState)
        ensures
            spec_valid_scope_action(
                output_state,
                ScopeRole::Child,
                ScopeAction::ExitComposite,
            ) == Some(ScopeOutputState::Returned),
    {
    }

    /// Prove that `ExitComposite` is always forbidden on the root `ScopeInstance`.
    pub proof fn root_scope_forbids_exit_composite(output_state: ScopeOutputState)
        ensures
            spec_valid_scope_action(output_state, ScopeRole::Root, ScopeAction::ExitComposite)
                is None,
    {
    }

    /// Prove that returning composite output never blocks remaining transitions or splices.
    pub proof fn returned_output_preserves_remaining_work(
        output_state: ScopeOutputState,
        role: ScopeRole,
        action: ScopeAction,
    )
        requires
            action != ScopeAction::ExitComposite,
        ensures
            spec_valid_scope_action(output_state, role, action) == Some(output_state),
    {
    }

    /// Prove that `RejectCompositeEntry` remains valid in both `Pending` and `Returned` scopes.
    pub proof fn reject_composite_entry_preserves_output_state(
        output_state: ScopeOutputState,
        role: ScopeRole,
    )
        ensures
            spec_valid_scope_action(output_state, role, ScopeAction::RejectCompositeEntry)
                == Some(output_state),
    {
    }

    /// Prove that strictly increasing revisions are irreflexive and transitive.
    pub proof fn revision_strictly_increasing(
        first: RevisionId,
        second: RevisionId,
        third: RevisionId,
    )
        requires
            second@ > first@,
            third@ > second@,
        ensures
            third@ > first@,
            first@ != second@,
            second@ != third@,
            first@ != third@,
    {
    }

    /// Compute effective [`SpliceAdmissibility`] from structural splice validity
    /// and the highest assigned `RevisionId`.
    #[inline]
    #[must_use]
    pub const fn check_splice_admissibility(
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
    ) -> (out: SpliceAdmissibility)
        ensures
            out.spec_is_admissible()
                <==> (structural_admissibility.spec_is_admissible()
                    && highest_revision.spec_has_next()),
    {
        if structural_admissibility.is_admissible() && highest_revision.has_next() {
            SpliceAdmissibility::Admissible
        } else {
            SpliceAdmissibility::Inadmissible
        }
    }

    /// Canonical specification of valid pending `Splice` expansion resolution transitions.
    ///
    /// Every `ExpansionState::Pending` proposal resolves into exactly one terminal state:
    /// `ExpansionState::Admitted` when structurally admissible and a strictly greater
    /// `RevisionId` exists below `RevisionId::MAX`, or `ExpansionState::Rejected` when
    /// structurally inadmissible or revision space is exhausted. Once resolved, no further
    /// resolution action succeeds.
    pub open spec fn spec_valid_expansion_resolution(
        state: ExpansionState,
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        action: ExpansionAction,
    ) -> Option<ExpansionState> {
        let effectively_admissible =
            structural_admissibility.spec_is_admissible() && highest_revision.spec_has_next();
        match (state, effectively_admissible, action) {
            (ExpansionState::Pending, true, ExpansionAction::Admit) => {
                Some(ExpansionState::Admitted)
            }
            (ExpansionState::Pending, false, ExpansionAction::Reject) => {
                Some(ExpansionState::Rejected)
            }
            _ => None,
        }
    }

    /// Check one pending `Splice` expansion resolution action and return its terminal [`ExpansionState`].
    #[inline]
    #[must_use]
    pub const fn check_expansion_resolution(
        state: ExpansionState,
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        action: ExpansionAction,
    ) -> (out: Option<ExpansionState>)
        ensures
            out == spec_valid_expansion_resolution(
                state,
                structural_admissibility,
                highest_revision,
                action,
            ),
            state.spec_is_resolved() ==> out is None,
            (action == ExpansionAction::Admit
                && (!structural_admissibility.spec_is_admissible()
                    || !highest_revision.spec_has_next()))
                ==> out is None,
            (action == ExpansionAction::Reject
                && structural_admissibility.spec_is_admissible()
                && highest_revision.spec_has_next())
                ==> out is None,
            out matches Some(next) ==> (state == ExpansionState::Pending && next.spec_is_resolved()),
    {
        match (
            state,
            check_splice_admissibility(structural_admissibility, highest_revision),
            action,
        ) {
            (
                ExpansionState::Pending,
                SpliceAdmissibility::Admissible,
                ExpansionAction::Admit,
            ) => Some(ExpansionState::Admitted),
            (
                ExpansionState::Pending,
                SpliceAdmissibility::Inadmissible,
                ExpansionAction::Reject,
            ) => Some(ExpansionState::Rejected),
            _ => None,
        }
    }

    /// Prove that every resolved expansion rejects all subsequent resolution attempts.
    pub proof fn expansion_resolves_at_most_once(
        state: ExpansionState,
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        action: ExpansionAction,
    )
        requires
            state.spec_is_resolved(),
        ensures
            spec_valid_expansion_resolution(
                state,
                structural_admissibility,
                highest_revision,
                action,
            ) is None,
    {
    }

    /// Prove that every pending expansion has a unique valid terminal action for any
    /// structural admissibility and `highest_revision`, and admission implies a strictly
    /// greater `RevisionId` exists.
    pub proof fn pending_expansion_has_unique_valid_action(
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
    )
        ensures
            (spec_valid_expansion_resolution(
                ExpansionState::Pending,
                structural_admissibility,
                highest_revision,
                ExpansionAction::Admit,
            ) == Some(ExpansionState::Admitted)
                && highest_revision.spec_has_next()
                && spec_valid_expansion_resolution(
                    ExpansionState::Pending,
                    structural_admissibility,
                    highest_revision,
                    ExpansionAction::Reject,
                ) is None)
                || (spec_valid_expansion_resolution(
                    ExpansionState::Pending,
                    structural_admissibility,
                    highest_revision,
                    ExpansionAction::Reject,
                ) == Some(ExpansionState::Rejected)
                    && spec_valid_expansion_resolution(
                        ExpansionState::Pending,
                        structural_admissibility,
                        highest_revision,
                        ExpansionAction::Admit,
                    ) is None),
    {
    }

    /// Prove that exhausting `RevisionId::MAX` precludes any strictly greater revision
    /// and uniquely selects `ExpansionAction::Reject` for every pending expansion.
    pub proof fn revision_exhaustion_uniquely_rejects_pending_expansion(
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        proposed: RevisionId,
    )
        requires
            !highest_revision.spec_has_next(),
            proposed@ <= 9_223_372_036_854_775_807,
        ensures
            !(proposed@ > highest_revision@),
            spec_valid_expansion_resolution(
                ExpansionState::Pending,
                structural_admissibility,
                highest_revision,
                ExpansionAction::Admit,
            ) is None,
            spec_valid_expansion_resolution(
                ExpansionState::Pending,
                structural_admissibility,
                highest_revision,
                ExpansionAction::Reject,
            ) == Some(ExpansionState::Rejected),
    {
    }

    /// Prove that every valid expansion resolution moves strictly from `Pending` to a resolved state.
    pub proof fn expansion_resolution_always_terminates(
        state: ExpansionState,
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        action: ExpansionAction,
    )
        ensures
            spec_valid_expansion_resolution(
                state,
                structural_admissibility,
                highest_revision,
                action,
            ) matches Some(next)
                ==> (state == ExpansionState::Pending && next.spec_is_resolved()),
    {
    }

    /// Canonical specification of authoritative composite entry `GuardTag` derivation
    /// from consumed parent `Token` tags in declared input-port order.
    ///
    /// When at least one parent `Token` is consumed, the derived entry outcome equals
    /// the first consumed `Token`'s `GuardTag`. When zero `Token`s are consumed, the
    /// derived entry outcome equals `default_outcome`.
    pub open spec fn spec_composite_entry_outcome(
        consumed_tags: Seq<GuardTag>,
        default_outcome: GuardTag,
    ) -> GuardTag {
        if consumed_tags.len() > 0 {
            consumed_tags[0]
        } else {
            default_outcome
        }
    }

    /// Canonical specification of composite entry `GuardTag` derivation from an
    /// optional first consumed parent `Token` tag.
    pub open spec fn spec_composite_entry_outcome_from_first(
        first_consumed_tag: Option<GuardTag>,
        default_outcome: GuardTag,
    ) -> GuardTag {
        match first_consumed_tag {
            Some(tag) => tag,
            None => default_outcome,
        }
    }

    /// Derive the authoritative composite entry `GuardTag` from the optional first
    /// consumed parent `Token` tag and `default_outcome`.
    #[inline]
    #[must_use]
    pub const fn check_composite_entry_outcome(
        first_consumed_tag: Option<GuardTag>,
        default_outcome: GuardTag,
    ) -> (out: GuardTag)
        ensures
            out == spec_composite_entry_outcome_from_first(first_consumed_tag, default_outcome),
            first_consumed_tag matches Some(tag) ==> out == tag,
            first_consumed_tag is None ==> out == default_outcome,
    {
        match first_consumed_tag {
            Some(tag) => tag,
            None => default_outcome,
        }
    }

    /// Prove that deriving from `first_consumed_tag` agrees with the full port-order
    /// `Seq<GuardTag>` specification for every consumed tag sequence.
    pub proof fn composite_entry_outcome_first_tag_consistency(
        consumed_tags: Seq<GuardTag>,
        default_outcome: GuardTag,
    )
        ensures
            spec_composite_entry_outcome_from_first(
                if consumed_tags.len() > 0 {
                    Some(consumed_tags[0])
                } else {
                    None
                },
                default_outcome,
            ) == spec_composite_entry_outcome(consumed_tags, default_outcome),
    {
    }

    /// Prove that non-empty composite inputs always derive the first consumed `GuardTag`
    /// and ignore trailing input ports.
    pub proof fn composite_entry_outcome_uses_first_and_ignores_trailing(
        left: Seq<GuardTag>,
        right: Seq<GuardTag>,
        default_outcome: GuardTag,
    )
        requires
            left.len() > 0,
            right.len() > 0,
            left[0] == right[0],
        ensures
            spec_composite_entry_outcome(left, default_outcome) == left[0],
            spec_composite_entry_outcome(left, default_outcome)
                == spec_composite_entry_outcome(right, default_outcome),
    {
    }

    /// Prove that zero-port composite entry always derives `default_outcome`.
    pub proof fn composite_entry_outcome_uses_default_when_empty(default_outcome: GuardTag)
        ensures
            spec_composite_entry_outcome(Seq::empty(), default_outcome) == default_outcome,
    {
    }

    /// Prove that any claimed outcome differing from the authoritative derived outcome
    /// contradicts both the non-empty first-port rule and the empty default rule.
    pub proof fn composite_entry_outcome_rejects_forgery(
        consumed_tags: Seq<GuardTag>,
        default_outcome: GuardTag,
        claimed_outcome: GuardTag,
    )
        requires
            claimed_outcome != spec_composite_entry_outcome(consumed_tags, default_outcome),
        ensures
            consumed_tags.len() > 0 ==> claimed_outcome != consumed_tags[0],
            consumed_tags.len() == 0 ==> claimed_outcome != default_outcome,
    {
    }

    /// Local mirror of `symbiote_context::MAX_CONTEXT_ITEMS` verified at compile time.
    pub const KERNEL_MAX_CONTEXT_ITEMS: usize = 256;

    /// Mathematical sum of the first `count` delta lengths in `lens`.
    pub open spec fn spec_sum_upto(lens: Seq<usize>, count: int) -> int
        decreases count,
    {
        if count <= 0 || lens.len() == 0 {
            0
        } else {
            spec_sum_upto(lens, count - 1) + lens[count - 1] as int
        }
    }

    /// Mathematical sum of all delta lengths in `lens`.
    pub open spec fn spec_sum(lens: Seq<usize>) -> int {
        spec_sum_upto(lens, lens.len() as int)
    }

    /// Prove that partial sums of non-negative `usize` lengths are monotonically non-decreasing.
    proof fn lemma_sum_upto_mono(lens: Seq<usize>, lo: int, hi: int)
        requires
            0 <= lo && lo <= hi && hi <= lens.len(),
        ensures
            spec_sum_upto(lens, lo) <= spec_sum_upto(lens, hi),
        decreases hi - lo,
    {
        if lo < hi {
            lemma_sum_upto_mono(lens, lo, hi - 1);
            assert(lens[hi - 1] as int >= 0);
        }
    }

    /// Compute the exact bounded sum of provenance-deduplicated ancestor delta
    /// lengths, returning `None` when the mathematical total exceeds
    /// [`KERNEL_MAX_CONTEXT_ITEMS`] (`256`).
    #[must_use]
    pub fn checked_provenance_join_len(delta_lens: &[usize]) -> (out: Option<usize>)
        ensures
            out matches Some(total) ==> (
                total as int == spec_sum(delta_lens@)
                && total <= KERNEL_MAX_CONTEXT_ITEMS
            ),
            out is None ==> spec_sum(delta_lens@) > KERNEL_MAX_CONTEXT_ITEMS,
    {
        let mut total: usize = 0;
        let mut idx: usize = 0;
        while idx < delta_lens.len()
            invariant
                idx <= delta_lens@.len(),
                total <= KERNEL_MAX_CONTEXT_ITEMS,
                total as int == spec_sum_upto(delta_lens@, idx as int),
            decreases delta_lens@.len() - idx,
        {
            let delta = delta_lens[idx];
            if delta > KERNEL_MAX_CONTEXT_ITEMS - total {
                proof {
                    assert(spec_sum_upto(delta_lens@, (idx + 1) as int) == total as int + delta as int);
                    lemma_sum_upto_mono(delta_lens@, (idx + 1) as int, delta_lens@.len() as int);
                }
                return None;
            }
            total += delta;
            idx += 1;
        }
        Some(total)
    }

    /// Local mirror of `symbiote_event_log::MAX_EVENTS` verified at compile time.
    pub const KERNEL_MAX_EVENTS: usize = 65_536;

    /// Specification predicate: `entries[idx].0` has not appeared at any earlier index `< idx`.
    pub open spec fn spec_is_first_contribution_key(
        entries: Seq<((u16, u64), usize)>,
        idx: int,
    ) -> bool {
        0 <= idx < entries.len()
            && (forall|j: int| 0 <= j < idx ==> (#[trigger] entries[j]).0 != entries[idx].0)
    }

    /// Canonical first-seen port-order deduplication of contribution indices over `entries[0..count]`.
    pub open spec fn spec_dedup_contribution_indices_upto(
        entries: Seq<((u16, u64), usize)>,
        count: int,
    ) -> Seq<usize>
        decreases count,
    {
        if count <= 0 || entries.len() == 0 {
            Seq::empty()
        } else {
            let prev = spec_dedup_contribution_indices_upto(entries, count - 1);
            if spec_is_first_contribution_key(entries, count - 1) {
                prev.push((count - 1) as usize)
            } else {
                prev
            }
        }
    }

    /// Canonical first-seen port-order deduplication of contribution indices over all of `entries`.
    pub open spec fn spec_dedup_contribution_indices(
        entries: Seq<((u16, u64), usize)>,
    ) -> Seq<usize> {
        spec_dedup_contribution_indices_upto(entries, entries.len() as int)
    }

    /// Mathematical sum of deduplicated contribution delta lengths over `entries[0..count]`.
    pub open spec fn spec_dedup_contribution_len_upto(
        entries: Seq<((u16, u64), usize)>,
        count: int,
    ) -> int
        decreases count,
    {
        if count <= 0 || entries.len() == 0 {
            0
        } else {
            let prev = spec_dedup_contribution_len_upto(entries, count - 1);
            if spec_is_first_contribution_key(entries, count - 1) {
                prev + entries[count - 1].1 as int
            } else {
                prev
            }
        }
    }

    /// Mathematical sum of deduplicated contribution delta lengths over all of `entries`.
    pub open spec fn spec_dedup_contribution_len(
        entries: Seq<((u16, u64), usize)>,
    ) -> int {
        spec_dedup_contribution_len_upto(entries, entries.len() as int)
    }

    /// Prove that `spec_dedup_contribution_len_upto` is monotonically non-decreasing.
    proof fn lemma_dedup_contribution_len_mono(
        entries: Seq<((u16, u64), usize)>,
        lo: int,
        hi: int,
    )
        requires
            0 <= lo && lo <= hi && hi <= entries.len(),
        ensures
            spec_dedup_contribution_len_upto(entries, lo)
                <= spec_dedup_contribution_len_upto(entries, hi),
        decreases hi - lo,
    {
        if lo < hi {
            lemma_dedup_contribution_len_mono(entries, lo, hi - 1);
        }
    }

    /// Specification predicate: `key` appears somewhere in `entries[0..limit]`.
    pub open spec fn spec_key_appeared_before(
        entries: Seq<((u16, u64), usize)>,
        limit: int,
        key: (u16, u64),
    ) -> bool {
        exists|j: int| 0 <= j < limit && (#[trigger] entries[j]).0 == key
    }

    /// Prove that `spec_dedup_contribution_indices_upto` yields strictly increasing,
    /// in-bounds indices whose keys are pairwise distinct and first occurrences.
    proof fn lemma_dedup_indices_strict_and_first(
        entries: Seq<((u16, u64), usize)>,
        count: int,
    )
        requires
            0 <= count <= entries.len(),
            count <= usize::MAX as int,
        ensures
            ({
                let kept = spec_dedup_contribution_indices_upto(entries, count);
                (forall|m: int|
                    0 <= m < kept.len() ==> (
                        (#[trigger] kept[m]) < count as usize
                        && spec_is_first_contribution_key(entries, kept[m] as int)
                    ))
                && (forall|a: int, b: int|
                    0 <= a < b < kept.len() ==> (
                        (#[trigger] kept[a]) < (#[trigger] kept[b])
                        && entries[kept[a] as int].0 != entries[kept[b] as int].0
                    ))
            }),
        decreases count,
    {
        if count > 0 {
            lemma_dedup_indices_strict_and_first(entries, count - 1);
            let prev = spec_dedup_contribution_indices_upto(entries, count - 1);
            let kept = spec_dedup_contribution_indices_upto(entries, count);
            if spec_is_first_contribution_key(entries, count - 1) {
                assert(kept =~= prev.push((count - 1) as usize));
                assert forall|m: int| 0 <= m < kept.len() implies (
                    (#[trigger] kept[m]) < count as usize
                    && spec_is_first_contribution_key(entries, kept[m] as int)
                ) by {
                    if m < prev.len() {
                        assert(kept[m] == prev[m]);
                    } else {
                        assert(kept[m] == (count - 1) as usize);
                    }
                };
                assert forall|a: int, b: int| 0 <= a < b < kept.len() implies (
                    (#[trigger] kept[a]) < (#[trigger] kept[b])
                    && entries[kept[a] as int].0 != entries[kept[b] as int].0
                ) by {
                    if b < prev.len() {
                        assert(kept[a] == prev[a] && kept[b] == prev[b]);
                    } else {
                        assert(kept[a] == prev[a]);
                        assert(kept[b] == (count - 1) as usize);
                        assert((prev[a] as int) < count - 1);
                        assert(entries[prev[a] as int].0 != entries[count - 1].0);
                    }
                };
            } else {
                assert(kept == prev);
            }
        }
    }

    /// Prove that every entry in `entries[0..count]` has its key represented in
    /// `spec_dedup_contribution_indices_upto(entries, count)`.
    proof fn lemma_dedup_indices_covers_all(
        entries: Seq<((u16, u64), usize)>,
        count: int,
    )
        requires
            0 <= count <= entries.len(),
            count <= usize::MAX as int,
        ensures
            ({
                let kept = spec_dedup_contribution_indices_upto(entries, count);
                forall|i: int|
                    0 <= i < count ==> exists|m: int|
                        0 <= m < kept.len()
                            && entries[(#[trigger] kept[m]) as int].0 == (#[trigger] entries[i]).0
            }),
        decreases count,
    {
        if count > 0 {
            lemma_dedup_indices_covers_all(entries, count - 1);
            let prev = spec_dedup_contribution_indices_upto(entries, count - 1);
            let kept = spec_dedup_contribution_indices_upto(entries, count);
            if spec_is_first_contribution_key(entries, count - 1) {
                assert(kept =~= prev.push((count - 1) as usize));
                assert forall|i: int| 0 <= i < count implies exists|m: int|
                    0 <= m < kept.len()
                        && entries[(#[trigger] kept[m]) as int].0 == (#[trigger] entries[i]).0 by {
                    if i < count - 1 {
                        let m = choose|m: int|
                            0 <= m < prev.len()
                                && entries[(#[trigger] prev[m]) as int].0 == entries[i].0;
                        assert(kept[m] == prev[m]);
                        assert(entries[kept[m] as int].0 == entries[i].0);
                    } else {
                        let last = prev.len() as int;
                        assert(kept[last] == (count - 1) as usize);
                        assert(entries[kept[last] as int].0 == entries[i].0);
                    }
                };
            } else {
                assert(kept == prev);
                assert forall|i: int| 0 <= i < count implies exists|m: int|
                    0 <= m < kept.len()
                        && entries[(#[trigger] kept[m]) as int].0 == (#[trigger] entries[i]).0 by {
                    if i < count - 1 {
                        let m = choose|m: int|
                            0 <= m < prev.len()
                                && entries[(#[trigger] prev[m]) as int].0 == entries[i].0;
                        assert(kept[m] == prev[m]);
                        assert(entries[kept[m] as int].0 == entries[i].0);
                    } else {
                        let earlier = choose|j: int|
                            0 <= j < count - 1 && (#[trigger] entries[j]).0 == entries[count - 1].0;
                        let m = choose|m: int|
                            0 <= m < prev.len()
                                && entries[(#[trigger] prev[m]) as int].0 == entries[earlier].0;
                        assert(kept[m] == prev[m]);
                        assert(entries[kept[m] as int].0 == entries[count - 1].0);
                    }
                };
            }
        }
    }

    /// Prove that scanning `kept` checks exact membership of `key` in `entries[0..limit]`.
    fn kept_contains_key(
        entries: &[((u16, u64), usize)],
        kept: &[usize],
        limit: usize,
        key: (u16, u64),
    ) -> (found: bool)
        requires
            limit <= entries@.len(),
            kept@ == spec_dedup_contribution_indices_upto(entries@, limit as int),
        ensures
            found <==> (exists|j: int| 0 <= j < limit && (#[trigger] entries@[j]).0 == key),
    {
        let _ = limit;
        proof {
            lemma_dedup_indices_strict_and_first(entries@, limit as int);
            lemma_dedup_indices_covers_all(entries@, limit as int);
        }
        let mut k: usize = 0;
        while k < kept.len()
            invariant
                k <= kept@.len(),
                limit <= entries@.len(),
                kept@ == spec_dedup_contribution_indices_upto(entries@, limit as int),
                forall|m: int| 0 <= m < kept@.len() ==> (#[trigger] kept@[m]) < limit,
                forall|m: int| 0 <= m < k ==> entries@[(#[trigger] kept@[m]) as int].0 != key,
            decreases kept@.len() - k,
        {
            let entry_idx = kept[k];
            let existing = entries[entry_idx].0;
            if existing.0 == key.0 && existing.1 == key.1 {
                proof {
                    assert(entries@[entry_idx as int].0 == key);
                }
                return true;
            }
            k += 1;
        }
        proof {
            if exists|j: int| 0 <= j < limit && (#[trigger] entries@[j]).0 == key {
                let j = choose|j: int| 0 <= j < limit && (#[trigger] entries@[j]).0 == key;
                let m = choose|m: int|
                    0 <= m < kept@.len() && entries@[(#[trigger] kept@[m]) as int].0 == entries@[j].0;
                assert(entries@[kept@[m] as int].0 == key);
            }
        }
        false
    }

    /// Deduplicate flattened port-ordered lineage contributions by first-seen `(producer, seq)`
    /// key and verify that the deduplicated total item count does not exceed
    /// [`KERNEL_MAX_CONTEXT_ITEMS`] (`256`).
    ///
    /// Directly links the kernel's lineage-deduplication join (`BUG-025`) to its Verus
    /// specification of first-seen port order, uniqueness, completeness, and bounded length.
    #[must_use]
    pub fn dedup_contributions_in_port_order(
        entries: &[((u16, u64), usize)],
    ) -> (out: Option<(Vec<usize>, usize)>)
        ensures
            out matches Some((kept, total)) ==> (
                kept@ == spec_dedup_contribution_indices(entries@)
                && total as int == spec_dedup_contribution_len(entries@)
                && total <= KERNEL_MAX_CONTEXT_ITEMS
                && (forall|m: int| 0 <= m < kept@.len() ==> (#[trigger] kept@[m]) < entries@.len())
                && (forall|a: int, b: int|
                    0 <= a < b < kept@.len() ==> (
                        (#[trigger] kept@[a]) < (#[trigger] kept@[b])
                        && entries@[kept@[a] as int].0 != entries@[kept@[b] as int].0
                    ))
                && (forall|i: int|
                    0 <= i < entries@.len() ==> exists|m: int|
                        0 <= m < kept@.len()
                        && entries@[(#[trigger] kept@[m]) as int].0 == (#[trigger] entries@[i]).0)
            ),
            out is None ==> spec_dedup_contribution_len(entries@) > KERNEL_MAX_CONTEXT_ITEMS,
    {
        let mut kept: Vec<usize> = Vec::new();
        let mut total: usize = 0;
        let mut idx: usize = 0;
        while idx < entries.len()
            invariant
                idx <= entries@.len(),
                total <= KERNEL_MAX_CONTEXT_ITEMS,
                kept@ == spec_dedup_contribution_indices_upto(entries@, idx as int),
                total as int == spec_dedup_contribution_len_upto(entries@, idx as int),
            decreases entries@.len() - idx,
        {
            let key = entries[idx].0;
            let delta = entries[idx].1;
            if !kept_contains_key(entries, &kept, idx, key) {
                proof {
                    assert(spec_is_first_contribution_key(entries@, idx as int));
                }
                if delta > KERNEL_MAX_CONTEXT_ITEMS - total {
                    proof {
                        assert(
                            spec_dedup_contribution_len_upto(entries@, (idx + 1) as int)
                                == total as int + delta as int
                        );
                        lemma_dedup_contribution_len_mono(
                            entries@,
                            (idx + 1) as int,
                            entries@.len() as int,
                        );
                    }
                    return None;
                }
                kept.push(idx);
                total += delta;
            } else {
                proof {
                    assert(!spec_is_first_contribution_key(entries@, idx as int));
                }
            }
            idx += 1;
        }
        proof {
            lemma_dedup_indices_strict_and_first(entries@, entries@.len() as int);
            lemma_dedup_indices_covers_all(entries@, entries@.len() as int);
        }
        Some((kept, total))
    }

    /// Prove that joining two diamond branches sharing a common ancestor prefix
    /// `shared` deduplicates every shared contribution and retains `shared` once
    /// followed by left-only and right-only contributions in first-seen port order.
    pub proof fn dag_lineage_join_deduplicates_shared_ancestor(
        shared: Seq<((u16, u64), usize)>,
        left_only: Seq<((u16, u64), usize)>,
        right_only: Seq<((u16, u64), usize)>,
    )
        requires
            forall|a: int, b: int|
                0 <= a < b < (shared + left_only + right_only).len()
                ==> (#[trigger] (shared + left_only + right_only)[a]).0
                    != (#[trigger] (shared + left_only + right_only)[b]).0,
        ensures
            spec_dedup_contribution_len(shared + left_only + shared + right_only)
                == spec_dedup_contribution_len(shared + left_only + right_only),
    {
        let flat = shared + left_only + shared + right_only;
        let canonical = shared + left_only + right_only;
        let s = shared.len() as int;
        let l = left_only.len() as int;
        let r = right_only.len() as int;
        assert forall|i: int| 0 <= i < s + l implies (#[trigger] flat[i]) == canonical[i] by {};
        lemma_dedup_prefix_eq(flat, canonical, s + l);
        assert forall|i: int|
            s + l <= i < s + l + s implies spec_key_appeared_before(
                flat,
                s + l,
                (#[trigger] flat[i]).0,
            ) by {
            let j = i - (s + l);
            assert(0 <= j < s);
            assert(flat[j] == shared[j]);
            assert(flat[i] == shared[j]);
        };
        lemma_dedup_skip_duplicates(flat, s + l, s + l + s);
        assert forall|k: int|
            0 <= k < r implies (#[trigger] flat[s + l + s + k]) == canonical[s + l + k] by {
            assert(flat[s + l + s + k] == right_only[k]);
            assert(canonical[s + l + k] == right_only[k]);
        };
        assert forall|k: int|
            0 <= k < r implies #[trigger] spec_is_first_contribution_key(flat, s + l + s + k) by {
            assert forall|j: int| 0 <= j < s + l + s + k implies (#[trigger] flat[j]).0 != flat[s + l + s + k].0 by {
                assert(flat[s + l + s + k] == canonical[s + l + k]);
                if j < s + l {
                    assert(flat[j] == canonical[j]);
                    assert(canonical[j].0 != canonical[s + l + k].0);
                } else if j < s + l + s {
                    let sj = j - (s + l);
                    assert(flat[j] == canonical[sj]);
                    assert(canonical[sj].0 != canonical[s + l + k].0);
                } else {
                    let rj = j - (s + l + s);
                    assert(flat[j] == canonical[s + l + rj]);
                    assert(canonical[s + l + rj].0 != canonical[s + l + k].0);
                }
            };
        };
        assert forall|k: int|
            0 <= k < r implies #[trigger] spec_is_first_contribution_key(canonical, s + l + k) by {
            assert forall|j: int| 0 <= j < s + l + k implies (#[trigger] canonical[j]).0 != canonical[s + l + k].0 by {};
        };
        lemma_dedup_shifted_suffix_eq(flat, canonical, s + l + s, s + l, r);
    }

    /// Helper lemma: identical prefixes yield identical deduplicated lengths.
    proof fn lemma_dedup_prefix_eq(
        lhs: Seq<((u16, u64), usize)>,
        rhs: Seq<((u16, u64), usize)>,
        count: int,
    )
        requires
            0 <= count <= lhs.len(),
            count <= rhs.len(),
            forall|i: int| 0 <= i < count ==> (#[trigger] lhs[i]) == rhs[i],
        ensures
            spec_dedup_contribution_len_upto(lhs, count)
                == spec_dedup_contribution_len_upto(rhs, count),
        decreases count,
    {
        if count > 0 {
            lemma_dedup_prefix_eq(lhs, rhs, count - 1);
            assert(spec_is_first_contribution_key(lhs, count - 1)
                <==> spec_is_first_contribution_key(rhs, count - 1)) by {
                if spec_is_first_contribution_key(lhs, count - 1) {
                    assert forall|j: int| 0 <= j < count - 1
                        implies (#[trigger] rhs[j]).0 != rhs[count - 1].0 by {
                        assert(lhs[j] == rhs[j]);
                        assert(lhs[count - 1] == rhs[count - 1]);
                    };
                }
                if spec_is_first_contribution_key(rhs, count - 1) {
                    assert forall|j: int| 0 <= j < count - 1
                        implies (#[trigger] lhs[j]).0 != lhs[count - 1].0 by {
                        assert(lhs[j] == rhs[j]);
                        assert(lhs[count - 1] == rhs[count - 1]);
                    };
                }
            };
        }
    }

    /// Helper lemma: entries whose keys already appeared before `start` add zero to the deduplicated sum.
    proof fn lemma_dedup_skip_duplicates(
        entries: Seq<((u16, u64), usize)>,
        start: int,
        end: int,
    )
        requires
            0 <= start <= end <= entries.len(),
            forall|i: int|
                start <= i < end ==> spec_key_appeared_before(
                    entries,
                    start,
                    (#[trigger] entries[i]).0,
                ),
        ensures
            spec_dedup_contribution_len_upto(entries, end)
                == spec_dedup_contribution_len_upto(entries, start),
        decreases end - start,
    {
        if end > start {
            lemma_dedup_skip_duplicates(entries, start, end - 1);
            assert(spec_key_appeared_before(entries, start, entries[end - 1].0));
            let j = choose|j: int| 0 <= j < start && (#[trigger] entries[j]).0 == entries[end - 1].0;
            assert(0 <= j < end - 1 && entries[j].0 == entries[end - 1].0);
            assert(!spec_is_first_contribution_key(entries, end - 1));
        }
    }

    /// Helper lemma: appending identical fresh suffixes preserves deduplicated length equality.
    proof fn lemma_dedup_shifted_suffix_eq(
        lhs: Seq<((u16, u64), usize)>,
        rhs: Seq<((u16, u64), usize)>,
        lhs_base: int,
        rhs_base: int,
        len: int,
    )
        requires
            0 <= lhs_base,
            0 <= rhs_base,
            0 <= len,
            lhs_base + len <= lhs.len(),
            rhs_base + len <= rhs.len(),
            spec_dedup_contribution_len_upto(lhs, lhs_base)
                == spec_dedup_contribution_len_upto(rhs, rhs_base),
            forall|k: int| 0 <= k < len ==> (#[trigger] lhs[lhs_base + k]) == rhs[rhs_base + k],
            forall|k: int|
                0 <= k < len ==> #[trigger] spec_is_first_contribution_key(lhs, lhs_base + k),
            forall|k: int|
                0 <= k < len ==> #[trigger] spec_is_first_contribution_key(rhs, rhs_base + k),
        ensures
            spec_dedup_contribution_len_upto(lhs, lhs_base + len)
                == spec_dedup_contribution_len_upto(rhs, rhs_base + len),
        decreases len,
    {
        if len > 0 {
            lemma_dedup_shifted_suffix_eq(lhs, rhs, lhs_base, rhs_base, len - 1);
            assert(lhs[lhs_base + len - 1] == rhs[rhs_base + len - 1]);
            assert(spec_is_first_contribution_key(lhs, lhs_base + len - 1));
            assert(spec_is_first_contribution_key(rhs, rhs_base + len - 1));
        }
    }

    // =========================================================================
    // Greedy per-place port assignment: soundness and completeness (PROOF-CANDIDATE-016)
    // =========================================================================

    /// Specification predicate: `chosen` is a valid injective assignment of `ports`
    /// to token indices in `0..token_tags.len()` respecting every port guard.
    pub open spec fn spec_valid_place_assignment(
        ports: Seq<Option<u16>>,
        token_tags: Seq<u16>,
        chosen: Seq<usize>,
    ) -> bool {
        chosen.len() == ports.len()
            && (forall|p: int|
                0 <= p < ports.len() ==> (
                    (#[trigger] chosen[p]) < token_tags.len()
                    && (match ports[p] {
                        Some(req) => token_tags[chosen[p] as int] == req,
                        None => true,
                    })
                ))
            && (forall|p1: int, p2: int|
                0 <= p1 < p2 < ports.len() ==> (#[trigger] chosen[p1]) != (#[trigger] chosen[p2]))
    }

    /// Count of `false` entries in `used[0..n]`.
    pub open spec fn spec_unused_count_prefix(used: Seq<bool>, n: int) -> nat
        decreases n,
    {
        if n <= 0 || used.len() == 0 {
            0
        } else {
            spec_unused_count_prefix(used, n - 1) + if !used[n - 1] { 1nat } else { 0nat }
        }
    }

    /// Total count of unused tokens in `used`.
    pub open spec fn spec_unused_count(used: Seq<bool>) -> nat {
        spec_unused_count_prefix(used, used.len() as int)
    }

    /// Count of unused tokens with tag `tag` in `0..n`.
    pub open spec fn spec_unused_tag_count_prefix(
        token_tags: Seq<u16>,
        used: Seq<bool>,
        tag: u16,
        n: int,
    ) -> nat
        decreases n,
    {
        if n <= 0 || token_tags.len() == 0 || used.len() == 0 {
            0
        } else {
            spec_unused_tag_count_prefix(token_tags, used, tag, n - 1)
                + if !used[n - 1] && token_tags[n - 1] == tag { 1nat } else { 0nat }
        }
    }

    /// Total count of unused tokens with tag `tag`.
    pub open spec fn spec_unused_tag_count(
        token_tags: Seq<u16>,
        used: Seq<bool>,
        tag: u16,
    ) -> nat {
        spec_unused_tag_count_prefix(token_tags, used, tag, token_tags.len() as int)
    }

    /// Count of guarded ports in `ports[from..]` requiring `tag`.
    pub open spec fn spec_port_tag_demand(
        ports: Seq<Option<u16>>,
        from: int,
        tag: u16,
    ) -> nat
        decreases ports.len() - from,
    {
        if from < 0 || from >= ports.len() {
            0
        } else {
            spec_port_tag_demand(ports, from + 1, tag)
                + match ports[from] {
                    Some(req) if req == tag => 1nat,
                    _ => 0nat,
                }
        }
    }

    /// Total count of guarded ports in `ports[from..]`.
    pub open spec fn spec_total_guarded_demand(ports: Seq<Option<u16>>, from: int) -> nat
        decreases ports.len() - from,
    {
        if from < 0 || from >= ports.len() {
            0
        } else {
            spec_total_guarded_demand(ports, from + 1)
                + if ports[from] is Some { 1nat } else { 0nat }
        }
    }

    /// Hall/pigeonhole condition guaranteeing a valid completion of `ports[from..]`
    /// into the unused tokens of `token_tags`.
    pub open spec fn spec_hall_holds(
        ports: Seq<Option<u16>>,
        from: int,
        token_tags: Seq<u16>,
        used: Seq<bool>,
    ) -> bool {
        0 <= from <= ports.len()
            && used.len() == token_tags.len()
            && (ports.len() - from) <= spec_unused_count(used) as int
            && (forall|tag: u16|
                spec_port_tag_demand(ports, from, tag)
                    <= #[trigger] spec_unused_tag_count(token_tags, used, tag))
    }

    /// Marking one unused token as used reduces total unused count by 1 and its tag supply by 1.
    proof fn lemma_mark_used_counts_prefix(
        token_tags: Seq<u16>,
        used: Seq<bool>,
        idx: int,
        tag: u16,
        n: int,
    )
        requires
            used.len() == token_tags.len(),
            0 <= idx < used.len(),
            !used[idx],
            0 <= n <= used.len(),
        ensures
            spec_unused_count_prefix(used.update(idx, true), n)
                + (if idx < n { 1nat } else { 0nat })
                == spec_unused_count_prefix(used, n),
            spec_unused_tag_count_prefix(token_tags, used.update(idx, true), tag, n)
                + (if idx < n && token_tags[idx] == tag { 1nat } else { 0nat })
                == spec_unused_tag_count_prefix(token_tags, used, tag, n),
        decreases n,
    {
        if n > 0 {
            lemma_mark_used_counts_prefix(token_tags, used, idx, tag, n - 1);
        }
    }

    /// All-false `used` vector has `spec_unused_count == used.len()`.
    proof fn lemma_all_false_unused_count(used: Seq<bool>, n: int)
        requires
            0 <= n <= used.len(),
            forall|i: int| 0 <= i < n ==> !used[i],
        ensures
            spec_unused_count_prefix(used, n) == n as nat,
        decreases n,
    {
        if n > 0 {
            lemma_all_false_unused_count(used, n - 1);
        }
    }

    /// Positive unused count implies an unused index exists.
    proof fn lemma_unused_pos_implies_exists(used: Seq<bool>, n: int) -> (t: int)
        requires
            0 <= n <= used.len(),
            spec_unused_count_prefix(used, n) > 0,
        ensures
            0 <= t < n,
            !used[t],
        decreases n,
    {
        if !used[n - 1] {
            n - 1
        } else {
            lemma_unused_pos_implies_exists(used, n - 1)
        }
    }

    /// Positive unused tag supply implies an unused token with that tag exists.
    proof fn lemma_unused_tag_pos_implies_exists(
        token_tags: Seq<u16>,
        used: Seq<bool>,
        tag: u16,
        n: int,
    ) -> (t: int)
        requires
            used.len() == token_tags.len(),
            0 <= n <= token_tags.len(),
            spec_unused_tag_count_prefix(token_tags, used, tag, n) > 0,
        ensures
            0 <= t < n,
            !used[t],
            token_tags[t] == tag,
        decreases n,
    {
        if !used[n - 1] && token_tags[n - 1] == tag {
            n - 1
        } else {
            lemma_unused_tag_pos_implies_exists(token_tags, used, tag, n - 1)
        }
    }

    /// Guarded demand for a tag cannot exceed remaining port count.
    proof fn lemma_total_guarded_demand_le_remaining(ports: Seq<Option<u16>>, from: int)
        requires
            0 <= from <= ports.len(),
        ensures
            spec_total_guarded_demand(ports, from) <= (ports.len() - from) as nat,
        decreases ports.len() - from,
    {
        if from < ports.len() {
            lemma_total_guarded_demand_le_remaining(ports, from + 1);
        }
    }

    /// Positive tag demand implies some port in `from..` requires that tag.
    proof fn lemma_port_tag_demand_pos_implies_exists(
        ports: Seq<Option<u16>>,
        from: int,
        tag: u16,
    ) -> (p: int)
        requires
            0 <= from <= ports.len(),
            spec_port_tag_demand(ports, from, tag) > 0,
        ensures
            from <= p < ports.len(),
            ports[p] == Some(tag),
        decreases ports.len() - from,
    {
        if ports[from] == Some(tag) {
            from
        } else {
            lemma_port_tag_demand_pos_implies_exists(ports, from + 1, tag)
        }
    }

    /// Helper: clearing all unused tokens of tag `g` drops `spec_unused_count` by `spec_unused_tag_count(..., g)`
    /// and preserves `spec_unused_tag_count` for every other tag `other != g`.
    proof fn lemma_clear_tag_from_used(
        token_tags: Seq<u16>,
        used: Seq<bool>,
        used_cleared: Seq<bool>,
        g: u16,
        n: int,
    )
        requires
            used.len() == token_tags.len(),
            used_cleared.len() == used.len(),
            forall|i: int| 0 <= i < used.len() ==> (#[trigger] used_cleared[i]) == (used[i] || token_tags[i] == g),
            0 <= n <= token_tags.len(),
        ensures
            spec_unused_count_prefix(used_cleared, n)
                + spec_unused_tag_count_prefix(token_tags, used, g, n)
                == spec_unused_count_prefix(used, n),
            forall|other: u16|
                other != g ==> (#[trigger] spec_unused_tag_count_prefix(token_tags, used_cleared, other, n))
                    == spec_unused_tag_count_prefix(token_tags, used, other, n),
        decreases n,
    {
        if n > 0 {
            lemma_clear_tag_from_used(token_tags, used, used_cleared, g, n - 1);
            assert(used_cleared[n - 1] == (used[n - 1] || token_tags[n - 1] == g));
            assert forall|other: u16|
                other != g implies (#[trigger] spec_unused_tag_count_prefix(token_tags, used_cleared, other, n))
                    == spec_unused_tag_count_prefix(token_tags, used, other, n) by {
                assert(spec_unused_tag_count_prefix(token_tags, used_cleared, other, n - 1)
                    == spec_unused_tag_count_prefix(token_tags, used, other, n - 1));
            };
        }
    }

    /// Helper: clearing all `Some(g)` ports drops `spec_total_guarded_demand` by `spec_port_tag_demand(..., g)`
    /// and preserves `spec_port_tag_demand` for every other tag `other != g`.
    proof fn lemma_clear_tag_from_ports(
        ports: Seq<Option<u16>>,
        ports_cleared: Seq<Option<u16>>,
        from: int,
        g: u16,
    )
        requires
            ports_cleared.len() == ports.len(),
            forall|p: int| 0 <= p < ports.len()
                ==> (#[trigger] ports_cleared[p]) == (if ports[p] == Some(g) { None } else { ports[p] }),
            0 <= from <= ports.len(),
        ensures
            spec_total_guarded_demand(ports_cleared, from)
                + spec_port_tag_demand(ports, from, g)
                == spec_total_guarded_demand(ports, from),
            forall|other: u16|
                other != g ==> (#[trigger] spec_port_tag_demand(ports_cleared, from, other))
                    == spec_port_tag_demand(ports, from, other),
        decreases ports.len() - from,
    {
        if from < ports.len() {
            lemma_clear_tag_from_ports(ports, ports_cleared, from + 1, g);
            assert(ports_cleared[from] == (if ports[from] == Some(g) { None } else { ports[from] }));
            assert forall|other: u16|
                other != g implies (#[trigger] spec_port_tag_demand(ports_cleared, from, other))
                    == spec_port_tag_demand(ports, from, other) by {
                assert(spec_port_tag_demand(ports_cleared, from + 1, other)
                    == spec_port_tag_demand(ports, from + 1, other));
            };
        }
    }

    /// Pigeonhole lemma: if every unused token's tag has `supply <= demand`, then
    /// total unused tokens cannot exceed total guarded demand.
    proof fn lemma_all_tags_saturated_implies_supply_le_guarded(
        token_tags: Seq<u16>,
        used: Seq<bool>,
        ports: Seq<Option<u16>>,
        from: int,
    )
        requires
            used.len() == token_tags.len(),
            0 <= from <= ports.len(),
            forall|t: int|
                0 <= t < token_tags.len() && !used[t]
                ==> spec_unused_tag_count(token_tags, used, #[trigger] token_tags[t])
                    <= spec_port_tag_demand(ports, from, token_tags[t]),
        ensures
            spec_unused_count(used) <= spec_total_guarded_demand(ports, from),
        decreases spec_unused_count(used),
    {
        if spec_unused_count(used) > 0 {
            let t0 = lemma_unused_pos_implies_exists(used, used.len() as int);
            let g = token_tags[t0];
            lemma_mark_used_counts_prefix(token_tags, used, t0, g, token_tags.len() as int);
            assert(spec_unused_tag_count(token_tags, used, g) >= 1);
            let used_cleared = Seq::new(used.len(), |i: int| used[i] || token_tags[i] == g);
            let ports_cleared = Seq::new(
                ports.len(),
                |p: int| if ports[p] == Some(g) { None } else { ports[p] },
            );
            lemma_clear_tag_from_used(token_tags, used, used_cleared, g, token_tags.len() as int);
            lemma_clear_tag_from_ports(ports, ports_cleared, from, g);
            assert forall|t: int|
                0 <= t < token_tags.len() && !used_cleared[t]
                implies spec_unused_tag_count(token_tags, used_cleared, #[trigger] token_tags[t])
                    <= spec_port_tag_demand(ports_cleared, from, token_tags[t]) by {
                assert(!used[t]);
                assert(token_tags[t] != g);
                assert(spec_unused_tag_count(token_tags, used_cleared, token_tags[t])
                    == spec_unused_tag_count(token_tags, used, token_tags[t]));
                assert(spec_port_tag_demand(ports_cleared, from, token_tags[t])
                    == spec_port_tag_demand(ports, from, token_tags[t]));
            };
            lemma_all_tags_saturated_implies_supply_le_guarded(
                token_tags,
                used_cleared,
                ports_cleared,
                from,
            );
        }
    }

    /// Forward Hall necessity: any valid injective assignment of `ports[from..]` into unused tokens
    /// implies `spec_hall_holds(ports, from, token_tags, used)`.
    proof fn lemma_valid_suffix_assignment_implies_hall(
        ports: Seq<Option<u16>>,
        from: int,
        token_tags: Seq<u16>,
        used: Seq<bool>,
        chosen: Seq<usize>,
    )
        requires
            0 <= from <= ports.len(),
            used.len() == token_tags.len(),
            spec_valid_place_assignment(ports, token_tags, chosen),
            forall|p: int| from <= p < ports.len() ==> !used[(#[trigger] chosen[p]) as int],
        ensures
            spec_hall_holds(ports, from, token_tags, used),
        decreases ports.len() - from,
    {
        if from < ports.len() {
            let t = chosen[from] as int;
            assert(!used[t]);
            let next_used = used.update(t, true);
            assert forall|p: int| from + 1 <= p < ports.len()
                implies !next_used[(#[trigger] chosen[p]) as int] by {
                assert(chosen[from] != chosen[p]);
            };
            lemma_valid_suffix_assignment_implies_hall(
                ports,
                from + 1,
                token_tags,
                next_used,
                chosen,
            );
            assert forall|tag: u16|
                spec_port_tag_demand(ports, from, tag)
                    <= #[trigger] spec_unused_tag_count(token_tags, used, tag) by {
                assert(spec_port_tag_demand(ports, from + 1, tag)
                    <= spec_unused_tag_count(token_tags, next_used, tag));
                lemma_mark_used_counts_prefix(
                    token_tags,
                    used,
                    t,
                    tag,
                    token_tags.len() as int,
                );
                if ports[from] == Some(tag) {
                    assert(token_tags[t] == tag);
                }
            };
            lemma_mark_used_counts_prefix(token_tags, used, t, 0u16, token_tags.len() as int);
        }
    }

    /// Ghost `used` mask derived directly from the append-only `chosen` indices.
    pub open spec fn spec_used_from_chosen(len: nat, chosen: Seq<usize>) -> Seq<bool> {
        Seq::new(len, |t: int| exists|k: int| 0 <= k < chosen.len() && (#[trigger] chosen[k]) as int == t)
    }

    /// Check whether `needle` already appears in `slice`.
    fn slice_contains_usize(slice: &[usize], needle: usize) -> (found: bool)
        ensures
            found <==> (exists|k: int| 0 <= k < slice@.len() && (#[trigger] slice@[k]) == needle),
    {
        let mut idx: usize = 0;
        while idx < slice.len()
            invariant
                idx <= slice@.len(),
                forall|k: int| 0 <= k < idx ==> (#[trigger] slice@[k]) != needle,
            decreases slice@.len() - idx,
        {
            if slice[idx] == needle {
                return true;
            }
            idx += 1;
        }
        false
    }

    /// Executable count of unused tokens (not in `chosen`) with tag `tag`.
    fn count_unused_tag(token_tags: &[u16], chosen: &[usize], tag: u16) -> (out: usize)
        ensures
            out as nat == spec_unused_tag_count(
                token_tags@,
                spec_used_from_chosen(token_tags@.len(), chosen@),
                tag,
            ),
    {
        let mut count: usize = 0;
        let mut idx: usize = 0;
        while idx < token_tags.len()
            invariant
                idx <= token_tags@.len(),
                count <= idx,
                count as nat == spec_unused_tag_count_prefix(
                    token_tags@,
                    spec_used_from_chosen(token_tags@.len(), chosen@),
                    tag,
                    idx as int,
                ),
            decreases token_tags@.len() - idx,
        {
            if !slice_contains_usize(chosen, idx) && token_tags[idx] == tag {
                count += 1;
            }
            idx += 1;
        }
        count
    }

    /// Executable count of guarded ports in `ports[from..]` requiring `tag`.
    fn count_port_tag_demand(ports: &[Option<u16>], from: usize, tag: u16) -> (out: usize)
        requires
            from <= ports@.len(),
        ensures
            out as nat == spec_port_tag_demand(ports@, from as int, tag),
    {
        let mut count: usize = 0;
        let mut idx: usize = ports.len();
        while idx > from
            invariant
                from <= idx <= ports@.len(),
                count <= ports@.len() - idx,
                count as nat == spec_port_tag_demand(ports@, idx as int, tag),
            decreases idx - from,
        {
            idx -= 1;
            #[expect(
                clippy::collapsible_if,
                reason = "Verus does not support Rust 2024 if-let chains inside verus! blocks"
            )]
            if let Some(req) = ports[idx] {
                if req == tag {
                    count += 1;
                }
            }
        }
        count
    }

    /// Helper predicate: port `k`'s guard tag (if any) has sufficient unused token supply.
    pub open spec fn spec_port_demand_covered(
        ports: Seq<Option<u16>>,
        token_tags: Seq<u16>,
        used: Seq<bool>,
        k: int,
    ) -> bool {
        match ports[k] {
            Some(req) => spec_port_tag_demand(ports, 0, req)
                <= spec_unused_tag_count(token_tags, used, req),
            None => true,
        }
    }

    /// Specification test that `a` and `b` are equal before `k` and `a` is smaller at `k`.
    pub open spec fn spec_smaller_at(a: Seq<usize>, b: Seq<usize>, k: int) -> bool {
        0 <= k < a.len() && k < b.len() && a[k] < b[k]
            && forall|i: int| 0 <= i < k ==> #[trigger] a[i] == b[i]
    }

    /// Specification test that `a` starts `b`, or is lexicographically smaller than it.
    pub open spec fn spec_lex_le(a: Seq<usize>, b: Seq<usize>) -> bool {
        (a.len() <= b.len() && forall|i: int| 0 <= i < a.len() ==> #[trigger] a[i] == b[i])
            || exists|k: int| #[trigger] spec_smaller_at(a, b, k)
    }

    /// Specification test that the next port after `chosen` may take the unused token `t`.
    ///
    /// A guarded port takes any token of its tag: `spec_hall_holds` already counts that port.
    /// An unguarded port must leave enough tokens of the same tag for the later ports.
    pub open spec fn spec_token_fits(
        ports: Seq<Option<u16>>,
        token_tags: Seq<u16>,
        chosen: Seq<usize>,
        t: int,
    ) -> bool {
        let used = spec_used_from_chosen(token_tags.len(), chosen);
        chosen.len() < ports.len() && 0 <= t < token_tags.len() && !used[t] && match ports[chosen.len() as int] {
            Some(req) => token_tags[t] == req,
            None => spec_unused_tag_count(token_tags, used, token_tags[t])
                > spec_port_tag_demand(ports, chosen.len() as int + 1, token_tags[t]),
        }
    }

    /// Prove that a valid assignment that begins with `chosen` continues with a token that is
    /// unused, fits the port, and leaves enough tokens of its tag for the later ports.
    proof fn lemma_next_token_of_valid_assignment(
        ports: Seq<Option<u16>>,
        token_tags: Seq<u16>,
        chosen: Seq<usize>,
        a: Seq<usize>,
    )
        requires
            chosen.len() < ports.len(),
            spec_valid_place_assignment(ports, token_tags, a),
            forall|i: int| 0 <= i < chosen.len() ==> #[trigger] chosen[i] == a[i],
        ensures
            spec_token_fits(ports, token_tags, chosen, a[chosen.len() as int] as int),
    {
        let p = chosen.len() as int;
        let t = a[p] as int;
        let tag = token_tags[t];
        let used = spec_used_from_chosen(token_tags.len(), chosen);
        assert forall|q: int| p <= q < ports.len() implies !used[(#[trigger] a[q]) as int] by {
            if used[a[q] as int] {
                let k = choose|k: int|
                    0 <= k < chosen.len() && (#[trigger] chosen[k]) as int == a[q] as int;
                assert(a[k] != a[q]);
            }
        };
        let next_used = used.update(t, true);
        assert forall|q: int| p + 1 <= q < ports.len()
            implies !next_used[(#[trigger] a[q]) as int] by {
            assert(a[p] != a[q]);
        };
        lemma_valid_suffix_assignment_implies_hall(ports, p + 1, token_tags, next_used, a);
        assert(spec_port_tag_demand(ports, p + 1, tag)
            <= spec_unused_tag_count(token_tags, next_used, tag));
        lemma_mark_used_counts_prefix(token_tags, used, t, tag, token_tags.len() as int);
    }

    /// Verus-verified greedy port-to-token assignment for one place (`PROOF-CANDIDATE-016`).
    ///
    /// Proves:
    /// 1. **Soundness**: every `Some(chosen)` satisfies `spec_valid_place_assignment(ports@, token_tags@, chosen@)`.
    /// 2. **Completeness**: whenever ANY valid injective guard-respecting assignment exists,
    ///    this greedy selector returns `Some`.
    /// 3. **Choice**: the result is the lexicographically smallest valid assignment in
    ///    declared port order, so equal guards and tags always give equal choices.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "Verus loop invariants and proof blocks expand the source line span"
    )]
    pub fn assign_place_ports_greedy(
        ports: &[Option<u16>],
        token_tags: &[u16],
    ) -> (out: Option<Vec<usize>>)
        ensures
            out matches Some(chosen) ==> spec_valid_place_assignment(ports@, token_tags@, chosen@),
            (exists|a: Seq<usize>| spec_valid_place_assignment(ports@, token_tags@, a))
                <==> out is Some,
            out matches Some(chosen) ==> forall|a: Seq<usize>|
                #[trigger] spec_valid_place_assignment(ports@, token_tags@, a)
                    ==> spec_lex_le(chosen@, a),
    {
        let mut chosen: Vec<usize> = Vec::with_capacity(ports.len());
        proof {
            lemma_all_false_unused_count(
                spec_used_from_chosen(token_tags@.len(), chosen@),
                token_tags@.len() as int,
            );
        }
        if ports.len() > token_tags.len() {
            proof {
                let empty_used = spec_used_from_chosen(token_tags@.len(), chosen@);
                if exists|a: Seq<usize>| spec_valid_place_assignment(ports@, token_tags@, a) {
                    let a = choose|a: Seq<usize>| spec_valid_place_assignment(ports@, token_tags@, a);
                    lemma_valid_suffix_assignment_implies_hall(
                        ports@,
                        0,
                        token_tags@,
                        empty_used,
                        a,
                    );
                }
            }
            return None;
        }

        // Verify the Hall guard-demand condition upfront so the greedy selection loop
        // is proven total with zero failure branches.
        let mut check_p: usize = 0;
        while check_p < ports.len()
            invariant
                check_p <= ports@.len(),
                chosen@.len() == 0,
                ports@.len() <= token_tags@.len(),
                spec_unused_count(spec_used_from_chosen(token_tags@.len(), chosen@))
                    == token_tags@.len() as nat,
                forall|k: int|
                    0 <= k < check_p ==> #[trigger] spec_port_demand_covered(
                        ports@,
                        token_tags@,
                        spec_used_from_chosen(token_tags@.len(), chosen@),
                        k,
                    ),
            decreases ports@.len() - check_p,
        {
            if let Some(req) = ports[check_p] {
                let demand = count_port_tag_demand(ports, 0, req);
                let supply = count_unused_tag(token_tags, &chosen, req);
                if demand > supply {
                    proof {
                        let empty_used = spec_used_from_chosen(token_tags@.len(), chosen@);
                        if exists|a: Seq<usize>| spec_valid_place_assignment(ports@, token_tags@, a) {
                            let a = choose|a: Seq<usize>|
                                spec_valid_place_assignment(ports@, token_tags@, a);
                            lemma_valid_suffix_assignment_implies_hall(
                                ports@,
                                0,
                                token_tags@,
                                empty_used,
                                a,
                            );
                        }
                    }
                    return None;
                }
            }
            check_p += 1;
        }

        proof {
            let empty_used = spec_used_from_chosen(token_tags@.len(), chosen@);
            assert forall|tag: u16|
                spec_port_tag_demand(ports@, 0, tag)
                    <= #[trigger] spec_unused_tag_count(token_tags@, empty_used, tag) by {
                if spec_port_tag_demand(ports@, 0, tag) > 0 {
                    let p = lemma_port_tag_demand_pos_implies_exists(ports@, 0, tag);
                    assert(spec_port_demand_covered(ports@, token_tags@, empty_used, p));
                    assert(ports@[p] == Some(tag));
                }
            };
        }

        let mut p: usize = 0;
        while p < ports.len()
            invariant
                p <= ports@.len(),
                chosen@.len() == p,
                spec_hall_holds(
                    ports@,
                    p as int,
                    token_tags@,
                    spec_used_from_chosen(token_tags@.len(), chosen@),
                ),
                forall|k: int|
                    0 <= k < p ==> (
                        (#[trigger] chosen@[k]) < token_tags@.len()
                        && (match ports@[k] {
                            Some(req) => token_tags@[chosen@[k] as int] == req,
                            None => true,
                        })
                    ),
                forall|p1: int, p2: int|
                    0 <= p1 < p2 < p ==> (#[trigger] chosen@[p1]) != (#[trigger] chosen@[p2]),
                forall|a: Seq<usize>|
                    #[trigger] spec_valid_place_assignment(ports@, token_tags@, a)
                        ==> spec_lex_le(chosen@, a),
            decreases ports@.len() - p,
        {
            let guard = ports[p];
            let next_p = p + 1;
            proof {
                let used = spec_used_from_chosen(token_tags@.len(), chosen@);
                if let Some(req) = guard {
                    assert(spec_port_tag_demand(ports@, p as int, req) >= 1);
                    assert(spec_port_tag_demand(ports@, p as int, req)
                        <= spec_unused_tag_count(token_tags@, used, req));
                    let witness_t = lemma_unused_tag_pos_implies_exists(
                        token_tags@,
                        used,
                        req,
                        token_tags@.len() as int,
                    );
                    assert(!used[witness_t] && token_tags@[witness_t] == req);
                    assert(spec_token_fits(ports@, token_tags@, chosen@, witness_t));
                } else {
                    lemma_total_guarded_demand_le_remaining(ports@, next_p as int);
                    assert(spec_total_guarded_demand(ports@, next_p as int)
                        < spec_unused_count(used));
                    if forall|t: int|
                        0 <= t < token_tags@.len() && !used[t]
                        ==> spec_unused_tag_count(token_tags@, used, #[trigger] token_tags@[t])
                            <= spec_port_tag_demand(ports@, next_p as int, token_tags@[t])
                    {
                        lemma_all_tags_saturated_implies_supply_le_guarded(
                            token_tags@,
                            used,
                            ports@,
                            next_p as int,
                        );
                    } else {
                        let t = choose|t: int|
                            0 <= t < token_tags@.len() && !used[t]
                                && spec_unused_tag_count(token_tags@, used, #[trigger] token_tags@[t])
                                    > spec_port_tag_demand(ports@, next_p as int, token_tags@[t]);
                        assert(spec_token_fits(ports@, token_tags@, chosen@, t));
                    }
                }
            }

            let mut scan: usize = 0;
            let mut found_idx: usize = 0;
            let mut found = false;
            while scan < token_tags.len() && !found
                invariant
                    scan <= token_tags@.len(),
                    p < ports@.len(),
                    chosen@.len() == p,
                    next_p == p + 1,
                    guard == ports@[p as int],
                    forall|a: Seq<usize>|
                        #[trigger] spec_valid_place_assignment(ports@, token_tags@, a)
                            && (forall|i: int| 0 <= i < p ==> #[trigger] chosen@[i] == a[i])
                            ==> (if found { found_idx } else { scan }) <= a[p as int],
                    spec_hall_holds(
                        ports@,
                        p as int,
                        token_tags@,
                        spec_used_from_chosen(token_tags@.len(), chosen@),
                    ),
                    found ==> spec_token_fits(ports@, token_tags@, chosen@, found_idx as int),
                    !found ==> exists|t: int| scan <= t
                        && #[trigger] spec_token_fits(ports@, token_tags@, chosen@, t),
                decreases token_tags@.len() - scan,
            {
                proof {
                    assert forall|a: Seq<usize>|
                        #[trigger] spec_valid_place_assignment(ports@, token_tags@, a)
                            && (forall|i: int| 0 <= i < p ==> #[trigger] chosen@[i] == a[i])
                            && a[p as int] == scan
                        implies spec_token_fits(ports@, token_tags@, chosen@, scan as int) by {
                        lemma_next_token_of_valid_assignment(ports@, token_tags@, chosen@, a);
                    };
                }
                if !slice_contains_usize(&chosen, scan) {
                    let tag = token_tags[scan];
                    let eligible = if let Some(req) = guard {
                        tag == req
                    } else {
                        let available = count_unused_tag(token_tags, &chosen, tag);
                        let needed = count_port_tag_demand(ports, next_p, tag);
                        available > needed
                    };
                    if eligible {
                        found_idx = scan;
                        found = true;
                    }
                }
                scan += 1;
            }

            proof {
                let used = spec_used_from_chosen(token_tags@.len(), chosen@);
                assert(found);
                assert(found_idx < token_tags@.len());
                assert(!used[found_idx as int]);
                let next_chosen = chosen@.push(found_idx);
                let next_used = spec_used_from_chosen(token_tags@.len(), next_chosen);
                assert(next_used =~= used.update(found_idx as int, true)) by {
                    assert forall|t: int| 0 <= t < token_tags@.len()
                        implies (#[trigger] next_used[t])
                            == used.update(found_idx as int, true)[t] by {
                        if t == found_idx as int {
                            assert(next_chosen[chosen@.len() as int] == found_idx);
                        } else {
                            if next_used[t] {
                                let k = choose|k: int|
                                    0 <= k < next_chosen.len()
                                    && (#[trigger] next_chosen[k]) as int == t;
                                assert(k < chosen@.len());
                                assert(chosen@[k] == next_chosen[k]);
                            }
                            if used[t] {
                                let k = choose|k: int|
                                    0 <= k < chosen@.len()
                                    && (#[trigger] chosen@[k]) as int == t;
                                assert(next_chosen[k] == chosen@[k]);
                            }
                        }
                    };
                };
                lemma_mark_used_counts_prefix(
                    token_tags@,
                    used,
                    found_idx as int,
                    token_tags@[found_idx as int],
                    token_tags@.len() as int,
                );
                assert forall|tag: u16|
                    spec_port_tag_demand(ports@, next_p as int, tag)
                        <= #[trigger] spec_unused_tag_count(token_tags@, next_used, tag) by {
                    assert(spec_port_tag_demand(ports@, p as int, tag)
                        <= spec_unused_tag_count(token_tags@, used, tag));
                    lemma_mark_used_counts_prefix(
                        token_tags@,
                        used,
                        found_idx as int,
                        tag,
                        token_tags@.len() as int,
                    );
                    if tag == token_tags@[found_idx as int] {
                        match guard {
                            Some(req) => {
                                assert(req == tag);
                                assert(spec_port_tag_demand(ports@, p as int, tag)
                                    == spec_port_tag_demand(ports@, next_p as int, tag) + 1);
                            }
                            None => {
                                assert(spec_unused_tag_count(token_tags@, used, tag)
                                    > spec_port_tag_demand(ports@, next_p as int, tag));
                            }
                        }
                    }
                };
            }

            proof {
                let next_chosen = chosen@.push(found_idx);
                assert forall|a: Seq<usize>|
                    #[trigger] spec_valid_place_assignment(ports@, token_tags@, a)
                    implies spec_lex_le(next_chosen, a) by {
                    assert(spec_lex_le(chosen@, a));
                    if exists|k: int| #[trigger] spec_smaller_at(chosen@, a, k) {
                        let k = choose|k: int| #[trigger] spec_smaller_at(chosen@, a, k);
                        assert forall|i: int| 0 <= i < k implies #[trigger] next_chosen[i] == a[i] by {
                            assert(chosen@[i] == a[i]);
                        };
                        assert(spec_smaller_at(next_chosen, a, k));
                    } else {
                        assert forall|i: int| 0 <= i < p implies #[trigger] next_chosen[i] == a[i] by {
                            assert(chosen@[i] == a[i]);
                        };
                        if found_idx < a[p as int] {
                            assert(spec_smaller_at(next_chosen, a, p as int));
                        }
                    }
                };
            }
            chosen.push(found_idx);
            p = next_p;
        }

        proof {
            assert(spec_valid_place_assignment(ports@, token_tags@, chosen@));
        }
        Some(chosen)
    }

    // =========================================================================
    // Append-only continuation revision witness (PROOF-CANDIDATE-015)
    // =========================================================================

    /// Opaque revision-existence witness minted strictly by [`ContinuationArena::push`].
    ///
    /// Because [`ContinuationArena`] is append-only, every minted `ContinuationSlot`
    /// remains permanently in-bounds for total lookup without silent `Option` fallbacks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct ContinuationSlot {
        index: usize,
        revision: RevisionId,
    }

    impl ContinuationSlot {
        /// Spec view of the arena index carried by this witness.
        pub(crate) closed spec fn spec_index(self) -> usize {
            self.index
        }

        /// Spec view of the [`RevisionId`] carried by this witness.
        pub(crate) closed spec fn spec_revision(self) -> RevisionId {
            self.revision
        }
    }

    /// The net of a scope that owns a transition or a marking.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ScopeWorkflowOwner {
        /// The active net.
        Active,
        /// The net of an isolated splice.
        Continuation(ContinuationSlot),
    }

    /// Add `net` to `nets`.
    fn push_net(nets: &mut Vec<ScopeWorkflowOwner>, net: ScopeWorkflowOwner)
        ensures
            final(nets)@ == old(nets)@.push(net),
            final(nets)@.contains(net),
            forall|other: ScopeWorkflowOwner|
                old(nets)@.contains(other) ==> #[trigger] final(nets)@.contains(other),
    {
        nets.push(net);
        proof {
            assert(nets@[nets@.len() - 1] == net);
            assert forall|other: ScopeWorkflowOwner| old(nets)@.contains(other) implies
                #[trigger] nets@.contains(other) by {
                let i = choose|i: int| 0 <= i < old(nets)@.len() && old(nets)@[i] == other;
                assert(nets@[i] == other);
            }
        }
    }

    /// Append-only arena mapping strictly increasing [`RevisionId`]s to continuation states,
    /// keyed by total [`ContinuationSlot`] witnesses (`PROOF-CANDIDATE-015`).
    ///
    /// Each entry names the net around it: the one whose transition it replaced. That net is
    /// older, so going outwards always ends at the active net.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct ContinuationArena<T> {
        entries: Vec<(RevisionId, ScopeWorkflowOwner, T)>,
    }

    /// Spec predicate: `owner` is the active net or one of the first `end` entries.
    pub(crate) closed spec fn spec_owner_before<T>(
        entries: Seq<(RevisionId, ScopeWorkflowOwner, T)>,
        owner: ScopeWorkflowOwner,
        end: int,
    ) -> bool {
        owner matches ScopeWorkflowOwner::Continuation(slot) ==> (slot.index as int) < end
            && slot.index < entries.len() && entries[slot.index as int].0 == slot.revision
    }

    /// Spec predicate: every entry lies in the active net or in an earlier entry.
    pub(crate) open spec fn spec_nested<T>(
        entries: Seq<(RevisionId, ScopeWorkflowOwner, T)>,
    ) -> bool {
        forall|i: int|
            0 <= i < entries.len() ==> spec_owner_before(entries, (#[trigger] entries[i]).1, i)
    }

    /// Number of entries up to and including the one that `owner` names.
    pub(crate) closed spec fn spec_owner_rank(owner: ScopeWorkflowOwner) -> nat {
        match owner {
            ScopeWorkflowOwner::Active => 0,
            ScopeWorkflowOwner::Continuation(slot) => (slot.index + 1) as nat,
        }
    }

    /// Specification of the nets around `owner`, innermost first. The last is the active net.
    pub(crate) closed spec fn spec_outer_nets<T>(
        entries: Seq<(RevisionId, ScopeWorkflowOwner, T)>,
        owner: ScopeWorkflowOwner,
    ) -> Seq<ScopeWorkflowOwner>
        decreases spec_owner_rank(owner),
    {
        match owner {
            ScopeWorkflowOwner::Active => Seq::empty(),
            ScopeWorkflowOwner::Continuation(slot) => {
                let outer = entries[slot.index as int].1;
                if spec_owner_rank(outer) < spec_owner_rank(owner) {
                    seq![outer] + spec_outer_nets(entries, outer)
                } else {
                    Seq::empty()
                }
            }
        }
    }

    impl<T> ContinuationArena<T> {
        /// Spec view of the stored entries: revision, surrounding net, value.
        pub(crate) closed spec fn spec_entries(&self) -> Seq<(RevisionId, ScopeWorkflowOwner, T)> {
            self.entries@
        }

        /// Spec predicate: `slot` is a valid witness for this arena.
        pub(crate) open spec fn spec_contains(&self, slot: ContinuationSlot) -> bool {
            (slot.spec_index() as int) < self.spec_entries().len()
                && self.spec_entries()[slot.spec_index() as int].0 == slot.spec_revision()
        }

        /// Spec predicate: `owner` is the active net or an entry of this arena.
        pub(crate) open spec fn spec_owns(&self, owner: ScopeWorkflowOwner) -> bool {
            owner matches ScopeWorkflowOwner::Continuation(slot) ==> self.spec_contains(slot)
        }

        /// Create an empty append-only continuation arena.
        #[inline]
        #[must_use]
        pub(crate) const fn new() -> (out: Self)
            ensures
                out.spec_entries().len() == 0,
                spec_nested(out.spec_entries()),
        {
            Self { entries: Vec::new() }
        }

        /// Append a new continuation entry under `revision` inside the net `outer`, returning a
        /// permanent [`ContinuationSlot`] witness while preserving every previously minted witness.
        pub(crate) fn push(
            &mut self,
            revision: RevisionId,
            outer: ScopeWorkflowOwner,
            value: T,
        ) -> (slot: ContinuationSlot)
            requires
                spec_nested(old(self).spec_entries()),
                old(self).spec_owns(outer),
            ensures
                spec_nested(final(self).spec_entries()),
                final(self).spec_entries() == old(self).spec_entries().push((revision, outer, value)),
                final(self).spec_entries().len() == old(self).spec_entries().len() + 1,
                final(self).spec_contains(slot),
                slot.spec_revision() == revision,
                slot.spec_index() == old(self).spec_entries().len(),
                forall|prev: ContinuationSlot|
                    old(self).spec_contains(prev) ==> (
                        #[trigger] final(self).spec_contains(prev)
                        && final(self).spec_entries()[prev.spec_index() as int]
                            == old(self).spec_entries()[prev.spec_index() as int]
                    ),
        {
            let index = self.entries.len();
            self.entries.push((revision, outer, value));
            ContinuationSlot { index, revision }
        }

        /// Return the nets around `owner`, innermost first. The last is the active net.
        #[must_use]
        pub(crate) fn outer_nets(&self, owner: ScopeWorkflowOwner) -> (out: Vec<ScopeWorkflowOwner>)
            requires
                spec_nested(self.spec_entries()),
                self.spec_owns(owner),
            ensures
                out@ == spec_outer_nets(self.spec_entries(), owner),
                forall|i: int| 0 <= i < out@.len() ==> self.spec_owns(#[trigger] out@[i]),
                owner is Continuation ==> out@.len() > 0
                    && out@.last() == ScopeWorkflowOwner::Active,
                owner is Active ==> out@.len() == 0,
        {
            let mut out = Vec::new();
            let mut cursor = owner;
            while let ScopeWorkflowOwner::Continuation(slot) = cursor
                invariant
                    spec_nested(self.entries@),
                    self.spec_owns(cursor),
                    out@ + spec_outer_nets(self.entries@, cursor)
                        =~= spec_outer_nets(self.entries@, owner),
                    forall|i: int| 0 <= i < out@.len() ==> self.spec_owns(#[trigger] out@[i]),
                    out@.len() == 0 ==> cursor == owner,
                    out@.len() > 0 ==> owner is Continuation && out@.last() == cursor,
                ensures
                    cursor is Active,
                decreases spec_owner_rank(cursor),
            {
                let outer = self.entries[slot.index].1;
                proof {
                    assert(spec_owner_before(self.entries@, self.entries@[slot.index as int].1, slot.index as int));
                }
                out.push(outer);
                cursor = outer;
            }
            proof { assert(spec_outer_nets(self.entries@, cursor) =~= Seq::<ScopeWorkflowOwner>::empty()); }
            out
        }

        /// Return every net of the scope except `owner`.
        #[must_use]
        pub(crate) fn other_nets(&self, owner: ScopeWorkflowOwner) -> (out: Vec<ScopeWorkflowOwner>)
            requires
                self.spec_owns(owner),
            ensures
                forall|net: ScopeWorkflowOwner|
                    #[trigger] out@.contains(net) <==> self.spec_owns(net) && net != owner,
                forall|i: int, j: int| 0 <= i < j < out@.len() ==> out@[i] != out@[j],
        {
            let mut out = Vec::new();
            if let ScopeWorkflowOwner::Continuation(_) = owner {
                out.push(ScopeWorkflowOwner::Active);
            }
            let mut index: usize = 0;
            proof { assert(out@.len() > 0 ==> out@[0] == ScopeWorkflowOwner::Active); }
            while index < self.entries.len()
                invariant
                    index <= self.entries@.len(),
                    self.spec_owns(owner),
                    forall|i: int| 0 <= i < out@.len() ==> {
                        &&& spec_owner_before(self.entries@, #[trigger] out@[i], index as int)
                        &&& out@[i] != owner
                    },
                    forall|net: ScopeWorkflowOwner|
                        spec_owner_before(self.entries@, net, index as int) && net != owner
                            ==> #[trigger] out@.contains(net),
                    forall|i: int, j: int| 0 <= i < j < out@.len() ==> out@[i] != out@[j],
                decreases self.entries@.len() - index,
            {
                let slot = ContinuationSlot { index, revision: self.entries[index].0 };
                let is_owner = match owner {
                    ScopeWorkflowOwner::Active => false,
                    ScopeWorkflowOwner::Continuation(own) => own.index == index,
                };
                if !is_owner {
                    push_net(&mut out, ScopeWorkflowOwner::Continuation(slot));
                }
                proof {
                    assert forall|net: ScopeWorkflowOwner|
                        spec_owner_before(self.entries@, net, index + 1) && net != owner implies
                        #[trigger] out@.contains(net) by {
                        if !spec_owner_before(self.entries@, net, index as int) {
                            assert(net == ScopeWorkflowOwner::Continuation(slot));
                        }
                    }
                }
                index += 1;
            }
            out
        }

        /// Total lookup of the continuation value witnessed by `slot`.
        #[inline]
        #[must_use]
        pub(crate) fn get(&self, slot: ContinuationSlot) -> (out: &T)
            requires
                self.spec_contains(slot),
            ensures
                *out == self.spec_entries()[slot.spec_index() as int].2,
        {
            &self.entries[slot.index].2
        }
    }

    // =========================================================================
    // Where a token at the exit of a nested net goes
    // =========================================================================

    /// What an output place is in its net.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum OutputRole {
        /// The exit of the net.
        Exit,
        /// A terminal of the net.
        Terminal,
        /// Any other place.
        Interior,
    }

    /// One net around a nested net, with the outputs of the transition that the nested net
    /// replaced. A token at the exit of the nested net goes to each of these outputs.
    #[derive(Debug)]
    pub(crate) struct OuterNet {
        /// The surrounding net.
        pub(crate) net: ScopeWorkflowOwner,
        /// Outputs of the replaced transition, in order.
        pub(crate) outputs: Vec<(PlaceId, OutputRole)>,
    }

    /// One place that gets a token when a token reaches the exit of a nested net.
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct ExitPlace {
        /// The net that holds the place.
        pub(crate) net: ScopeWorkflowOwner,
        /// The place.
        pub(crate) place: PlaceId,
        /// `true` if the place is a terminal of `net`.
        pub(crate) is_terminal: bool,
    }

    /// Specification of the places among the first `count` outputs that keep the token.
    ///
    /// If `passes_on`, a token at the exit of this net goes on to the net around it.
    pub(crate) open spec fn spec_kept_places(
        outer: OuterNet,
        passes_on: bool,
        count: int,
    ) -> Seq<ExitPlace>
        decreases count,
    {
        if count <= 0 {
            Seq::empty()
        } else {
            let before = spec_kept_places(outer, passes_on, count - 1);
            let (place, role) = outer.outputs@[count - 1];
            if passes_on && role == OutputRole::Exit {
                before
            } else {
                before.push(
                    ExitPlace { net: outer.net, place, is_terminal: role == OutputRole::Terminal },
                )
            }
        }
    }

    /// Specification of how many of the first `count` outputs are the exit of their net.
    pub(crate) open spec fn spec_exit_count(outer: OuterNet, count: int) -> nat
        decreases count,
    {
        if count <= 0 {
            0
        } else {
            spec_exit_count(outer, count - 1) + if outer.outputs@[count - 1].1 == OutputRole::Exit {
                1nat
            } else {
                0nat
            }
        }
    }

    /// Specification of `places`, `times` times in a row.
    pub(crate) open spec fn spec_repeat(places: Seq<ExitPlace>, times: nat) -> Seq<ExitPlace>
        decreases times,
    {
        if times == 0 {
            Seq::empty()
        } else {
            spec_repeat(places, (times - 1) as nat) + places
        }
    }

    /// Specification of the places that get a token when one reaches the exit of the net
    /// inside `nets[from]`, one entry for each token, nearest net first.
    ///
    /// Each output of the nearest net that is the exit of that net stands for all places of
    /// the nets further out. Only the last net keeps a token at its exit.
    pub(crate) open spec fn spec_exit_places(nets: Seq<OuterNet>, from: int) -> Seq<ExitPlace>
        decreases nets.len() - from,
    {
        if from < 0 || from >= nets.len() {
            Seq::empty()
        } else {
            let outer = nets[from];
            let passes_on = from + 1 < nets.len();
            let kept = spec_kept_places(outer, passes_on, outer.outputs@.len() as int);
            if passes_on {
                kept + spec_repeat(
                    spec_exit_places(nets, from + 1),
                    spec_exit_count(outer, outer.outputs@.len() as int),
                )
            } else {
                kept
            }
        }
    }

    /// Add `more` to the end of `places`.
    fn append_places(places: &mut Vec<ExitPlace>, more: &[ExitPlace])
        ensures
            final(places)@ == old(places)@ + more@,
    {
        let mut idx: usize = 0;
        proof { assert(places@ =~= places@ + more@.subrange(0, 0)); }
        while idx < more.len()
            invariant
                idx <= more@.len(),
                places@ == old(places)@ + more@.subrange(0, idx as int),
            decreases more@.len() - idx,
        {
            places.push(more[idx]);
            idx += 1;
            proof { assert(places@ =~= old(places)@ + more@.subrange(0, idx as int)); }
        }
        proof { assert(more@.subrange(0, more@.len() as int) =~= more@); }
    }

    /// Return the places that get a token when one reaches the exit of the net inside
    /// `nets[from]`, one entry for each token.
    #[must_use]
    fn exit_places_from(nets: &[OuterNet], from: usize) -> (out: Vec<ExitPlace>)
        ensures
            out@ == spec_exit_places(nets@, from as int),
        decreases nets@.len() - from,
    {
        let mut out: Vec<ExitPlace> = Vec::new();
        if from >= nets.len() {
            return out;
        }
        let outer = &nets[from];
        let passes_on = from + 1 < nets.len();
        let mut exits: usize = 0;
        let mut idx: usize = 0;
        while idx < outer.outputs.len()
            invariant
                idx <= outer.outputs@.len(),
                exits <= idx,
                exits as nat == spec_exit_count(*outer, idx as int),
                out@ == spec_kept_places(*outer, passes_on, idx as int),
            decreases outer.outputs@.len() - idx,
        {
            let (place, role) = outer.outputs[idx];
            let (is_exit, is_terminal) = match role {
                OutputRole::Exit => (true, false),
                OutputRole::Terminal => (false, true),
                OutputRole::Interior => (false, false),
            };
            if is_exit {
                exits += 1;
            }
            if !(passes_on && is_exit) {
                out.push(ExitPlace { net: outer.net, place, is_terminal });
            }
            idx += 1;
        }
        if passes_on && exits > 0 {
            let further = exit_places_from(nets, from + 1);
            let mut copy: usize = 0;
            proof { assert(out@ + spec_repeat(further@, 0) =~= out@); }
            while copy < exits
                invariant
                    copy <= exits,
                    out@ == spec_kept_places(*outer, true, outer.outputs@.len() as int)
                        + spec_repeat(further@, copy as nat),
                decreases exits - copy,
            {
                append_places(&mut out, &further);
                proof {
                    assert(out@ =~= spec_kept_places(*outer, true, outer.outputs@.len() as int)
                        + spec_repeat(further@, (copy + 1) as nat));
                }
                copy += 1;
            }
        }
        out
    }

    /// Return the places that get a token when one reaches the exit of a net that lies inside
    /// `nets`, innermost first. There is one entry for each token.
    ///
    /// The kernel moves tokens with this function and reserves room for a splice with it.
    #[must_use]
    pub(crate) fn exit_places(nets: &[OuterNet]) -> (out: Vec<ExitPlace>)
        ensures
            out@ == spec_exit_places(nets@, 0),
    {
        exit_places_from(nets, 0)
    }

    /// Specification of the terminals among the first `count` places, in order.
    pub(crate) open spec fn spec_terminal_places(places: Seq<ExitPlace>, count: int) -> Seq<PlaceId>
        decreases count,
    {
        if count <= 0 {
            Seq::empty()
        } else {
            let before = spec_terminal_places(places, count - 1);
            if places[count - 1].is_terminal { before.push(places[count - 1].place) } else { before }
        }
    }

    /// Return what a splice must reserve for a write to the exit of its net: the terminals
    /// among `places`, and the number of tokens that the write becomes.
    #[must_use]
    pub(crate) fn exit_reservation(
        places: &[ExitPlace],
    ) -> (out: (Vec<PlaceId>, ExitOutputFanout))
        ensures
            out.0@ == spec_terminal_places(places@, places@.len() as int),
            1 <= places@.len() <= 64 ==> out.1@ == places@.len(),
            places@.len() == 0 ==> out.1@ == 1,
            places@.len() > 64 ==> out.1@ == 64,
    {
        let mut terminals = Vec::new();
        let mut idx: usize = 0;
        while idx < places.len()
            invariant
                idx <= places@.len(),
                terminals@ == spec_terminal_places(places@, idx as int),
            decreases places@.len() - idx,
        {
            if places[idx].is_terminal {
                terminals.push(places[idx].place);
            }
            idx += 1;
        }
        (terminals, ExitOutputFanout::saturating_from_usize(places.len()))
    }

    // =========================================================================
    // Which inputs a step reads its context from
    // =========================================================================

    /// Specification of the event and context of each dependency among the first `count`
    /// inputs, in port order. Control inputs give no context.
    pub(crate) open spec fn spec_dependencies(
        inputs: Seq<ConsumedInput>,
        count: int,
    ) -> Seq<(EventId, ContextId)>
        decreases count,
    {
        if count <= 0 {
            Seq::empty()
        } else {
            let before = spec_dependencies(inputs, count - 1);
            let (kind, origin, context) = inputs[count - 1];
            if kind == PortKind::Dependency { before.push((origin, context)) } else { before }
        }
    }

    /// Return the event and context of each dependency among `inputs`, in port order.
    #[must_use]
    pub(crate) fn dependencies(inputs: &[ConsumedInput]) -> (out: Vec<(EventId, ContextId)>)
        ensures
            out@ == spec_dependencies(inputs@, inputs@.len() as int),
    {
        let mut out = Vec::new();
        let mut idx: usize = 0;
        while idx < inputs.len()
            invariant
                idx <= inputs@.len(),
                out@ == spec_dependencies(inputs@, idx as int),
            decreases inputs@.len() - idx,
        {
            let (kind, origin, context) = inputs[idx];
            match kind {
                PortKind::Dependency => out.push((origin, context)),
                PortKind::Control => {}
            }
            idx += 1;
        }
        out
    }

    /// Specification test that two dependencies carry the same context from the same event.
    pub(crate) open spec fn spec_same_source(
        a: (EventId, ContextId),
        b: (EventId, ContextId),
    ) -> bool {
        a.0.spec_producer() == b.0.spec_producer() && a.0.spec_seq() == b.0.spec_seq()
            && a.1@ == b.1@
    }

    /// How many different sources the dependencies of a step have.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum DependencySource {
        /// There is no dependency.
        None,
        /// All dependencies carry this context from one event, so nothing has to be joined.
        One(ContextId),
        /// Two dependencies differ, so their contexts have to be joined.
        Several,
    }

    /// Tell how many different sources `dependencies` have.
    #[must_use]
    pub(crate) fn dependency_source(
        dependencies: &[(EventId, ContextId)],
    ) -> (out: DependencySource)
        ensures
            match out {
                DependencySource::None => dependencies@.len() == 0,
                DependencySource::One(context) => dependencies@.len() > 0
                    && context == dependencies@[0].1
                    && forall|i: int|
                        0 <= i < dependencies@.len()
                            ==> spec_same_source(#[trigger] dependencies@[i], dependencies@[0]),
                DependencySource::Several => exists|i: int|
                    0 <= i < dependencies@.len()
                        && !spec_same_source(#[trigger] dependencies@[i], dependencies@[0]),
            },
    {
        if dependencies.is_empty() {
            return DependencySource::None;
        }
        let first = dependencies[0];
        let mut idx: usize = 1;
        while idx < dependencies.len()
            invariant
                1 <= idx <= dependencies@.len(),
                first == dependencies@[0],
                forall|i: int|
                    0 <= i < idx ==> spec_same_source(#[trigger] dependencies@[i], first),
            decreases dependencies@.len() - idx,
        {
            let other = dependencies[idx];
            let p_a = u64::from(*other.0.producer());
            let p_b = u64::from(*first.0.producer());
            let s_a = *other.0.seq();
            let s_b = *first.0.seq();
            let c_a = other.1.as_u64();
            let c_b = first.1.as_u64();
            let diff = (p_a ^ p_b) | (s_a ^ s_b) | (c_a ^ c_b);
            proof {
                assert(((p_a ^ p_b) | (s_a ^ s_b) | (c_a ^ c_b)) == 0u64
                    <==> (p_a == p_b && s_a == s_b && c_a == c_b)) by (bit_vector);
            }
            if diff != 0 {
                proof { assert(!spec_same_source(dependencies@[idx as int], dependencies@[0])); }
                return DependencySource::Several;
            }
            idx += 1;
        }
        DependencySource::One(first.1)
    }

    // =========================================================================
    // Derived replay-bound proofs (PROOF-CANDIDATE-003 & PROOF-CANDIDATE-006)
    // =========================================================================

    /// Sum of `{0, 1}` step deltas across `events` steps.
    pub open spec fn spec_step_sum(deltas: Seq<nat>) -> nat
        decreases deltas.len(),
    {
        if deltas.len() == 0 {
            0
        } else {
            spec_step_sum(deltas.drop_last()) + deltas.last()
        }
    }

    /// Inductive bound: if each event contributes at most `1` entity, the total
    /// count never exceeds `deltas.len()`.
    proof fn lemma_unit_step_sum_bounded(deltas: Seq<nat>)
        requires
            forall|i: int| 0 <= i < deltas.len() ==> (#[trigger] deltas[i]) <= 1nat,
        ensures
            spec_step_sum(deltas) <= deltas.len(),
        decreases deltas.len(),
    {
        if deltas.len() > 0 {
            lemma_unit_step_sum_bounded(deltas.drop_last());
        }
    }

    /// Prove that materialized `Job` count never exceeds accepted event count
    /// (`<= KERNEL_MAX_EVENTS = 65_536`, `PROOF-CANDIDATE-006`).
    pub proof fn lemma_jobs_bounded_by_events(job_deltas: Seq<nat>)
        requires
            job_deltas.len() <= KERNEL_MAX_EVENTS,
            forall|i: int| 0 <= i < job_deltas.len() ==> (#[trigger] job_deltas[i]) <= 1nat,
        ensures
            spec_step_sum(job_deltas) <= job_deltas.len(),
            spec_step_sum(job_deltas) <= KERNEL_MAX_EVENTS,
    {
        lemma_unit_step_sum_bounded(job_deltas);
    }

    /// Prove that materialized `ScopeInstance` count never exceeds accepted event count
    /// (`<= KERNEL_MAX_EVENTS = 65_536`).
    pub proof fn lemma_scopes_bounded_by_events(scope_deltas: Seq<nat>)
        requires
            scope_deltas.len() <= KERNEL_MAX_EVENTS,
            forall|i: int| 0 <= i < scope_deltas.len() ==> (#[trigger] scope_deltas[i]) <= 1nat,
        ensures
            spec_step_sum(scope_deltas) <= scope_deltas.len(),
            spec_step_sum(scope_deltas) <= KERNEL_MAX_EVENTS,
    {
        lemma_unit_step_sum_bounded(scope_deltas);
    }

    /// Prove that durable context-log entries (at most 1 pre-seed + at most 1 per accepted event)
    /// never exceed `accepted_events + 1 <= KERNEL_MAX_EVENTS + 1` (`65_537`, `PROOF-CANDIDATE-003`).
    pub proof fn lemma_context_entries_bounded_by_events_plus_one(
        pre_seed: nat,
        context_deltas: Seq<nat>,
    )
        requires
            pre_seed <= 1nat,
            context_deltas.len() <= KERNEL_MAX_EVENTS,
            forall|i: int| 0 <= i < context_deltas.len() ==> (#[trigger] context_deltas[i]) <= 1nat,
        ensures
            pre_seed + spec_step_sum(context_deltas) <= context_deltas.len() + 1,
            pre_seed + spec_step_sum(context_deltas) <= KERNEL_MAX_EVENTS + 1,
    {
        lemma_unit_step_sum_bounded(context_deltas);
    }

    /// Closed operator steering admission transition targeting [`CoordinatorSteeringState`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum SteeringAction {
        /// Pause new `Job` admissions (`Running -> Paused`).
        Pause,
        /// Resume new `Job` admissions (`Paused -> Running`).
        Resume,
    }

    /// Canonical specification of valid [`CoordinatorSteeringState`] transitions.
    pub open spec fn spec_steering_transition(
        current: CoordinatorSteeringState,
        action: SteeringAction,
    ) -> Option<CoordinatorSteeringState> {
        match (current, action) {
            (CoordinatorSteeringState::Running, SteeringAction::Pause) => {
                Some(CoordinatorSteeringState::Paused)
            }
            (CoordinatorSteeringState::Paused, SteeringAction::Resume) => {
                Some(CoordinatorSteeringState::Running)
            }
            _ => None,
        }
    }

    /// Executable Verus-verified steering state transition law.
    #[inline]
    #[must_use]
    pub const fn check_steering_transition(
        current: CoordinatorSteeringState,
        action: SteeringAction,
    ) -> (out: Option<CoordinatorSteeringState>)
        ensures
            out == spec_steering_transition(current, action),
            out matches Some(next) ==> next != current,
    {
        match (current, action) {
            (CoordinatorSteeringState::Running, SteeringAction::Pause) => {
                Some(CoordinatorSteeringState::Paused)
            }
            (CoordinatorSteeringState::Paused, SteeringAction::Resume) => {
                Some(CoordinatorSteeringState::Running)
            }
            _ => None,
        }
    }

    /// Canonical specification of whether another [`crate::SteeringGuidance`] entry fits
    /// below [`MAX_PENDING_STEERING_GUIDANCE`].
    pub open spec fn spec_steering_guidance_queue_allowed(current_len: usize) -> bool {
        current_len < MAX_PENDING_STEERING_GUIDANCE
    }

    /// Executable Verus-verified capacity check for queueing [`crate::SteeringGuidance`].
    #[inline]
    #[must_use]
    pub const fn check_steering_guidance_queue_allowed(current_len: usize) -> (out: bool)
        ensures
            out == spec_steering_guidance_queue_allowed(current_len),
            out ==> current_len + 1 <= MAX_PENDING_STEERING_GUIDANCE,
    {
        current_len < MAX_PENDING_STEERING_GUIDANCE
    }

    /// Formal proof that steering transitions strictly alternate between `Running` and `Paused`
    /// without redundant self-loops, and that `Paused` always forbids new `Job` submissions.
    pub proof fn lemma_steering_transition_strict_alternation(
        current: CoordinatorSteeringState,
        action: SteeringAction,
    )
        ensures
            match spec_steering_transition(current, action) {
                Some(next) => next != current && next.spec_allows_admissions() != current.spec_allows_admissions(),
                None => true,
            },
            !CoordinatorSteeringState::Paused.spec_allows_admissions(),
    {
    }

    /// Prove that any subset of jobs (such as `InDoubt` jobs) is bounded by total jobs
    /// and therefore by `KERNEL_MAX_EVENTS` (`65_536`).
    pub proof fn lemma_in_doubt_jobs_bounded_by_events(
        in_doubt_count: nat,
        job_deltas: Seq<nat>,
    )
        requires
            in_doubt_count <= spec_step_sum(job_deltas),
            job_deltas.len() <= KERNEL_MAX_EVENTS,
            forall|i: int| 0 <= i < job_deltas.len() ==> (#[trigger] job_deltas[i]) <= 1nat,
        ensures
            in_doubt_count <= KERNEL_MAX_EVENTS,
    {
        lemma_jobs_bounded_by_events(job_deltas);
    }

    // =========================================================================
    // Multi-Session Colored Petri Net laws, reverse lookup, and head confluence
    // =========================================================================

    /// Closed lifecycle transition input targeting one [`SessionStatus`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum SessionAction {
        /// Complete an `Active` `Session` after its root `exit` `Token` arrives and all work drains.
        Complete,
        /// Cancel an `Active` `Session` while isolating sibling `Session`s.
        Cancel,
    }

    /// Canonical specification of valid [`SessionStatus`] transitions.
    pub open spec fn spec_session_transition(
        current: SessionStatus,
        ready_to_complete: bool,
        action: SessionAction,
    ) -> Option<SessionStatus> {
        match (current, action) {
            (SessionStatus::Active, SessionAction::Complete) if ready_to_complete => {
                Some(SessionStatus::Completed)
            }
            (SessionStatus::Active, SessionAction::Cancel) => Some(SessionStatus::Cancelled),
            _ => None,
        }
    }

    /// Executable Verus-verified [`SessionStatus`] transition check.
    #[inline]
    #[must_use]
    pub const fn check_session_transition(
        current: SessionStatus,
        ready_to_complete: bool,
        action: SessionAction,
    ) -> (out: Option<SessionStatus>)
        ensures
            out == spec_session_transition(current, ready_to_complete, action),
            out matches Some(next) ==> (!next.spec_is_active() && current.spec_is_active()),
            !current.spec_is_active() ==> out is None,
            (action == SessionAction::Complete && !ready_to_complete) ==> out is None,
    {
        match (current, action) {
            (SessionStatus::Active, SessionAction::Complete) if ready_to_complete => {
                Some(SessionStatus::Completed)
            }
            (SessionStatus::Active, SessionAction::Cancel) => Some(SessionStatus::Cancelled),
            _ => None,
        }
    }

    /// Prove that terminal [`SessionStatus`] states (`Completed` and `Cancelled`) are absorbing
    /// and that completion strictly requires `ready_to_complete`.
    pub proof fn lemma_session_terminal_is_absorbing(
        current: SessionStatus,
        ready_to_complete: bool,
        action: SessionAction,
    )
        ensures
            !current.spec_is_active()
                ==> spec_session_transition(current, ready_to_complete, action) is None,
            !ready_to_complete
                ==> spec_session_transition(current, ready_to_complete, SessionAction::Complete)
                    is None,
    {
    }

    /// Canonical specification of whether a `Job` belonging to a `Session` may be admitted.
    pub open spec fn spec_session_admission_allowed(
        global_steering: CoordinatorSteeringState,
        session_steering: CoordinatorSteeringState,
        session_status: SessionStatus,
    ) -> bool {
        global_steering.spec_allows_admissions()
            && session_steering.spec_allows_admissions()
            && session_status.spec_is_active()
    }

    /// Executable Verus-verified check governing whether a `Job` in a `Session` may be submitted.
    #[inline]
    #[must_use]
    pub const fn check_session_admission_allowed(
        global_steering: CoordinatorSteeringState,
        session_steering: CoordinatorSteeringState,
        session_status: SessionStatus,
    ) -> (out: bool)
        ensures
            out == spec_session_admission_allowed(global_steering, session_steering, session_status),
    {
        global_steering.allows_admissions()
            && session_steering.allows_admissions()
            && session_status.is_active()
    }

    /// Prove per-`Session` pause and cancellation isolation: pausing or cancelling one `Session`
    /// never blocks admissions for an `Active`, unpaused sibling `Session` when global steering runs.
    pub proof fn lemma_session_isolation_admission(
        paused_or_cancelled_steering: CoordinatorSteeringState,
        paused_or_cancelled_status: SessionStatus,
    )
        requires
            !paused_or_cancelled_steering.spec_allows_admissions()
                || !paused_or_cancelled_status.spec_is_active(),
        ensures
            !spec_session_admission_allowed(
                CoordinatorSteeringState::Running,
                paused_or_cancelled_steering,
                paused_or_cancelled_status,
            ),
            spec_session_admission_allowed(
                CoordinatorSteeringState::Running,
                CoordinatorSteeringState::Running,
                SessionStatus::Active,
            ),
    {
    }

    /// Specification predicate: `ContextId` ownership check allowing fresh or same-`Session` reuse.
    pub open spec fn spec_context_ownership_valid(
        existing_owner: Option<SessionId>,
        requester: SessionId,
    ) -> bool {
        match existing_owner {
            None => true,
            Some(owner) => owner@ == requester@,
        }
    }

    /// Executable Verus-verified check ensuring every `ContextId` belongs to at most one `SessionId`.
    #[inline]
    #[must_use]
    pub const fn check_context_ownership(
        existing_owner: Option<SessionId>,
        requester: SessionId,
    ) -> (out: bool)
        ensures
            out == spec_context_ownership_valid(existing_owner, requester),
    {
        match existing_owner {
            None => true,
            Some(owner) => owner.as_u64() == requester.as_u64(),
        }
    }

    /// Specification predicate: `true` iff two tokens belong to the same `SessionId`.
    pub open spec fn spec_same_session_tokens(first: SessionId, candidate: SessionId) -> bool {
        first@ == candidate@
    }

    /// Executable Verus-verified check preventing cross-`Session` token synchronization on a `Transition`.
    #[inline]
    #[must_use]
    pub const fn check_same_session_tokens(first: SessionId, candidate: SessionId) -> (out: bool)
        ensures
            out == spec_same_session_tokens(first, candidate),
    {
        first.as_u64() == candidate.as_u64()
    }

    /// Spec equality on `(CausalDepth, EventId)` session-head stamps.
    pub open spec fn spec_head_stamp_eq(
        a_depth: CausalDepth,
        a_event: EventId,
        b_depth: CausalDepth,
        b_event: EventId,
    ) -> bool {
        a_depth@ == b_depth@ && spec_event_ids_match(a_event, b_event)
    }

    /// Strict lexicographic total order on `(CausalDepth, ProducerId, LocalSeq)` stamps
    /// governing confluent `Session` head `ContextId` selection.
    pub open spec fn spec_head_stamp_gt(
        cand_depth: CausalDepth,
        cand_event: EventId,
        cur_depth: CausalDepth,
        cur_event: EventId,
    ) -> bool {
        cand_depth@ > cur_depth@
            || (cand_depth@ == cur_depth@
                && cand_event.spec_producer() > cur_event.spec_producer())
            || (cand_depth@ == cur_depth@
                && cand_event.spec_producer() == cur_event.spec_producer()
                && cand_event.spec_seq() > cur_event.spec_seq())
    }

    /// Return `true` iff `(cand_depth, cand_event)` strictly dominates `(cur_depth, cur_event)`
    /// in the confluent session-head join-semilattice.
    #[inline]
    #[must_use]
    pub const fn should_advance_session_head(
        cur_depth: CausalDepth,
        cur_event: EventId,
        cand_depth: CausalDepth,
        cand_event: EventId,
    ) -> (out: bool)
        ensures
            out == spec_head_stamp_gt(cand_depth, cand_event, cur_depth, cur_event),
    {
        if cand_depth.as_u16() != cur_depth.as_u16() {
            cand_depth.as_u16() > cur_depth.as_u16()
        } else if *cand_event.producer() != *cur_event.producer() {
            *cand_event.producer() > *cur_event.producer()
        } else {
            *cand_event.seq() > *cur_event.seq()
        }
    }

    /// Spec join-semilattice update for a `Session`'s `(CausalDepth, EventId, ContextId)` head.
    pub open spec fn spec_join_head(
        cur: (CausalDepth, EventId, nat),
        cand: (CausalDepth, EventId, nat),
    ) -> (CausalDepth, EventId, nat) {
        if spec_head_stamp_gt(cand.0, cand.1, cur.0, cur.1) {
            cand
        } else {
            cur
        }
    }

    /// Prove that `spec_head_stamp_gt` is irreflexive.
    pub proof fn lemma_head_stamp_irreflexive(depth: CausalDepth, event: EventId)
        ensures
            !spec_head_stamp_gt(depth, event, depth, event),
    {
    }

    /// Prove that `spec_head_stamp_gt` is asymmetric.
    pub proof fn lemma_head_stamp_asymmetric(
        a_depth: CausalDepth,
        a_event: EventId,
        b_depth: CausalDepth,
        b_event: EventId,
    )
        requires
            spec_head_stamp_gt(a_depth, a_event, b_depth, b_event),
        ensures
            !spec_head_stamp_gt(b_depth, b_event, a_depth, a_event),
    {
    }

    /// Prove that `spec_head_stamp_gt` is transitive.
    pub proof fn lemma_head_stamp_transitive(
        a_depth: CausalDepth,
        a_event: EventId,
        b_depth: CausalDepth,
        b_event: EventId,
        c_depth: CausalDepth,
        c_event: EventId,
    )
        requires
            spec_head_stamp_gt(a_depth, a_event, b_depth, b_event),
            spec_head_stamp_gt(b_depth, b_event, c_depth, c_event),
        ensures
            spec_head_stamp_gt(a_depth, a_event, c_depth, c_event),
    {
    }

    /// Prove that `spec_head_stamp_gt` strictly orders any two distinct stamps.
    pub proof fn lemma_head_stamp_total(
        a_depth: CausalDepth,
        a_event: EventId,
        b_depth: CausalDepth,
        b_event: EventId,
    )
        requires
            !spec_head_stamp_eq(a_depth, a_event, b_depth, b_event),
        ensures
            spec_head_stamp_gt(a_depth, a_event, b_depth, b_event)
                || spec_head_stamp_gt(b_depth, b_event, a_depth, a_event),
    {
    }

    /// Prove that applying two distinct concurrent head updates in either replay order
    /// yields the identical `Session` head `ContextId` (causal replay confluence).
    pub proof fn lemma_head_join_commutative(
        base: (CausalDepth, EventId, nat),
        a: (CausalDepth, EventId, nat),
        b: (CausalDepth, EventId, nat),
    )
        requires
            !spec_head_stamp_eq(a.0, a.1, b.0, b.1),
        ensures
            spec_join_head(spec_join_head(base, a), b)
                == spec_join_head(spec_join_head(base, b), a),
    {
    }

    /// Prove that any strictly deeper causal descendant unconditionally advances `Session` head.
    pub proof fn lemma_head_causal_monotonicity(
        parent: (CausalDepth, EventId, nat),
        child: (CausalDepth, EventId, nat),
    )
        requires
            child.0@ > parent.0@,
        ensures
            spec_join_head(parent, child) == child,
    {
    }

    /// Formal model invariant linking every `SessionRecord`'s `head: ContextId` and every
    /// registered `ContextId -> SessionId` reverse lookup in a multi-session Petri net.
    pub open spec fn spec_session_registry_invariant(
        sessions: Map<nat, (SessionStatus, nat)>,
        ctx_to_session: Map<nat, nat>,
    ) -> bool {
        (forall|sid: nat|
            #[trigger] sessions.dom().contains(sid) ==> (
                ctx_to_session.dom().contains(sessions[sid].1)
                && ctx_to_session[sessions[sid].1] == sid
            ))
        && (forall|cid: nat|
            #[trigger] ctx_to_session.dom().contains(cid) ==> (
                sessions.dom().contains(ctx_to_session[cid])
            ))
    }

    /// Prove that an empty multi-session registry satisfies [`spec_session_registry_invariant`].
    pub proof fn lemma_session_registry_empty_valid()
        ensures
            spec_session_registry_invariant(
                Map::<nat, (SessionStatus, nat)>::empty(),
                Map::<nat, nat>::empty(),
            ),
    {
    }

    /// Prove that starting a fresh `Session` with an unowned initial `ContextId` preserves
    /// [`spec_session_registry_invariant`] and leaves every existing `Session` and reverse lookup untouched.
    pub proof fn lemma_session_registry_start_preserves_inv(
        sessions: Map<nat, (SessionStatus, nat)>,
        ctx_to_session: Map<nat, nat>,
        sid: nat,
        initial_ctx: nat,
    )
        requires
            spec_session_registry_invariant(sessions, ctx_to_session),
            !sessions.dom().contains(sid),
            !ctx_to_session.dom().contains(initial_ctx),
        ensures
            ({
                let next_sessions = sessions.insert(sid, (SessionStatus::Active, initial_ctx));
                let next_ctx = ctx_to_session.insert(initial_ctx, sid);
                spec_session_registry_invariant(next_sessions, next_ctx)
                    && next_ctx[initial_ctx] == sid
                    && forall|other: nat|
                        #[trigger] sessions.dom().contains(other)
                            ==> next_sessions[other] == sessions[other]
            }),
    {
        let next_sessions = sessions.insert(sid, (SessionStatus::Active, initial_ctx));
        let next_ctx = ctx_to_session.insert(initial_ctx, sid);
        assert forall|s: nat| #[trigger] next_sessions.dom().contains(s) implies (
            next_ctx.dom().contains(next_sessions[s].1) && next_ctx[next_sessions[s].1] == s
        ) by {
            if s != sid {
                assert(sessions.dom().contains(s));
                let existing_head = sessions[s].1;
                assert(ctx_to_session.dom().contains(existing_head));
                assert(existing_head != initial_ctx);
            }
        };
        assert forall|c: nat| #[trigger] next_ctx.dom().contains(c) implies (
            next_sessions.dom().contains(next_ctx[c])
        ) by {
            if c != initial_ctx {
                assert(ctx_to_session.dom().contains(c));
                assert(sessions.dom().contains(ctx_to_session[c]));
            }
        };
    }

    /// Prove that registering a fresh or self-owned `ContextId` and advancing `sid`'s head
    /// preserves [`spec_session_registry_invariant`] without disturbing any sibling `Session`.
    pub proof fn lemma_session_registry_advance_head_preserves_inv(
        sessions: Map<nat, (SessionStatus, nat)>,
        ctx_to_session: Map<nat, nat>,
        sid: nat,
        new_ctx: nat,
        advance_head: bool,
    )
        requires
            spec_session_registry_invariant(sessions, ctx_to_session),
            sessions.dom().contains(sid),
            !ctx_to_session.dom().contains(new_ctx) || ctx_to_session[new_ctx] == sid,
        ensures
            ({
                let next_ctx = ctx_to_session.insert(new_ctx, sid);
                let next_head = if advance_head { new_ctx } else { sessions[sid].1 };
                let next_sessions = sessions.insert(sid, (sessions[sid].0, next_head));
                spec_session_registry_invariant(next_sessions, next_ctx)
                    && next_ctx[new_ctx] == sid
                    && next_ctx[next_sessions[sid].1] == sid
                    && forall|other: nat|
                        #[trigger] sessions.dom().contains(other) && other != sid
                            ==> next_sessions[other] == sessions[other]
            }),
    {
        let next_ctx = ctx_to_session.insert(new_ctx, sid);
        let next_head = if advance_head { new_ctx } else { sessions[sid].1 };
        let next_sessions = sessions.insert(sid, (sessions[sid].0, next_head));
        assert forall|s: nat| #[trigger] next_sessions.dom().contains(s) implies (
            next_ctx.dom().contains(next_sessions[s].1) && next_ctx[next_sessions[s].1] == s
        ) by {
            if s != sid {
                assert(sessions.dom().contains(s));
                let other_head = sessions[s].1;
                assert(ctx_to_session.dom().contains(other_head));
                assert(ctx_to_session[other_head] == s);
                assert(other_head != new_ctx);
            } else if !advance_head {
                let old_head = sessions[sid].1;
                assert(ctx_to_session.dom().contains(old_head));
                assert(ctx_to_session[old_head] == sid);
            }
        };
        assert forall|c: nat| #[trigger] next_ctx.dom().contains(c) implies (
            next_sessions.dom().contains(next_ctx[c])
        ) by {
            if c != new_ctx {
                assert(ctx_to_session.dom().contains(c));
                assert(sessions.dom().contains(ctx_to_session[c]));
            }
        };
    }

    /// Prove that completing or cancelling one `Session` preserves [`spec_session_registry_invariant`]
    /// and leaves every sibling `Session`'s status, head, and context ownership intact.
    pub proof fn lemma_session_registry_status_transition_preserves_inv(
        sessions: Map<nat, (SessionStatus, nat)>,
        ctx_to_session: Map<nat, nat>,
        sid: nat,
        next_status: SessionStatus,
    )
        requires
            spec_session_registry_invariant(sessions, ctx_to_session),
            sessions.dom().contains(sid),
        ensures
            ({
                let next_sessions = sessions.insert(sid, (next_status, sessions[sid].1));
                spec_session_registry_invariant(next_sessions, ctx_to_session)
                    && forall|other: nat|
                        #[trigger] sessions.dom().contains(other) && other != sid
                            ==> next_sessions[other] == sessions[other]
            }),
    {
        let next_sessions = sessions.insert(sid, (next_status, sessions[sid].1));
        assert forall|s: nat| #[trigger] next_sessions.dom().contains(s) implies (
            ctx_to_session.dom().contains(next_sessions[s].1)
                && ctx_to_session[next_sessions[s].1] == s
        ) by {
            assert(sessions.dom().contains(s));
        };
        assert forall|c: nat| #[trigger] ctx_to_session.dom().contains(c) implies (
            next_sessions.dom().contains(ctx_to_session[c])
        ) by {
            assert(sessions.dom().contains(ctx_to_session[c]));
        };
    }

    /// Prove that registered `Session` count never exceeds accepted event count
    /// (`<= KERNEL_MAX_EVENTS = 65_536`).
    pub proof fn lemma_sessions_bounded_by_events(session_deltas: Seq<nat>)
        requires
            session_deltas.len() <= KERNEL_MAX_EVENTS,
            forall|i: int| 0 <= i < session_deltas.len() ==> (#[trigger] session_deltas[i]) <= 1nat,
        ensures
            spec_step_sum(session_deltas) <= session_deltas.len(),
            spec_step_sum(session_deltas) <= KERNEL_MAX_EVENTS,
    {
        lemma_unit_step_sum_bounded(session_deltas);
    }

    // =========================================================================
    // Per-doubt retry evidence model (BUG-052 / BUG-057)
    // =========================================================================

    /// What one accepted event means for the doubt episode of a `Job`.
    pub(crate) ghost enum DoubtStep {
        /// The `Job` enters `InDoubt`.
        Enter(EventId),
        /// Retry evidence for the `Job` is recorded.
        Record(EventId),
        /// The `Job` enters any other phase.
        Leave,
    }

    /// Specification of the current doubt episode after one more step.
    ///
    /// A doubt holds its `Fact::JobInDoubt` `EventId` and the evidence `EventId`s
    /// recorded in that doubt, oldest first.
    pub(crate) open spec fn spec_doubt_step(
        doubt: Option<(EventId, Seq<EventId>)>,
        step: DoubtStep,
    ) -> Option<(EventId, Seq<EventId>)> {
        match (step, doubt) {
            (DoubtStep::Enter(event), _) => Some((event, Seq::empty())),
            (DoubtStep::Record(id), Some((event, evidence))) => Some((event, evidence.push(id))),
            (DoubtStep::Record(_), None) | (DoubtStep::Leave, _) => None,
        }
    }

    /// Specification of the current doubt episode after a whole history of a `Job`.
    pub(crate) open spec fn spec_doubt_after(
        steps: Seq<DoubtStep>,
    ) -> Option<(EventId, Seq<EventId>)>
        decreases steps.len(),
    {
        if steps.len() == 0 {
            None
        } else {
            spec_doubt_step(spec_doubt_after(steps.drop_last()), steps.last())
        }
    }

    /// Specification predicate: `steps[start]` began a doubt that has not ended since.
    pub(crate) open spec fn spec_doubt_began_at(
        steps: Seq<DoubtStep>,
        start: int,
        event: EventId,
    ) -> bool {
        0 <= start < steps.len()
            && steps[start] == DoubtStep::Enter(event)
            && forall|later: int|
                start < later < steps.len() ==> (#[trigger] steps[later]) is Record
    }

    /// Prove that after any history, every evidence record held by a `Job` was recorded
    /// after the `Fact::JobInDoubt` event that began its current doubt episode, and the
    /// `Job` has remained `InDoubt` ever since.
    pub(crate) proof fn lemma_evidence_is_newer_than_its_doubt(
        steps: Seq<DoubtStep>,
        event: EventId,
        evidence: Seq<EventId>,
    ) -> (start: int)
        requires
            spec_doubt_after(steps) == Some((event, evidence)),
        ensures
            spec_doubt_began_at(steps, start, event),
            evidence.len() == steps.len() - start - 1,
            forall|i: int|
                0 <= i < evidence.len() ==> steps[start + 1 + i]
                    == DoubtStep::Record(#[trigger] evidence[i]),
        decreases steps.len(),
    {
        if steps.last() is Enter {
            steps.len() - 1
        } else {
            let before = steps.drop_last();
            let id = steps.last()->Record_0;
            let earlier = evidence.drop_last();
            assert(spec_doubt_after(before) is Some);
            if let Some((_, kept)) = spec_doubt_after(before) {
                assert(earlier =~= kept);
            }
            assert(evidence == earlier.push(id));
            let start = lemma_evidence_is_newer_than_its_doubt(before, event, earlier);
            assert forall|later: int| start < later < steps.len() implies (#[trigger] steps[later]) is Record by {
                if later < before.len() {
                    assert(before[later] is Record);
                }
            }
            assert forall|i: int| 0 <= i < evidence.len() implies steps[start + 1 + i]
                == DoubtStep::Record(#[trigger] evidence[i]) by {
                if i < earlier.len() {
                    assert(before[start + 1 + i] == DoubtStep::Record(earlier[i]));
                }
            }
            start
        }
    }

    /// Specification of how many records count against the cap of one doubt episode.
    pub(crate) open spec fn spec_evidence_count(
        doubt: Option<(EventId, Seq<EventId>)>,
    ) -> int {
        match doubt {
            Some((_, evidence)) => if evidence.len() < 16 { evidence.len() as int } else { 16 },
            None => 0,
        }
    }

    /// Prove that the per-doubt cap never leaves a doubt without evidence: a fresh doubt
    /// starts at count zero, and any doubt at the cap already holds evidence.
    pub(crate) proof fn lemma_a_doubt_has_room_or_evidence(
        doubt: Option<(EventId, Seq<EventId>)>,
        event: EventId,
    )
        ensures
            spec_evidence_count(spec_doubt_step(doubt, DoubtStep::Enter(event))) == 0,
            spec_evidence_count(doubt) >= 16 ==> (doubt matches Some((_, evidence))
                && evidence.len() > 0),
    {
    }

    /// Active doubt episode of one `Job` together with the retry evidence recorded in it.
    ///
    /// Entering any non-`InDoubt` lifecycle state clears the current doubt, and entering
    /// `JobLifecycle::InDoubt` starts a fresh empty evidence list bound to `in_doubt_event`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct JobDoubt {
        current: Option<(EventId, Vec<EventId>)>,
    }

    impl JobDoubt {
        /// Spec projection of the active doubt event and its current evidence sequence.
        pub(crate) closed spec fn spec_current(&self) -> Option<(EventId, Seq<EventId>)> {
            match &self.current {
                Some((event, evidence)) => Some((*event, evidence@)),
                None => None,
            }
        }

        /// Fresh non-doubt state for a newly materialized `Job`.
        #[must_use]
        pub(crate) const fn none() -> (out: Self)
            ensures
                out.spec_current() == spec_doubt_after(Seq::empty()),
        {
            Self { current: None }
        }

        /// Update the doubt episode to match a newly entered [`JobLifecycle`].
        pub(crate) fn enter_lifecycle(&mut self, lifecycle: JobLifecycle)
            ensures
                final(self).spec_current() == spec_doubt_step(
                    old(self).spec_current(),
                    match lifecycle {
                        JobLifecycle::InDoubt { in_doubt_event, .. } => {
                            DoubtStep::Enter(in_doubt_event)
                        }
                        _ => DoubtStep::Leave,
                    },
                ),
        {
            self.current = match lifecycle {
                JobLifecycle::InDoubt { in_doubt_event, .. } => {
                    let evidence = Vec::new();
                    proof {
                        assert(evidence@ =~= Seq::<EventId>::empty());
                    }
                    Some((in_doubt_event, evidence))
                }
                _ => None,
            };
        }

        /// Record one retry-evidence `EventId` in the active doubt episode.
        pub(crate) fn record_evidence(&mut self, id: EventId)
            requires
                old(self).spec_current() is Some,
            ensures
                final(self).spec_current()
                    == spec_doubt_step(old(self).spec_current(), DoubtStep::Record(id)),
        {
            let mut owned = Self::none();
            core::mem::swap(self, &mut owned);
            #[expect(
                clippy::unwrap_used,
                reason = "Verus proves old(self).spec_current() is Some so owned.current is Some"
            )]
            let (in_doubt_event, mut evidence) = owned.current.unwrap();
            evidence.push(id);
            *self = Self { current: Some((in_doubt_event, evidence)) };
        }

        /// Return the evidence `EventId`s recorded in the current doubt episode, oldest first.
        #[must_use]
        pub(crate) fn evidence(&self) -> (out: &[EventId])
            ensures
                out@ == (match self.spec_current() {
                    Some((_, evidence)) => evidence,
                    None => Seq::empty(),
                }),
        {
            match &self.current {
                Some((_, evidence)) => evidence.as_slice(),
                None => &[],
            }
        }

        /// Count the evidence of the current doubt episode, saturating at [`RetryEvidenceCount::MAX`].
        #[must_use]
        pub(crate) fn evidence_count(&self) -> (out: RetryEvidenceCount)
            ensures
                out@ == spec_evidence_count(self.spec_current()),
        {
            let mut count = RetryEvidenceCount::const_new::<0>();
            let evidence = self.evidence();
            let mut idx: usize = 0;
            while idx < evidence.len()
                invariant
                    idx <= evidence@.len(),
                    evidence@ == (match self.spec_current() {
                        Some((_, current)) => current,
                        None => Seq::empty(),
                    }),
                    count@ == if idx < 16 { idx as int } else { 16 },
                decreases evidence@.len() - idx,
            {
                let Some(next) = count.increment() else {
                    return count;
                };
                count = next;
                idx += 1;
            }
            count
        }

        /// Return `true` when `id` recorded evidence in the current doubt episode.
        #[must_use]
        pub(crate) fn has_evidence(&self, id: EventId) -> (out: bool)
            ensures
                out <==> (self.spec_current() matches Some((_, evidence)) && exists|i: int|
                    0 <= i < evidence.len() && spec_event_ids_match(#[trigger] evidence[i], id)),
        {
            let evidence = self.evidence();
            let mut idx: usize = 0;
            while idx < evidence.len()
                invariant
                    idx <= evidence@.len(),
                    evidence@ == (match self.spec_current() {
                        Some((_, current)) => current,
                        None => Seq::empty(),
                    }),
                    forall|i: int|
                        0 <= i < idx ==> !spec_event_ids_match(#[trigger] evidence@[i], id),
                decreases evidence@.len() - idx,
            {
                if event_ids_match(evidence[idx], id) {
                    proof {
                        assert(spec_event_ids_match(evidence@[idx as int], id));
                    }
                    return true;
                }
                idx += 1;
            }
            false
        }
    }
}

impl<T> ContinuationArena<T> {
    /// Total mutable lookup of the continuation value witnessed by `slot`.
    #[inline]
    pub(crate) fn get_mut(&mut self, slot: ContinuationSlot) -> &mut T {
        &mut self.entries[slot.index].2
    }

    /// Iterate over all `(RevisionId, &T)` pairs in ascending `RevisionId` insertion order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (RevisionId, &T)> {
        self.entries.iter().map(|(revision, _, value)| (*revision, value))
    }

    /// Iterate over all stored continuation values in ascending `RevisionId` insertion order.
    pub(crate) fn values(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|(_, _, value)| value)
    }

    /// External query lookup by untrusted [`RevisionId`].
    #[must_use]
    pub(crate) fn get_by_revision(&self, revision: RevisionId) -> Option<&T> {
        self.entries.iter().find_map(|(rev, _, value)| (*rev == revision).then_some(value))
    }
}
