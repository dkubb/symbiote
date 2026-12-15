use symbiote_atlas::{composite_step, sequence};
use symbiote_context::ContextId;
use symbiote_event_log::{EventId, LocalSeq, ProducerId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, RetrySafetyEvidence,
    RetryWitnessId, RevisionId, ScopeInstanceId, SessionId,
};
use symbiote_petri::{GuardTag, TransitionId};

use super::{DeterministicEnv, EnvError, RuntimeEnv};

const MAX_ID: u64 = 9_223_372_036_854_775_807;

mod env_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        assert!(
            EnvError::EventSeqExhausted(ProducerId::const_new::<3>()).to_string().contains('3')
        );
        assert_ne!(EnvError::JobIdExhausted.to_string(), "");
        assert_ne!(EnvError::ScopeIdExhausted.to_string(), "");
        assert_ne!(EnvError::RevisionIdExhausted.to_string(), "");
    }
}

fn rich_state_steps(
    wf: symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
    exp: symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
    evid_id: EventId,
    succ_id: EventId,
) -> Vec<(u16, u64, Command)> {
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let child_scope = ScopeInstanceId::const_new::<5>();
    let job1 = JobId::const_new::<4>();
    let job2 = JobId::const_new::<9>();
    let rev5 = RevisionId::const_new::<5>();
    vec![
        (
            1,
            1,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf,
                initial_context_id: ctx,
                entry_outcome: tag,
                run_salt: None,
            },
        ),
        (
            1,
            2,
            Command::EnterComposite {
                parent_scope: ROOT_SCOPE_ID,
                child_scope,
                transition: TransitionId::const_new::<1>(),
                selected_indices: vec![0],
                entry_context_id: ctx,
            },
        ),
        (
            1,
            3,
            Command::CreateJob {
                scope: child_scope,
                job: job1,
                transition: TransitionId::const_new::<1>(),
                selected_indices: vec![0],
            },
        ),
        (
            1,
            4,
            Command::SubmitJob { job: job1, deadline_epoch_ms: None, producer_descriptor_id: None },
        ),
        (2, 5, Command::MarkInDoubt { job: job1 }),
        (
            2,
            6,
            Command::RecordRetryEvidence {
                job: job1,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
            },
        ),
        (1, 7, Command::RetryJob { superseded: job1, replacement: job2, evidence_event: evid_id }),
        (
            1,
            8,
            Command::SubmitJob { job: job2, deadline_epoch_ms: None, producer_descriptor_id: None },
        ),
        (2, 9, Command::MarkRunning { job: job2 }),
        (
            2,
            10,
            Command::ReportSuccess {
                job: job2,
                outcome: tag,
                output_context_id: ctx,
                proposed_expansion: Some(exp),
            },
        ),
        (
            1,
            11,
            Command::AdmitSplice {
                scope: child_scope,
                source_result_event: succ_id,
                new_revision: rev5,
            },
        ),
    ]
}

fn build_rich_execution_state() -> Option<ExecutionState> {
    let wf =
        sequence(vec![CapabilityId::const_new::<2>()]).ok().and_then(|c| composite_step(c).ok());
    let exp = sequence(vec![CapabilityId::const_new::<3>()]).ok();
    let evid_id = EventId::try_new(2, 6).ok();
    let succ_id = EventId::try_new(2, 10).ok();
    let bad_id = EventId::try_new(2, 12).ok();

    wf.zip(exp).zip(evid_id.zip(succ_id)).zip(bad_id).and_then(
        |(((wf, exp), (evid_id, succ_id)), bad_id)| {
            rich_state_steps(wf, exp, evid_id, succ_id)
                .into_iter()
                .try_fold(ExecutionState::new(), |mut st, (prod, seq, cmd)| {
                    EventId::try_new(prod, seq)
                        .ok()
                        .and_then(|eid| st.apply(Proposal::new(eid, cmd)).ok())
                        .map(|_| st)
                })
                .map(|mut state| {
                    let _ = state.restore_rejected(bad_id);
                    state
                })
        },
    )
}

mod deterministic_env {
    use super::*;

    #[test]
    fn allocates_monotonic_ids_and_reports_exhaustion_cleanly() {
        let mut env = DeterministicEnv::default();
        assert_eq!(env, DeterministicEnv::new());
        let t0 = env.diagnostic_timestamp();

        let p1 = ProducerId::const_new::<1>();
        let p2 = ProducerId::const_new::<2>();
        assert_eq!(env.next_event_id(p1).ok(), EventId::try_new(1, 1).ok());
        assert_eq!(env.next_event_id(p1).ok(), EventId::try_new(1, 2).ok());
        assert_eq!(env.next_event_id(p2).ok(), EventId::try_new(2, 1).ok());
        assert_eq!(env.next_job_id(), Ok(JobId::const_new::<1>()));
        assert_eq!(env.next_job_id(), Ok(JobId::const_new::<2>()));
        assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<2>()));
        assert_eq!(env.next_revision_id(), Ok(RevisionId::const_new::<2>()));
        assert!(env.diagnostic_timestamp() > t0);

        let mut maxed = DeterministicEnv::with_initial_ids(
            JobId::const_new::<MAX_ID>(),
            ScopeInstanceId::const_new::<MAX_ID>(),
            RevisionId::const_new::<MAX_ID>(),
        );
        maxed.set_producer_next_seq(p1, LocalSeq::const_new::<MAX_ID>());
        assert_eq!(maxed.next_event_id(p1).ok(), EventId::try_new(1, MAX_ID).ok());
        assert_eq!(maxed.next_event_id(p1), Err(EnvError::EventSeqExhausted(p1)));
        assert_eq!(maxed.next_job_id(), Ok(JobId::const_new::<MAX_ID>()));
        assert_eq!(maxed.next_job_id(), Err(EnvError::JobIdExhausted));
        assert_eq!(maxed.next_scope_id(), Ok(ScopeInstanceId::const_new::<MAX_ID>()));
        assert_eq!(maxed.next_scope_id(), Err(EnvError::ScopeIdExhausted));
        assert_eq!(maxed.next_revision_id(), Ok(RevisionId::const_new::<MAX_ID>()));
        assert_eq!(maxed.next_revision_id(), Err(EnvError::RevisionIdExhausted));
    }

    #[test]
    fn advance_past_state_skips_replayed_events_jobs_scopes_revisions_and_rejections() {
        let checked = build_rich_execution_state().map(|state| {
            let mut env = DeterministicEnv::new();
            RuntimeEnv::advance_past_state(&mut env, &state.view());
            assert_eq!(env.next_job_id(), Ok(JobId::const_new::<10>()));
            assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<6>()));
            assert_eq!(env.next_revision_id(), Ok(RevisionId::const_new::<6>()));
            assert_eq!(
                env.next_event_id(ProducerId::const_new::<1>()).ok(),
                EventId::try_new(1, 12).ok()
            );
            assert_eq!(
                env.next_event_id(ProducerId::const_new::<2>()).ok(),
                EventId::try_new(2, 13).ok()
            );

            let mut exhausted = DeterministicEnv::with_initial_ids(
                JobId::const_new::<MAX_ID>(),
                ScopeInstanceId::const_new::<MAX_ID>(),
                RevisionId::const_new::<MAX_ID>(),
            );
            assert!(exhausted.next_job_id().is_ok());
            exhausted.advance_past_state(&state.view());
            assert_eq!(exhausted.next_job_id(), Err(EnvError::JobIdExhausted));
        });
        assert_eq!(checked, Some(()));
    }
}
