//! Port 3 (`PatternCatalog` expansion bridge) and Port 4 (`WorkerPort`) contracts.

use core::fmt;

use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::EffectiveInput;
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, EpochMillis, FailureKind, JobId, RetrySafetyEvidence, ScopeInstanceId,
};
use symbiote_petri::{GuardTag, TransitionId, WorkflowNet};

use crate::domain::{SessionBinding, WorkerJobOwnership, WorkerRetentionState, WorkerSessionError};

/// Worker-proposed dynamic `Splice` expansion resolved either inline or via [`PatternCatalog`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum ExpansionProposal {
    /// Already-validated child [`WorkflowNet`] carried inline.
    Inline(WorkflowNet<CapabilityId, GuardTag>),
    /// Named [`symbiote_atlas::Pattern`] reference resolved through [`PatternCatalog`].
    PatternRef {
        /// Catalog [`PatternId`].
        id: PatternId,
        /// Exact [`PatternVersion`], or `None` to resolve the latest registered version.
        version: Option<PatternVersion>,
    },
}

impl ExpansionProposal {
    /// Resolve this expansion proposal into a validated [`WorkflowNet`] via `catalog`.
    ///
    /// Inline proposals return a clone of their embedded workflow directly.
    /// `PatternRef` proposals query [`PatternCatalog::get`] when `version` is `Some`
    /// or [`PatternCatalog::latest`] when `version` is `None`.
    #[must_use]
    pub fn resolve<P: PatternCatalog<CapabilityId, GuardTag>>(
        &self,
        catalog: &P,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        match self {
            Self::Inline(workflow) => Some(workflow.clone()),
            Self::PatternRef { id, version: Some(version) } => {
                catalog.get(id, *version).map(|pattern| pattern.workflow().clone())
            }
            Self::PatternRef { id, version: None } => {
                catalog.latest(id).map(|pattern| pattern.workflow().clone())
            }
        }
    }
}

/// Typed error returned when [`WorkerPort::dispatch`] cannot accept a [`DispatchedJob`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerError {
    /// Worker rejected the dispatched `Job` with a diagnostic explanation.
    DispatchRejected(String),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DispatchRejected(reason) => write!(f, "worker dispatch rejected: {reason}"),
        }
    }
}

impl core::error::Error for WorkerError {}

/// Submitted atomic `Job` payload delivered from `Coordinator` to [`WorkerPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct DispatchedJob<Item> {
    /// Materialized `JobId`.
    pub job_id: JobId,
    /// Owning `ScopeInstanceId`.
    pub scope: ScopeInstanceId,
    /// Target atomic `TransitionId`.
    pub transition: TransitionId,
    /// Content-addressed [`EffectiveInput`] derived strictly from `Dependency` input tokens.
    pub input: EffectiveInput<CapabilityId, Item>,
}

