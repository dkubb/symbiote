//! Port 3 (`PatternCatalog` expansion bridge) and Port 4 (`WorkerPort`) contracts.

use core::fmt;

use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::EffectiveInput;
use symbiote_kernel::{CapabilityId, FailureKind, JobId, RetrySafetyEvidence, ScopeInstanceId};
use symbiote_petri::{GuardTag, TransitionId, WorkflowNet};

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
    /// Worker or transport marked the submitted `Job` as `InDoubt` (`MarkInDoubt`).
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

    /// Poll the next buffered [`WorkerReport`], if any is ready.
    #[must_use]
    fn poll_report(&mut self) -> Option<WorkerReport<Item>>;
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

    use super::{DispatchedJob, ExpansionProposal, WorkerError, WorkerReport};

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
            use super::*;

            #[test]
            fn returns_target_job_id_for_every_variant() {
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
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_atlas::{
        InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
    };
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId};
    use symbiote_petri::GuardTag;

    use super::{ExpansionProposal, WorkerReport};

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
            use super::*;

            proptest! {
                #[test]
                fn matches_embedded_job_id_across_all_variants(
                    raw_job in 1u64..=10_000,
                    variant in 0u8..8,
                ) {
                    if let Ok(job) = JobId::try_new(raw_job) {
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
                            5 => WorkerReport::Succeeded {
                                job,
                                outcome: GuardTag::const_new::<1>(),
                                context_delta: Vec::new(),
                                expansion: None,
                            },
                            6 => WorkerReport::Failed {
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
}
