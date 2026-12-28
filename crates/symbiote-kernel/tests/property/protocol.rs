use proptest::prelude::*;
use symbiote_context::ContextId;
use symbiote_event_log::{CausalDepth, CausalRecord, EventId};
use symbiote_petri::TransitionId;

use symbiote_kernel::{
    CapabilityId, Command, EpochMillis, Fact, INITIAL_REVISION_ID, JobId, JobLifecycle, JobPhase,
    JobRecord, KernelError, ROOT_SCOPE_ID, SessionId,
};

mod fact {
    use super::*;

    mod causes {
        use super::*;

        proptest! {
            #[test]
            fn fact_causes_returns_exact_declared_slice(seq in 1u64..=10_000, job_raw in 1u64..=10_000) {
                if let (Ok(eid), Some(job)) = (EventId::try_new(1, seq), JobId::try_from_u64(job_raw)) {
                    let fact = Fact::JobSubmitted {
                        job,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                        causes: vec![eid],
                    };
                    prop_assert_eq!(fact.causes(), &[eid]);
                    let cmd = Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None };
                    prop_assert_eq!(cmd, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None });
                }
            }
        }
    }
}

mod kernel_error {
    use super::*;

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            proptest! {
                #[test]
                fn composite_entry_context_mismatch_formats_some_and_none_expected(
                    raw_ctx in 1u64..=10_000,
                    raw_supplied in 1u64..=10_000,
                ) {
                    let Some(ctx) = ContextId::try_from_u64(raw_ctx) else {
                        return Err(proptest::test_runner::TestCaseError::fail("valid context id"));
                    };
                    let Some(supplied) = ContextId::try_from_u64(raw_supplied) else {
                        return Err(proptest::test_runner::TestCaseError::fail("valid supplied context id"));
                    };
                    let some_err = KernelError::CompositeEntryContextMismatch {
                        expected: Some(ctx),
                        supplied,
                    };
                    prop_assert_eq!(
                        some_err.to_string(),
                        format!("composite entry context {raw_supplied} does not match expected context {raw_ctx}")
                    );
                    let none_err = KernelError::CompositeEntryContextMismatch {
                        expected: None,
                        supplied,
                    };
                    prop_assert_eq!(
                        none_err.to_string(),
                        format!(
                            "composite entry context {raw_supplied} does not match derived dependency context"
                        )
                    );
                }
            }
        }
    }
}

mod job_record {
    use super::*;

    mod phase {
        use super::*;

        proptest! {
            #[test]
            fn job_record_accessors_match_projected_lifecycle_across_all_phases(
                phase_idx in 0usize..9,
                cancel_requested in any::<bool>(),
                deadline_ms in prop::option::of(0u64..=100_000),
            ) {
                if let (Ok(in_doubt_ev), Ok(cancel_ev), Ok(ack_ev), Ok(depth)) = (
                    EventId::try_new(1, 2),
                    EventId::try_new(1, 3),
                    EventId::try_new(1, 4),
                    CausalDepth::try_new(1),
                ) {
                    let cancel_opt = cancel_requested.then_some(cancel_ev);
                    let deadline = deadline_ms.map(EpochMillis::from_millis);
                    let lifecycle = match JobPhase::members()[phase_idx] {
                        JobPhase::Created => JobLifecycle::Created,
                        JobPhase::Submitted => JobLifecycle::Submitted { cancel_request: cancel_opt },
                        JobPhase::Running => JobLifecycle::Running { cancel_request: cancel_opt },
                        JobPhase::InDoubt => {
                            JobLifecycle::InDoubt { in_doubt_event: in_doubt_ev, cancel_request: cancel_opt }
                        }
                        JobPhase::CancelObserved => JobLifecycle::CancelObserved {
                            cancel_event: cancel_ev,
                            ack_event: ack_ev,
                            bounding_deadline: deadline,
                        },
                        JobPhase::Succeeded => JobLifecycle::Succeeded { cancel_request: cancel_opt },
                        JobPhase::Failed => JobLifecycle::Failed { cancel_request: cancel_opt },
                        JobPhase::Cancelled => JobLifecycle::Cancelled { cancel_request: cancel_opt },
                        JobPhase::Retried => JobLifecycle::Retried,
                    };
                    let record = JobRecord {
                        job_id: JobId::const_new::<1>(),
                        session_id: SessionId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        transition: TransitionId::const_new::<1>(),
                        capability: CapabilityId::const_new::<1>(),
                        lifecycle,
                        input_tokens: Vec::new(),
                        causal_depth: depth,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    };
                    prop_assert_eq!(record.phase(), lifecycle.phase());
                    prop_assert_eq!(record.is_cancel_requested(), lifecycle.is_cancel_requested());
                    prop_assert_eq!(record.cancel_requested_event(), lifecycle.cancel_requested_event());
                    prop_assert_eq!(record.in_doubt_event(), lifecycle.in_doubt_event());
                    prop_assert_eq!(record.cancel_observed_deadline(), lifecycle.cancel_observed_deadline());
                }
            }
        }
    }
}