/// Non-blocking lifecycle report polled from [`WorkerPort::poll_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum WorkerReport<Item> {
    /// Worker confirmed the submitted `Job` began executing (`MarkRunning`).
    Started {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker or transport marked a `Submitted` or `Running` `Job` as `InDoubt` (`MarkInDoubt`).
    InDoubt {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker reconciled an `InDoubt` `Job` back into `Running` (`ReconcileRunning`).
    Reconciled {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker or policy supplied typed [`RetrySafetyEvidence`] for an `InDoubt` `Job`.
    RetryEvidence {
        /// Target `JobId`.
        job: JobId,
        /// Typed retry-authorization attestation.
        evidence: RetrySafetyEvidence,
    },
    /// Worker observed an active cooperative cancellation signal (`AcknowledgeCancel`).
    CancelAcknowledged {
        /// Target `JobId`.
        job: JobId,
    },
    /// Worker observed an active cooperative cancellation signal correlated with the
    /// persisted `Fact::CancelRequested` `EventId` (`AcknowledgeCancel`).
    CancelAcknowledgedWithToken {
        /// Target `JobId`.
        job: JobId,
        /// `EventId` of the `Fact::CancelRequested` signal received via
        /// [`WorkerPort::send_cancel_with_token`].
        cancel_event: EventId,
    },
    /// Worker finished the `Job` successfully with outcome tag, context delta, and optional expansion.
    Succeeded {
        /// Target `JobId`.
        job: JobId,
        /// Output outcome `GuardTag`.
        outcome: GuardTag,
        /// Context items appended to the `Job`'s derived `Dependency` `Context`.
        context_delta: Vec<Item>,
        /// Optional child `WorkflowNet` expansion awaiting `AdmitSplice`.
        expansion: Option<ExpansionProposal>,
    },
    /// Worker terminated the `Job` without emitting data tokens (`ReportFailure`).
    Failed {
        /// Target `JobId`.
        job: JobId,
        /// Non-success failure classification.
        reason: FailureKind,
    },
    /// Resurfaced late notification from a terminal predecessor `Job` (`RecordLateNotification`).
    LateNotification {
        /// Terminal predecessor `JobId`.
        job: JobId,
        /// Diagnostic detail recorded without mutating any `Marking`.
        detail: String,
    },
}

impl<Item> WorkerReport<Item> {
    /// Return the target [`JobId`] carried by this [`WorkerReport`].
    #[inline]
    #[must_use]
    pub const fn job_id(&self) -> JobId {
        match self {
            Self::Started { job }
            | Self::InDoubt { job }
            | Self::Reconciled { job }
            | Self::RetryEvidence { job, .. }
            | Self::CancelAcknowledged { job }
            | Self::CancelAcknowledgedWithToken { job, .. }
            | Self::Succeeded { job, .. }
            | Self::Failed { job, .. }
            | Self::LateNotification { job, .. } => *job,
        }
    }
}

/// Non-blocking injectable execution boundary for atomic `Job`s.
///
/// Supports Deterministic Simulation Testing worlds, CLI adapters, and model
/// runners without coupling `symbiote-runtime` to any async runtime or network stack.
pub trait WorkerPort<Item> {
    /// Dispatch a submitted `Job` to the worker implementation.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if the worker refuses the dispatch.
    fn dispatch(&mut self, job: DispatchedJob<Item>) -> Result<(), WorkerError>;

    /// Deliver a cooperative cancellation signal to a previously submitted `Job`.
    fn send_cancel(&mut self, job: JobId);

    /// Deliver a cooperative cancellation signal tagged with the persisted
    /// `Fact::CancelRequested` `EventId` so correlated workers can echo the exact
    /// token in [`WorkerReport::CancelAcknowledgedWithToken`].
    ///
    /// Defaults to forwarding to [`Self::send_cancel`].
    fn send_cancel_with_token(&mut self, job: JobId, _cancel_event: EventId) {
        self.send_cancel(job);
    }

    /// Return `true` when this worker enforces correlated cancellation tokens and
    /// uncorrelated [`WorkerReport::CancelAcknowledged`] reports must be refused.
    ///
    /// Defaults to `false` for legacy workers that emit [`WorkerReport::CancelAcknowledged`].
    #[must_use]
    fn requires_cancel_token(&self) -> bool {
        false
    }

    /// Poll the next buffered [`WorkerReport`], if any is ready.
    #[must_use]
    fn poll_report(&mut self) -> Option<WorkerReport<Item>>;

    /// Poll the next buffered [`WorkerReport`] without discarding it until
    /// [`Self::acknowledge_report`] confirms durable persistence or permanent refusal.
    ///
    /// Defaults to [`Self::poll_report`] for lightweight mocks that do not retain
    /// unacknowledged reports across coordinator restarts.
    #[must_use]
    fn poll_durable_report(&mut self) -> Option<WorkerReport<Item>> {
        self.poll_report()
    }

    /// Acknowledge that the currently delivered [`WorkerReport`] for `job` was
    /// durably persisted or permanently refused, allowing the worker to retire it.
    ///
    /// Unknown or already-acknowledged `JobId`s must be treated as a safe no-op.
    fn acknowledge_report(&mut self, _job: JobId) {}

    /// Return any already-delivered unacknowledged [`WorkerReport`] retained by
    /// this worker without executing queued work or mutating internal state.
    ///
    /// Retaining durable workers return their buffered unacknowledged report so
    /// `Coordinator::recover` and direct coordinator commands preserve report
    /// ordering ahead of lifecycle mutations.
    #[must_use]
    fn unacknowledged_report(&self) -> Option<WorkerReport<Item>> {
        None
    }

    /// Report whether this worker currently holds in-flight execution state or an
    /// unacknowledged report for `job`.
    ///
    /// Defaults to [`WorkerJobOwnership::Unknown`] for stateless or non-retaining workers.
    #[must_use]
    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    /// Return the durable wall-clock deadline that will apply to a newly
    /// submitted `Job`, or `None` when this worker enforces no bounded deadline.
    #[must_use]
    fn next_job_deadline(&self) -> Option<EpochMillis> {
        None
    }

    /// Return this worker's current wall-clock timestamp for evaluating
    /// recorded durable `Job` deadlines during crash recovery, or `None` when
    /// this worker has no wall-clock source.
    #[must_use]
    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        None
    }

    /// Return the durable [`SessionBinding`] currently bound to this worker port, if any.
    ///
    /// Retaining or stateful workers must track their binding with
    /// [`crate::WorkerSessionSlot`] so `Coordinator` rejects cross-`Session` reuse
    /// before polling, cancelling, or acknowledging retained work.
    #[must_use]
    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }

    /// Classify whether this worker currently holds any dispatched, queued,
    /// in-flight, or unacknowledged work.
    ///
    /// Retaining workers override this alongside [`Self::bind_session`] so
    /// `Coordinator` rejects a dirty unbound worker before mutating
    /// `EventLogStore` or binding a fresh `Session`.
    #[must_use]
    fn retention_state(&self) -> WorkerRetentionState {
        if self.unacknowledged_report().is_some() {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    /// Bind this worker port to `binding` on first clean attachment, or verify
    /// that it already matches `binding`.
    ///
    /// Retaining or stateful workers must delegate to
    /// [`crate::WorkerSessionSlot::bind_or_verify_with_state`] so the first clean
    /// `Session` binds once, dirty unbound workers fail closed with
    /// [`WorkerSessionError::DirtyUnbound`], and any mismatched `Session` fails
    /// closed with [`WorkerSessionError::AlreadyBound`].
    ///
    /// # Errors
    ///
    /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained
    /// work, or [`WorkerSessionError::AlreadyBound`] when already bound to a
    /// different [`SessionBinding`].
    fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use symbiote_atlas::{
        InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
    };
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{
        CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId,
    };
    use symbiote_petri::{GuardTag, TransitionId};

    use super::{DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport};
    use crate::domain::{SessionBinding, WorkerJobOwnership, WorkerRetentionState};

    mod expansion_proposal {
        use super::*;

        mod resolve {
            use super::*;

            #[test]
            fn resolves_inline_exact_version_and_latest_from_catalog() {
                let mut catalog = InMemoryPatternCatalog::new();
                let wf_v1 = sequence(vec![CapabilityId::const_new::<1>()]).ok();
                let wf_v2 =
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                        .ok();
                let id = PatternId::try_new("core/expand".to_owned()).ok();
                let missing_id = PatternId::try_new("core/missing".to_owned()).ok();

                let checked =
                    wf_v1.zip(wf_v2).zip(id.zip(missing_id)).map(|((w1, w2), (pid, missing))| {
                        let p1 =
                            Pattern::new(pid.clone(), PatternVersion::const_new::<1>(), w1.clone());
                        let p2 =
                            Pattern::new(pid.clone(), PatternVersion::const_new::<2>(), w2.clone());
                        assert_eq!(catalog.register(p1), Ok(()));
                        assert_eq!(catalog.register(p2), Ok(()));

                        let inline = ExpansionProposal::Inline(w1.clone());
                        assert_eq!(inline.resolve(&catalog), Some(w1.clone()));

                        let exact = ExpansionProposal::PatternRef {
                            id: pid.clone(),
                            version: Some(PatternVersion::const_new::<1>()),
                        };
                        assert_eq!(exact.resolve(&catalog), Some(w1));

                        let latest =
                            ExpansionProposal::PatternRef { id: pid.clone(), version: None };
                        assert_eq!(latest.resolve(&catalog), Some(w2));

                        let absent_ver = ExpansionProposal::PatternRef {
                            id: pid,
                            version: Some(PatternVersion::const_new::<9>()),
                        };
                        assert_eq!(absent_ver.resolve(&catalog), None);

                        let absent_id =
                            ExpansionProposal::PatternRef { id: missing, version: None };
                        assert_eq!(absent_id.resolve(&catalog), None);
                    });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod worker_error {
        use super::*;

        #[test]
        fn displays_dispatch_rejection_reason() {
            let err = WorkerError::DispatchRejected("queue full".to_owned());
            assert!(err.to_string().contains("queue full"));
        }
    }

    mod worker_report {
        use super::*;

        mod job_id {
            use symbiote_event_log::EventId;

            use super::*;

            #[test]
            fn returns_target_job_id_for_every_variant() {
                let checked = EventId::try_new(1, 9).ok().map(|cancel_event| {
                    let job = JobId::const_new::<42>();
                    let reports = [
                        WorkerReport::<u8>::Started { job },
                        WorkerReport::InDoubt { job },
                        WorkerReport::Reconciled { job },
                        WorkerReport::RetryEvidence {
                            job,
                            evidence: RetrySafetyEvidence::typed_semantics(
                                RetryWitnessId::const_new::<7>(),
                            ),
                        },
                        WorkerReport::CancelAcknowledged { job },
                        WorkerReport::CancelAcknowledgedWithToken { job, cancel_event },
                        WorkerReport::Succeeded {
                            job,
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec![1],
                            expansion: None,
                        },
                        WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                        WorkerReport::LateNotification { job, detail: "late".to_owned() },
                    ];
                    for report in &reports {
                        assert_eq!(report.job_id(), job);
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod worker_messages {
        use super::*;

        #[test]
        fn constructs_dispatched_job_and_all_report_variants() {
            let job = JobId::const_new::<1>();
            let dispatched = DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::<u8>::empty()),
            };
            assert_eq!(dispatched.job_id, job);

            let reports = [
                WorkerReport::<u8>::Started { job },
                WorkerReport::InDoubt { job },
                WorkerReport::Reconciled { job },
                WorkerReport::RetryEvidence {
                    job,
                    evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
                },
                WorkerReport::CancelAcknowledged { job },
                WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![42],
                    expansion: None,
                },
                WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                WorkerReport::LateNotification { job, detail: "late".to_owned() },
            ];
            assert_eq!(reports.len(), 8);
        }

        #[cfg(feature = "serde")]
        #[test]
        fn wire_messages_deny_unknown_fields() {
            assert!(
                serde_json::from_str::<ExpansionProposal>(
                    r#"{"PatternRef":{"id":"core/expand","versoin":1}}"#
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<DispatchedJob<u8>>(
                    r#"{"job_id":1,"scope":1,"transition":1,"input":{"capability":1,"context":[]},"extra":true}"#
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<WorkerReport<u8>>(
                    r#"{"Succeeded":{"job":1,"outcome":1,"context_delta":[],"expansoin":null}}"#
                )
                .is_err()
            );
        }
    }

    mod worker_port {
        use std::collections::VecDeque;

        use super::*;

        #[derive(Default)]
        struct MinimalWorker {
            reports: VecDeque<WorkerReport<u8>>,
        }

        impl WorkerPort<u8> for MinimalWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                self.reports.pop_front()
            }
        }

        #[test]
        fn default_methods_delegate_poll_report_and_report_unknown_ownership() {
            let job = JobId::const_new::<5>();
            let mut worker = MinimalWorker::default();
            worker.reports.push_back(WorkerReport::Started { job });

            assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(worker.unacknowledged_report(), None);
            assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
            assert_eq!(worker.session_binding(), None);
            let binding = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<1>(),
                crate::domain::SessionOriginDigest::from_bytes(b"default-worker"),
            );
            assert_eq!(worker.bind_session(binding), Ok(()));
            assert_eq!(worker.session_binding(), None);
            assert_eq!(worker.poll_durable_report(), Some(WorkerReport::Started { job }));
            worker.acknowledge_report(job);
            assert_eq!(worker.poll_durable_report(), None);
            assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_atlas::{
        InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
    };
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId};
    use symbiote_petri::GuardTag;

    use super::{DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport};
    use crate::domain::{SessionBinding, WorkerJobOwnership, WorkerRetentionState};

    mod expansion_proposal {
        use super::*;

        mod resolve {
            use super::*;

            proptest! {
                #[test]
                fn latest_matches_highest_registered_version(
                    versions in prop::collection::btree_set(1u16..=64, 1..=8)
                ) {
                    let mut catalog = InMemoryPatternCatalog::new();
                    let id = PatternId::try_new("prop/expand".to_owned());
                    if let Ok(pid) = id {
                        let mut expected_max = None;
                        for raw_ver in versions {
                            if let (Ok(ver), Ok(cap)) = (
                                PatternVersion::try_new(raw_ver),
                                CapabilityId::try_new(raw_ver),
                            ) && let Ok(wf) = sequence(vec![cap])
                            {
                                prop_assert!(
                                    catalog
                                        .register(Pattern::new(pid.clone(), ver, wf.clone()))
                                        .is_ok()
                                );
                                expected_max = Some(wf);
                            }
                        }
                        let proposal = ExpansionProposal::PatternRef { id: pid, version: None };
                        prop_assert_eq!(proposal.resolve(&catalog), expected_max);
                    }
                }
            }
        }
    }

    mod worker_report {
        use super::*;

        mod job_id {
            use symbiote_event_log::EventId;

            use super::*;

            proptest! {
                #[test]
                fn matches_embedded_job_id_across_all_variants(
                    raw_job in 1u64..=10_000,
                    variant in 0u8..9,
                ) {
                    if let (Ok(job), Ok(cancel_event)) =
                        (JobId::try_new(raw_job), EventId::try_new(1, raw_job))
                    {
                        let report = match variant {
                            0 => WorkerReport::<u8>::Started { job },
                            1 => WorkerReport::InDoubt { job },
                            2 => WorkerReport::Reconciled { job },
                            3 => WorkerReport::RetryEvidence {
                                job,
                                evidence: RetrySafetyEvidence::typed_semantics(
                                    RetryWitnessId::const_new::<1>(),
                                ),
                            },
                            4 => WorkerReport::CancelAcknowledged { job },
                            5 => WorkerReport::CancelAcknowledgedWithToken { job, cancel_event },
                            6 => WorkerReport::Succeeded {
                                job,
                                outcome: GuardTag::const_new::<1>(),
                                context_delta: Vec::new(),
                                expansion: None,
                            },
                            7 => WorkerReport::Failed {
                                job,
                                reason: FailureKind::CapabilityError,
                            },
                            _ => WorkerReport::LateNotification {
                                job,
                                detail: "late".to_owned(),
                            },
                        };
                        prop_assert_eq!(report.job_id(), job);
                    }
                }
            }
        }
    }

    mod worker_port {
        use std::collections::VecDeque;

        use super::*;

        #[derive(Default)]
        struct PropMinimalWorker {
            reports: VecDeque<WorkerReport<u8>>,
        }

        impl WorkerPort<u8> for PropMinimalWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId) {}

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                self.reports.pop_front()
            }
        }

        proptest! {
            #[test]
            fn defaults_drain_reports_and_report_unknown_ownership(
                raw_jobs in prop::collection::vec(1u64..=10_000, 0..=8)
            ) {
                let mut worker = PropMinimalWorker::default();
                let binding = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    crate::domain::SessionOriginDigest::from_bytes(b"prop-worker"),
                );
                prop_assert_eq!(worker.session_binding(), None);
                prop_assert_eq!(worker.unacknowledged_report(), None);
                prop_assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
                prop_assert_eq!(worker.bind_session(binding), Ok(()));
                prop_assert_eq!(worker.session_binding(), None);
                prop_assert_eq!(worker.unacknowledged_report(), None);
                prop_assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
                let mut expected = Vec::new();
                for raw in raw_jobs {
                    if let Ok(job) = JobId::try_new(raw) {
                        prop_assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
                        let report = WorkerReport::Started { job };
                        worker.reports.push_back(report.clone());
                        expected.push(report);
                    }
                }
                for report in expected {
                    let polled = worker.poll_durable_report();
                    prop_assert_eq!(polled.as_ref(), Some(&report));
                    worker.acknowledge_report(report.job_id());
                    prop_assert_eq!(
                        worker.job_ownership(report.job_id()),
                        WorkerJobOwnership::Unknown
                    );
                }
                prop_assert_eq!(worker.poll_durable_report(), None);
            }
        }
    }
}
