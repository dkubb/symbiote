use proptest::prelude::*;
use symbiote_atlas::{composite_step, sequence};
use symbiote_context::ContextId;
use symbiote_event_log::{EventId, LocalSeq, ProducerId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, RetrySafetyEvidence,
    RetryWitnessId, RevisionId, ScopeInstanceId, SessionId,
};
use symbiote_petri::{GuardTag, TransitionId};

use super::{DeterministicEnv, EnvError, RuntimeEnv};

mod deterministic_env {
    use super::*;

    proptest! {
        #[test]
        fn generates_strictly_increasing_ids_per_producer(
            producers in prop::collection::vec(1u16..=8, 1..=32)
        ) {
            let mut env = DeterministicEnv::default();
            let mut last_seq = std::collections::BTreeMap::<ProducerId, u64>::new();
            let mut last_ts = env.diagnostic_timestamp();
            for raw_prod in producers {
                if let Some(prod) = ProducerId::try_from_u16(raw_prod) {
                    let id = env.next_event_id(prod);
                    prop_assert!(id.is_ok());
                    if let Ok(eid) = id {
                        let prev = last_seq.get(&prod).copied().unwrap_or(0);
                        prop_assert_eq!(*eid.seq(), prev + 1);
                        let _ = last_seq.insert(prod, *eid.seq());
                    }
                    let ts = env.diagnostic_timestamp();
                    prop_assert!(ts > last_ts);
                    last_ts = ts;
                }
            }
        }

        #[test]
        fn exhaustion_and_advance_past_state_enforce_monotonic_bounds(
            base_seq in 1u64..=100,
            job_raw in 2u64..=100,
            scope_raw in 2u64..=100,
            rev_raw in 2u64..=100,
        ) {
            // Exhaustion for EventId, JobId, ScopeInstanceId, and RevisionId.
            let max_i64 = i64::MAX as u64;
            if let (Some(max_job), Some(max_scope), Some(max_rev), Some(max_seq)) = (
                JobId::try_from_u64(max_i64),
                ScopeInstanceId::try_from_u64(max_i64),
                RevisionId::try_from_u64(max_i64),
                LocalSeq::try_from_u64(max_i64),
            ) {
                let prod = ProducerId::const_new::<1>();
                let mut max_env = DeterministicEnv::with_initial_ids(max_job, max_scope, max_rev);
                max_env.set_producer_next_seq(prod, max_seq);
                prop_assert!(max_env.next_event_id(prod).is_ok());
                prop_assert_eq!(max_env.next_event_id(prod), Err(EnvError::EventSeqExhausted(prod)));
                prop_assert_eq!(max_env.next_job_id(), Ok(max_job));
                prop_assert_eq!(max_env.next_job_id(), Err(EnvError::JobIdExhausted));
                prop_assert_eq!(max_env.next_scope_id(), Ok(max_scope));
                prop_assert_eq!(max_env.next_scope_id(), Err(EnvError::ScopeIdExhausted));
                prop_assert_eq!(max_env.next_revision_id(), Ok(max_rev));
                prop_assert_eq!(max_env.next_revision_id(), Err(EnvError::RevisionIdExhausted));

                // Advancing past an already-exhausted slot keeps it exhausted (None).
                let mut empty_st = ExecutionState::new();
                if let (Ok(wf), Ok(e1)) =
                    (sequence(vec![CapabilityId::const_new::<1>()]), EventId::try_new(1, 1))
                {
                    drop(empty_st.apply(Proposal::new(
                        e1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    )));
                    RuntimeEnv::advance_past_state(&mut max_env, &empty_st.view());
                    prop_assert_eq!(max_env.next_job_id(), Err(EnvError::JobIdExhausted));
                }
            }

            // Advance past composite entry, job retry, splice admission, and rejected EventId.
            if let (Ok(inner), Ok(exp), Some(j1), Some(j2), Some(c_scope), Some(rev)) = (
                sequence(vec![CapabilityId::const_new::<1>()]),
                sequence(vec![CapabilityId::const_new::<2>()]),
                JobId::try_from_u64(job_raw),
                JobId::try_from_u64(job_raw + 1),
                ScopeInstanceId::try_from_u64(scope_raw),
                RevisionId::try_from_u64(rev_raw),
            ) && let Ok(wf) = composite_step(inner)
            {
                let mut st = ExecutionState::new();
                let ctx = ContextId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let ev = |n: u64| EventId::try_new(1, base_seq + n).ok();
                if let (Some(e1), Some(e2), Some(e3), Some(e4), Some(e5), Some(e6), Some(e7), Some(e8), Some(e9), Some(e10), Some(e11), Some(e_rej)) =
                    (ev(1), ev(2), ev(3), ev(4), ev(5), ev(6), ev(7), ev(8), ev(9), ev(10), ev(11), ev(20))
                {
                    let cmds = [
                        (e1, Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        }),
                        (e2, Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: c_scope,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: ctx,
                        }),
                        (e3, Command::CreateJob {
                            scope: c_scope,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        }),
                        (e4, Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        }),
                        (e5, Command::MarkInDoubt { job: j1 }),
                        (e6, Command::RecordRetryEvidence {
                            job: j1,
                            evidence: RetrySafetyEvidence::typed_semantics(
                                RetryWitnessId::const_new::<1>(),
                            ),
                        }),
                        (e7, Command::RetryJob {
                            superseded: j1,
                            replacement: j2,
                            evidence_event: e6,
                        }),
                        (e8, Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        }),
                        (e9, Command::MarkRunning { job: j2 }),
                        (e10, Command::ReportSuccess {
                            job: j2,
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: Some(exp),
                        }),
                        (e11, Command::AdmitSplice {
                            scope: c_scope,
                            source_result_event: e10,
                            new_revision: rev,
                        }),
                    ];
                    for (eid, cmd) in cmds {
                        drop(st.apply(Proposal::new(eid, cmd)));
                    }
                    let _ = st.restore_rejected(e_rej);

                    let mut env = DeterministicEnv::new();
                    RuntimeEnv::advance_past_state(&mut env, &st.view());
                    prop_assert_eq!(env.next_job_id().map(JobId::as_u64), Ok(job_raw + 2));
                    prop_assert_eq!(env.next_scope_id().map(ScopeInstanceId::as_u64), Ok(scope_raw + 1));
                    prop_assert_eq!(env.next_revision_id().map(RevisionId::as_u64), Ok(rev_raw + 1));
                    prop_assert_eq!(
                        env.next_event_id(ProducerId::const_new::<1>()).map(|e| *e.seq()),
                        Ok(base_seq + 21)
                    );
                }
            }
        }
    }
}
