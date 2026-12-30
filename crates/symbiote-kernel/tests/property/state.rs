#[path = "../common/state_test_support.rs"]
mod common_support;

use proptest::prelude::*;
use symbiote_context::ContextId;
use symbiote_event_log::{CausalRecord, EventId, Proposal, Refusal};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, JobId, KernelError, ROOT_SCOPE_ID, SessionId,
};

proptest! {
    #[test]
    fn replaces_failed_jobs_once_with_their_own_event(
        cap in 1u16..=100,
        cancel in any::<bool>(),
        failure in prop::sample::select(vec![
            symbiote_kernel::FailureKind::TimedOut,
            symbiote_kernel::FailureKind::CapabilityError,
            symbiote_kernel::FailureKind::ValidationRejected,
        ]),
    ) {
        let checked = (|| -> Option<()> {
            let mut state = ExecutionState::new();
            let job = JobId::const_new::<1>();
            let replacement = JobId::const_new::<2>();
            let mut seq = 0;
            let mut next = || {
                seq += 1;
                EventId::try_new(1, seq).ok()
            };
            for command in [
                Command::StartSession {
                    session: SessionId::const_new::<1>(), workflow: atomic_wf(cap)?,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                },
                Command::CreateJob { scope: ROOT_SCOPE_ID, job, transition: TransitionId::const_new::<1>(), selected_indices: vec![0] },
                Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
            ] {
                state.apply(Proposal::new(next()?, command)).ok()?;
            }
            if cancel {
                state.apply(Proposal::new(next()?, Command::RequestCancel { job })).ok()?;
            }
            let failed = next()?;
            state.apply(Proposal::new(failed, Command::ReportFailure { job, reason: failure })).ok()?;
            let late = next()?;
            state.apply(Proposal::new(late, Command::RecordLateNotification { job, detail: "late".to_owned() })).ok()?;
            assert!(state.view().is_all_scopes_drained());
            let retry = |evidence_event| Command::RetryJob { superseded: job, replacement, evidence_event };
            assert!(state.apply(Proposal::new(next()?, retry(late))).is_err());

            let result = state.apply(Proposal::new(next()?, retry(failed)));

            if cancel {
                assert_eq!(result, Err(Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(job))));
                assert!(state.view().job(replacement).is_none());
            } else {
                assert_eq!(result.ok()?.payload().causes(), &[failed]);
                let old = state.view().job(job)?;
                let new = state.view().job(replacement)?;
                assert_eq!(old.phase(), symbiote_kernel::JobPhase::Retried);
                assert_eq!(new.phase(), symbiote_kernel::JobPhase::Created);
                assert_eq!(old.input_tokens, new.input_tokens);
                assert_eq!(old.scope, new.scope);
                assert_eq!(old.revision, new.revision);
                assert_eq!(old.transition, new.transition);
                assert_eq!(old.capability, new.capability);
                assert_eq!(state.view().late_notifications(replacement), &[]);
                assert!(!state.view().is_all_scopes_drained());
                assert_eq!(state.view().admission_count(), 0);
                let third = JobId::const_new::<3>();
                let reuse = |superseded| Command::RetryJob {
                    superseded, replacement: third, evidence_event: failed,
                };
                assert_eq!(state.apply(Proposal::new(next()?, reuse(job))),
                    Err(Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
                        job, phase: symbiote_kernel::JobPhase::Retried,
                    })));
                state.apply(Proposal::new(next()?, Command::SubmitJob {
                    job: replacement, deadline_epoch_ms: None, producer_descriptor_id: None,
                })).ok()?;
                state.apply(Proposal::new(next()?, Command::ReportFailure {
                    job: replacement, reason: failure,
                })).ok()?;
                assert_eq!(state.apply(Proposal::new(next()?, reuse(replacement))),
                    Err(Refusal::DomainRejected(KernelError::RetryEvidenceNotFound {
                        job: replacement, evidence_event: failed,
                    })));
                assert!(state.view().job(third).is_none());
            }
            assert!(state.view().is_all_scopes_drained());
            assert_eq!(state.view().late_notifications(job), &[late]);
            assert_eq!(state.view().admission_count(), 0);
            assert_eq!(state.view().root_exit_tokens(), []);
            let replay = ExecutionState::replay(state.event_log().accepted()).ok()?;
            assert_eq!(replay.view().job(replacement), state.view().job(replacement));
            Some(())
        })();
        prop_assert_eq!(checked, Some(()));
    }
}

fn atomic_wf(cap_raw: u16) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let cap = CapabilityId::try_from_u16(cap_raw)?;
    let tr =
        Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap).ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

fn leaf_for_p(
    cap: symbiote_kernel::CapabilityId,
) -> Option<symbiote_petri::WorkflowNet<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>> {
    let p1 = symbiote_petri::PlaceId::const_new::<1>();
    let p2 = symbiote_petri::PlaceId::const_new::<2>();
    let t1 = symbiote_petri::TransitionId::const_new::<1>();
    let tr = symbiote_petri::Transition::try_atomic(
        t1,
        vec![symbiote_petri::InputPort::dependency(p1, None)],
        vec![p2],
        cap,
    )
    .ok()?;
    let net = symbiote_petri::PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    symbiote_petri::WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

pub(super) mod execution_state {
    use super::*;

    mod apply_with_persist {
        use super::*;

        proptest! {
            #[test]
            fn failed_persist_always_preserves_exact_pre_call_state(
                session_raw in 1u64..=10_000,
                seq in 1u64..=10_000,
                valid_command in any::<bool>(),
                fail_persist in any::<bool>(),
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                if let (Some(wf), Some(session), Ok(eid)) = (
                    wf,
                    SessionId::try_from_u64(session_raw),
                    EventId::try_new(1, seq),
                ) {
                    let mut state = ExecutionState::new();
                    let before = state.clone();
                    let command = if valid_command {
                        Command::StartSession {
                            session,
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                        }
                    } else {
                        Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None, producer_descriptor_id: None }
                    };
                    let res = state.apply_with_persist(
                        Proposal::new(eid, command),
                        |_| if fail_persist { Err(()) } else { Ok(()) },
                    );
                    if fail_persist {
                        prop_assert_eq!(res, Err(()));
                        prop_assert_eq!(state, before);
                    } else if valid_command {
                        prop_assert!(matches!(res, Ok(Ok(_))));
                        prop_assert_eq!(state.view().session_id(), Some(session));
                        let repeat = state.apply_with_persist(
                            Proposal::new(eid, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None, producer_descriptor_id: None }),
                            |_| Err(()),
                        );
                        prop_assert_eq!(repeat, Ok(Err(Refusal::RepeatedAcceptedId(eid))));
                    } else {
                        prop_assert_eq!(
                            res,
                            Ok(Err(Refusal::DomainRejected(KernelError::SessionNotStarted)))
                        );
                        prop_assert!(state.event_log().contains_rejected(eid));
                        let repeat = state.apply_with_persist(
                            Proposal::new(eid, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None, producer_descriptor_id: None }),
                            |_| Err(()),
                        );
                        prop_assert_eq!(repeat, Ok(Err(Refusal::RepeatedRejectedId(eid))));
                    }
                }
            }
        }
    }

    mod apply_with_contexts {
        use symbiote_context::{Context, ContextStore};

        use super::*;
        use symbiote_kernel::ScopeInstanceId;

        proptest! {
            #[test]
            fn rejects_forged_and_missing_entry_contexts_across_random_items(
                a in 0u32..=100,
                b in 101u32..=200,
                unrelated in 201u32..=300,
                use_valid in any::<bool>(),
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let child = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<10>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let parent = child.and_then(|child_wf| {
                    let t1 = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2, p3],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let t2 = Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p4],
                        CapabilityId::const_new::<2>(),
                    )
                    .ok()?;
                    let t3 = Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p5],
                        CapabilityId::const_new::<3>(),
                    )
                    .ok()?;
                    let t4 = Transition::try_composite(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                        vec![p6],
                        child_wf,
                    )
                    .ok()?;
                    PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4])
                        .ok()
                        .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
                });
                let mut store = ContextStore::<u32>::new();
                let ids = Context::try_new(vec![a])
                    .ok()
                    .and_then(|c| store.intern(c).ok())
                    .zip(Context::try_new(vec![a, b]).ok().and_then(|c| store.intern(c).ok()))
                    .zip(
                        Context::try_new(vec![a, unrelated])
                            .ok()
                            .and_then(|c| store.intern(c).ok()),
                    )
                    .zip(
                        Context::try_new(vec![a, b, unrelated])
                            .ok()
                            .and_then(|c| store.intern(c).ok()),
                    )
                    .zip(
                        Context::try_new(vec![unrelated])
                            .ok()
                            .and_then(|c| store.intern(c).ok()),
                    );
                if let (Some(wf), Some(((((seed, left), right), joined), forged))) = (parent, ids) {
                    let tag = GuardTag::const_new::<1>();
                    let mut state = ExecutionState::new();
                    let mut seq = 1u64;
                    if let Ok(e1) = EventId::try_new(1, seq) {
                        let started = state.apply_with_contexts(
                            Proposal::new(
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: seed,
                                    entry_outcome: tag, run_salt: None,
                                },
                            ),
                            &store,
                        );
                        prop_assert!(started.is_ok());
                        for (job_raw, tid_raw, out_ctx) in
                            [(1u64, 1u16, seed), (2, 2, left), (3, 3, right)]
                        {
                            if let (Some(job), Some(tid)) =
                                (JobId::try_from_u64(job_raw), TransitionId::try_from_u16(tid_raw))
                            {
                                for cmd in [
                                    Command::CreateJob {
                                        scope: ROOT_SCOPE_ID,
                                        job,
                                        transition: tid,
                                        selected_indices: vec![0],
                                    },
                                    Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
                                    Command::MarkRunning { job },
                                    Command::ReportSuccess {
                                        job,
                                        outcome: tag,
                                        output_context_id: out_ctx,
                                        proposed_expansion: None,
                                    },
                                ] {
                                    seq += 1;
                                    if let Ok(eid) = EventId::try_new(1, seq) {
                                        let applied = state.apply_with_contexts(
                                            Proposal::new(eid, cmd),
                                            &store,
                                        );
                                        prop_assert!(applied.is_ok());
                                    }
                                }
                            }
                        }
                        seq += 1;
                        if let Ok(eid) = EventId::try_new(1, seq) {
                            let chosen = if use_valid { joined } else { forged };
                            let res = state.apply_with_contexts(
                                Proposal::new(
                                    eid,
                                    Command::EnterComposite {
                                        parent_scope: ROOT_SCOPE_ID,
                                        child_scope: ScopeInstanceId::const_new::<2>(),
                                        transition: TransitionId::const_new::<4>(),
                                        selected_indices: vec![0, 0],
                                        entry_context_id: chosen,
                                    },
                                ),
                                &store,
                            );
                            if use_valid {
                                prop_assert!(res.is_ok());
                            } else {
                                prop_assert_eq!(
                                    res,
                                    Err(Refusal::DomainRejected(
                                        KernelError::CompositeEntryContextMismatch {
                                            expected: Some(joined),
                                            supplied: forged,
                                        }
                                    ))
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod apply_with_contexts_and_persist {
        use symbiote_context::{Context, ContextStore};

        use super::*;

        proptest! {
            #[test]
            fn failed_persist_preserves_exact_state_for_context_checked_commands(
                session_raw in 1u64..=10_000,
                seq in 1u64..=10_000,
                present_context in any::<bool>(),
                fail_persist in any::<bool>(),
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let mut store = ContextStore::<u32>::new();
                let interned = store.intern(Context::empty()).ok();
                if let (Some(wf), Some(ctx_id), Some(session), Ok(eid)) = (
                    wf,
                    interned,
                    SessionId::try_from_u64(session_raw),
                    EventId::try_new(1, seq),
                ) {
                    let mut state = ExecutionState::new();
                    let before = state.clone();
                    let target_ctx = if present_context { ctx_id } else { ContextId::const_new::<99>() };
                    let cmd = Command::StartSession {
                        session,
                        workflow: wf,
                        initial_context_id: target_ctx,
                        entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                    };
                    let res = state.apply_with_contexts_and_persist(
                        Proposal::new(eid, cmd),
                        &store,
                        |_| if fail_persist { Err(()) } else { Ok(()) },
                    );
                    if fail_persist {
                        prop_assert_eq!(res, Err(()));
                        prop_assert_eq!(state, before);
                    } else if present_context {
                        prop_assert!(matches!(res, Ok(Ok(_))));
                        let repeat = state.apply_with_contexts_and_persist(
                            Proposal::new(eid, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None, producer_descriptor_id: None }),
                            &store,
                            |_| Err(()),
                        );
                        prop_assert_eq!(repeat, Ok(Err(Refusal::RepeatedAcceptedId(eid))));
                    } else {
                        prop_assert_eq!(
                            res,
                            Ok(Err(Refusal::DomainRejected(KernelError::MissingContext(target_ctx))))
                        );
                        let repeat = state.apply_with_contexts_and_persist(
                            Proposal::new(eid, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None, producer_descriptor_id: None }),
                            &store,
                            |_| Err(()),
                        );
                        prop_assert_eq!(repeat, Ok(Err(Refusal::RepeatedRejectedId(eid))));
                    }
                }
            }
        }
    }

    mod replay_with_contexts {
        use symbiote_context::{Context, ContextStore};

        use super::*;
        use symbiote_kernel::ScopeInstanceId;

        proptest! {
            #[test]
            fn accepts_valid_zero_port_replay_and_rejects_forged_context(
                val in 1u32..=1_000,
                forge in any::<bool>(),
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let child = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<10>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let wf = child.and_then(|child_wf| {
                    Transition::try_composite(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::control(p1, None)],
                        vec![p2],
                        child_wf,
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
                });
                let mut store = ContextStore::<u32>::new();
                let seed = Context::try_new(vec![val]).ok().and_then(|c| store.intern(c).ok());
                let empty = store.intern(Context::empty()).ok();
                if let (Some(wf), Some(seed), Some(empty), Ok(e1), Ok(e2)) =
                    (wf, seed, empty, EventId::try_new(1, 1), EventId::try_new(1, 2))
                {
                    let mut state = ExecutionState::new();
                    let s1 = state.apply(Proposal::new(
                        e1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: seed,
                            entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                        },
                    ));
                    let entry_id = if forge { seed } else { empty };
                    let s2 = state.apply(Proposal::new(
                        e2,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: entry_id,
                        },
                    ));
                    prop_assert!(s1.is_ok() && s2.is_ok());
                    let replayed =
                        ExecutionState::replay_with_contexts(state.event_log().accepted(), &store);
                    if forge {
                        prop_assert_eq!(
                            replayed,
                            Err(KernelError::CompositeEntryContextMismatch {
                                expected: Some(empty),
                                supplied: seed,
                            })
                        );
                    } else {
                        prop_assert_eq!(replayed, Ok(state));
                    }
                }
            }

            #[test]
            fn accepts_job_output_if_and_only_if_prefix_of_derived_input(
                input_items in proptest::collection::vec(0u16..=8, 0..=6),
                output_items in proptest::collection::vec(0u16..=8, 0..=8),
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let wf = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let mut store = ContextStore::<u16>::new();
                let input_ctx = Context::try_new(input_items.clone())
                    .ok()
                    .and_then(|c| store.intern(c).ok());
                let output_ctx = Context::try_new(output_items.clone())
                    .ok()
                    .and_then(|c| store.intern(c).ok());
                if let (Some(wf), Some(in_id), Some(out_id)) = (wf, input_ctx, output_ctx) {
                    let tag = GuardTag::const_new::<1>();
                    let job = JobId::const_new::<1>();
                    let mut checked_state = ExecutionState::new();
                    let mut unchecked_state = ExecutionState::new();
                    let setup = [
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: in_id,
                            entry_outcome: tag, run_salt: None,
                        },
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
                        Command::MarkRunning { job },
                    ];
                    for (idx, cmd) in setup.into_iter().enumerate() {
                        if let Ok(eid) = EventId::try_new(1, (idx as u64) + 1) {
                            prop_assert!(
                                checked_state
                                    .apply_with_contexts(Proposal::new(eid, cmd.clone()), &store)
                                    .is_ok()
                            );
                            prop_assert!(unchecked_state.apply(Proposal::new(eid, cmd)).is_ok());
                        }
                    }
                    if let Ok(e5) = EventId::try_new(1, 5) {
                        let report = Command::ReportSuccess {
                            job,
                            outcome: tag,
                            output_context_id: out_id,
                            proposed_expansion: None,
                        };
                        let apply_res = checked_state
                            .apply_with_contexts(Proposal::new(e5, report.clone()), &store);
                        prop_assert!(unchecked_state.apply(Proposal::new(e5, report)).is_ok());
                        let replay_res = ExecutionState::replay_with_contexts(
                            unchecked_state.event_log().accepted(),
                            &store,
                        );
                        if output_items.starts_with(&input_items) {
                            prop_assert!(apply_res.is_ok());
                            prop_assert_eq!(replay_res, Ok(checked_state));
                        } else {
                            prop_assert_eq!(
                                apply_res,
                                Err(Refusal::DomainRejected(
                                    KernelError::JobOutputNotMonotonic {
                                        job,
                                        output_context_id: out_id,
                                    }
                                ))
                            );
                            prop_assert_eq!(
                                replay_res,
                                Err(KernelError::JobOutputNotMonotonic {
                                    job,
                                    output_context_id: out_id,
                                })
                            );
                        }
                    }
                }
            }
        }
    }

    mod replay_with_contexts_and_max_events {
        use symbiote_context::{Context, ContextStore};

        use super::*;

        proptest! {
            #[test]
            fn enforces_capacity_and_context_presence_across_bounds(
                max_events in 0usize..=4,
                present in any::<bool>(),
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let mut store = ContextStore::<u32>::new();
                let ctx = store.intern(Context::empty()).ok();
                if let (Some(wf), Some(ctx), Ok(e1), Ok(e2), Some(build_cap), Some(replay_cap)) = (
                    wf,
                    ctx,
                    EventId::try_new(1, 1),
                    EventId::try_new(1, 2),
                    symbiote_event_log::EventCapacity::try_from_usize(max_events.max(2)),
                    symbiote_event_log::EventCapacity::try_from_usize(max_events.max(1)),
                ) {
                    let mut state = ExecutionState::with_max_events(build_cap);
                    let s1 = state.apply_with_contexts(
                        Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            },
                        ),
                        &store,
                    );
                    let s2 = state.apply_with_contexts(
                        Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: JobId::const_new::<1>(),
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ),
                        &store,
                    );
                    prop_assert!(s1.is_ok() && s2.is_ok());
                    let replay_store = if present { store } else { ContextStore::new() };
                    let replayed = ExecutionState::replay_with_contexts_and_max_events(
                        state.event_log().accepted(),
                        &replay_store,
                        replay_cap,
                    );
                    if !present {
                        prop_assert_eq!(replayed, Err(KernelError::MissingContext(ctx)));
                    } else if replay_cap.as_usize() < 2 {
                        let expected_id = state.event_log().accepted()[replay_cap.as_usize()].id();
                        prop_assert_eq!(replayed, Err(KernelError::ReplayLogMismatch(expected_id)));
                    } else {
                        prop_assert_eq!(replayed, Ok(state));
                    }
                }
            }
        }
    }

    mod derive_effective_input {
        use symbiote_context::{Context, ContextStore};

        use super::*;

        proptest! {
            #[test]
            fn checked_state_matches_unchecked_replay_under_swapped_or_partial_stores(
                root_empty in any::<bool>(),
                swap_longer in any::<bool>(),
                omit_root in any::<bool>(),
            ) {
                let c1 = ContextId::const_new::<1>();
                let c2 = ContextId::const_new::<2>();
                let root_items: Vec<u8> = if root_empty { vec![] } else { vec![1] };
                let mut orig_sib = root_items.clone();
                orig_sib.push(2);
                let mut alt_sib = orig_sib.clone();
                if swap_longer {
                    alt_sib.push(3);
                }
                let Ok(ctx_root) = Context::try_new(root_items.clone()) else {
                    return Err(TestCaseError::fail("failed to build root context"));
                };
                let Ok(ctx_orig) = Context::try_new(orig_sib) else {
                    return Err(TestCaseError::fail("failed to build original sibling context"));
                };
                let Ok(ctx_alt) = Context::try_new(alt_sib.clone()) else {
                    return Err(TestCaseError::fail("failed to build alternate sibling context"));
                };
                let Ok(orig_store) =
                    ContextStore::from_entries([(c1, ctx_root.clone()), (c2, ctx_orig)])
                else {
                    return Err(TestCaseError::fail("failed to build original store"));
                };
                let Some(checked_state) =
                    common_support::build_two_branch_join_state(&orig_store, c1, c2)
                else {
                    return Err(TestCaseError::fail("failed to build two-branch join state"));
                };
                let alt_entries = if omit_root {
                    vec![(c2, ctx_alt)]
                } else {
                    vec![(c1, ctx_root), (c2, ctx_alt)]
                };
                let Ok(alt_store) = ContextStore::from_entries(alt_entries) else {
                    return Err(TestCaseError::fail("failed to build alternate store"));
                };
                let Ok(unchecked_state) =
                    ExecutionState::replay(checked_state.event_log().accepted())
                else {
                    return Err(TestCaseError::fail("failed to replay accepted history"));
                };
                let checked_res =
                    checked_state.derive_effective_input(JobId::const_new::<4>(), &alt_store);
                let unchecked_res =
                    unchecked_state.derive_effective_input(JobId::const_new::<4>(), &alt_store);
                prop_assert_eq!(&checked_res, &unchecked_res);
                if omit_root {
                    prop_assert_eq!(checked_res, Err(KernelError::MissingContext(c1)));
                } else {
                    let mut expected = root_items.clone();
                    let delta = &alt_sib[root_items.len()..];
                    expected.extend_from_slice(delta);
                    expected.extend_from_slice(delta);
                    prop_assert_eq!(
                        checked_res.as_ref().map(|e| e.context().items()),
                        Ok(expected.as_slice())
                    );
                }
            }

            #[test]
            fn oversized_fan_in_byte_limit_fails_with_zero_clones_across_branch_sizes(
                branch_bytes in prop_oneof![
                    0usize..=1024,
                    (symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 - 2)
                        ..=(symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 2),
                ],
            ) {
                use core::hash::{Hash, Hasher};
                use core::sync::atomic::{AtomicUsize, Ordering};
                use std::sync::Arc;

                use symbiote_context::{ContextItemBytes, MAX_CONTEXT_TOTAL_BYTES};

                #[derive(Debug)]
                struct PropCounted {
                    bytes: usize,
                    clones: Arc<AtomicUsize>,
                }

                impl Clone for PropCounted {
                    fn clone(&self) -> Self {
                        let _ = self.clones.fetch_add(1, Ordering::Relaxed);
                        Self { bytes: self.bytes, clones: Arc::clone(&self.clones) }
                    }
                }

                impl PartialEq for PropCounted {
                    fn eq(&self, other: &Self) -> bool {
                        self.bytes == other.bytes
                    }
                }

                impl Eq for PropCounted {}

                impl Hash for PropCounted {
                    fn hash<H: Hasher>(&self, state: &mut H) {
                        self.bytes.hash(state);
                    }
                }

                impl ContextItemBytes for PropCounted {
                    fn context_item_bytes(&self) -> usize {
                        self.bytes
                    }

                    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                        self.bytes.feed_canonical_bytes(sink);
                    }
                }

                let clones = Arc::new(AtomicUsize::new(0));
                let mut store = ContextStore::<PropCounted>::new();
                let Ok(c1) = store.intern(Context::empty()) else {
                    return Err(TestCaseError::fail("failed to intern empty context"));
                };
                let Ok(branch_ctx) = Context::try_new(vec![PropCounted {
                    bytes: branch_bytes,
                    clones: Arc::clone(&clones),
                }]) else {
                    return Err(TestCaseError::fail("failed to construct branch context"));
                };
                let Ok(c2) = store.intern(branch_ctx) else {
                    return Err(TestCaseError::fail("failed to intern branch context"));
                };
                let Some(state) = common_support::build_two_branch_join_state(&store, c1, c2)
                else {
                    return Err(TestCaseError::fail("failed to build two-branch join state"));
                };
                clones.store(0, Ordering::Relaxed);
                let res = state.derive_effective_input(JobId::const_new::<4>(), &store);
                if branch_bytes * 2 > MAX_CONTEXT_TOTAL_BYTES {
                    prop_assert_eq!(
                        res,
                        Err(KernelError::Context(
                            symbiote_context::ContextError::ByteLimitExceeded
                        ))
                    );
                    prop_assert_eq!(clones.load(Ordering::Relaxed), 0);
                } else {
                    prop_assert!(res.is_ok());
                    prop_assert_eq!(res.ok().map(|e| e.context().len()), Some(2));
                }
            }
        }

        use symbiote_kernel::ScopeInstanceId;

        proptest! {
        #[test]
        fn shortcut_diamond_same_origin_fan_in_and_passthrough_mismatch_join_correctly(
            seed_val in 1u8..=50,
        ) {
            let checked = (|| -> Option<()> {
                let [p1, p2, p3, p4, p5] = [
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    PlaceId::const_new::<3>(),
                    PlaceId::const_new::<4>(),
                    PlaceId::const_new::<5>(),
                ];
                let cap = CapabilityId::const_new::<1>();
                let g1 = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u8>::new();
                let c0 = store.intern(Context::try_new(vec![seed_val]).ok()?).ok()?;
                let c1 = store.intern(Context::try_new(vec![seed_val, 1]).ok()?).ok()?;
                let c2 = store.intern(Context::try_new(vec![seed_val, 1, 2]).ok()?).ok()?;

                // Same-origin 2-dep composite entry hits dependency_source multi-input same-source loop.
                let wf_same = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p3],
                                cap,
                            )
                            .ok()?,
                            Transition::try_composite(
                                TransitionId::const_new::<2>(),
                                vec![
                                    InputPort::dependency(p2, None),
                                    InputPort::dependency(p3, None),
                                ],
                                vec![p4],
                                atomic_wf(1)?,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p4,
                    Vec::new(),
                )
                .ok()?;
                let mut st_same = ExecutionState::new();
                for (seq, cmd) in [
                    (
                        1u64,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf_same,
                            initial_context_id: c0,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    ),
                    (
                        2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        3,
                        Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (4, Command::MarkRunning { job: JobId::const_new::<1>() }),
                    (
                        5,
                        Command::ReportSuccess {
                            job: JobId::const_new::<1>(),
                            outcome: g1,
                            output_context_id: c1,
                            proposed_expansion: None,
                        },
                    ),
                    (
                        6,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: TransitionId::const_new::<2>(),
                            selected_indices: vec![0, 0],
                            entry_context_id: c1,
                        },
                    ),
                    (
                        7,
                        Command::CreateJob {
                            scope: ScopeInstanceId::const_new::<2>(),
                            job: JobId::const_new::<2>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                ] {
                    drop(
                        st_same
                            .apply_with_contexts(
                                Proposal::new(EventId::try_new(1, seq).ok()?, cmd),
                                &store,
                            )
                            .ok()?,
                    );
                }
                assert_eq!(
                    st_same
                        .derive_effective_input(JobId::const_new::<2>(), &store)
                        .map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![seed_val, 1]).ok()?)
                );

                // Shortcut diamond (t1 -> [p2, p3], t2(p2) -> p4, t3(p4, p3) -> p5) via unchecked
                // apply exercises duplicate stack entry + seen_stamp dedup in context_join.
                let wf_short = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4, p5],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p3],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p2, None)],
                                vec![p4],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                TransitionId::const_new::<3>(),
                                vec![
                                    InputPort::dependency(p4, None),
                                    InputPort::dependency(p3, None),
                                ],
                                vec![p5],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p5,
                    Vec::new(),
                )
                .ok()?;
                let mut st_short = ExecutionState::new();
                for (seq, cmd) in [
                    (
                        1u64,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf_short,
                            initial_context_id: c0,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    ),
                    (
                        2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        3,
                        Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (4, Command::MarkRunning { job: JobId::const_new::<1>() }),
                    (
                        5,
                        Command::ReportSuccess {
                            job: JobId::const_new::<1>(),
                            outcome: g1,
                            output_context_id: c1,
                            proposed_expansion: None,
                        },
                    ),
                    (
                        6,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<2>(),
                            transition: TransitionId::const_new::<2>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        7,
                        Command::SubmitJob {
                            job: JobId::const_new::<2>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (8, Command::MarkRunning { job: JobId::const_new::<2>() }),
                    (
                        9,
                        Command::ReportSuccess {
                            job: JobId::const_new::<2>(),
                            outcome: g1,
                            output_context_id: c2,
                            proposed_expansion: None,
                        },
                    ),
                    (
                        10,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<3>(),
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0, 0],
                        },
                    ),
                ] {
                    drop(st_short.apply(Proposal::new(EventId::try_new(2, seq).ok()?, cmd)).ok()?);
                }
                assert_eq!(
                    st_short
                        .derive_effective_input(JobId::const_new::<3>(), &store)
                        .map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![seed_val, 1, 2]).ok()?)
                );

                // Unchecked 2-dep EnterComposite with a 2-dep fork-join child hits both
                // passthrough-match and passthrough-mismatch branches in try_provenance_join_slices.
                let p6 = PlaceId::const_new::<6>();
                let c_pass_exact =
                    store.intern(Context::try_new(vec![seed_val, 1, 2]).ok()?).ok()?;
                let c_pass_long =
                    store.intern(Context::try_new(vec![seed_val, 1, 2, 99]).ok()?).ok()?;
                let child_fj = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p3],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                TransitionId::const_new::<2>(),
                                vec![
                                    InputPort::dependency(p2, None),
                                    InputPort::dependency(p3, None),
                                ],
                                vec![p4],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p4,
                    Vec::new(),
                )
                .ok()?;
                let wf_comp = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4, p5, p6],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p3],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p2, None)],
                                vec![p4],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                TransitionId::const_new::<3>(),
                                vec![InputPort::dependency(p3, None)],
                                vec![p5],
                                cap,
                            )
                            .ok()?,
                            Transition::try_composite(
                                TransitionId::const_new::<4>(),
                                vec![
                                    InputPort::dependency(p4, None),
                                    InputPort::dependency(p5, None),
                                ],
                                vec![p6],
                                child_fj,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p6,
                    Vec::new(),
                )
                .ok()?;
                for (entry_ctx, expected) in
                    [(c_pass_exact, vec![seed_val, 1, 2]), (c_pass_long, vec![seed_val, 1, 2, 99])]
                {
                    let mut st_pass = ExecutionState::new();
                    let mut pseq = 1u64;
                    let mut pstep = |cmd: Command| -> Option<()> {
                        let eid = EventId::try_new(3, pseq).ok()?;
                        pseq += 1;
                        drop(st_pass.apply(Proposal::new(eid, cmd)).ok()?);
                        Some(())
                    };
                    pstep(Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf_comp.clone(),
                        initial_context_id: c0,
                        entry_outcome: g1,
                        run_salt: None,
                    })?;
                    let c_branch_r = store.intern(Context::try_new(vec![seed_val, 2]).ok()?).ok()?;
                    for (job, tr, out) in [
                        (JobId::const_new::<1>(), TransitionId::const_new::<1>(), c0),
                        (JobId::const_new::<2>(), TransitionId::const_new::<2>(), c1),
                        (JobId::const_new::<3>(), TransitionId::const_new::<3>(), c_branch_r),
                    ] {
                        pstep(Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: tr,
                            selected_indices: vec![0],
                        })?;
                        pstep(Command::SubmitJob {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        })?;
                        pstep(Command::MarkRunning { job })?;
                        pstep(Command::ReportSuccess {
                            job,
                            outcome: g1,
                            output_context_id: out,
                            proposed_expansion: None,
                        })?;
                    }
                    let cs = ScopeInstanceId::const_new::<2>();
                    pstep(Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope: cs,
                        transition: TransitionId::const_new::<4>(),
                        selected_indices: vec![0, 0],
                        entry_context_id: entry_ctx,
                    })?;
                    let j_f = JobId::const_new::<4>();
                    let j_j = JobId::const_new::<5>();
                    pstep(Command::CreateJob {
                        scope: cs,
                        job: j_f,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    })?;
                    pstep(Command::SubmitJob {
                        job: j_f,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    })?;
                    pstep(Command::MarkRunning { job: j_f })?;
                    pstep(Command::ReportSuccess {
                        job: j_f,
                        outcome: g1,
                        output_context_id: entry_ctx,
                        proposed_expansion: None,
                    })?;
                    pstep(Command::CreateJob {
                        scope: cs,
                        job: j_j,
                        transition: TransitionId::const_new::<2>(),
                        selected_indices: vec![0, 0],
                    })?;
                    assert_eq!(
                        st_pass
                            .derive_effective_input(j_j, &store)
                            .map(|e| e.context().clone()),
                        Ok(Context::try_new(expected).ok()?)
                    );
                }

                // Multi-producer checked join exercises cross-producer contribution dedup.
                let c_mp_r = store.intern(Context::try_new(vec![seed_val, 2]).ok()?).ok()?;
                let wf_mp = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4, p5, p6],
                        vec![
                            Transition::try_atomic(TransitionId::const_new::<1>(), vec![InputPort::dependency(p1, None)], vec![p2, p3], cap).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<2>(), vec![InputPort::dependency(p2, None)], vec![p4], cap).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<3>(), vec![InputPort::dependency(p3, None)], vec![p5], cap).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<4>(), vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)], vec![p6], cap).ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p6,
                    Vec::new(),
                )
                .ok()?;
                let mut st_mp = ExecutionState::new();
                let mut ms1 = 1u64;
                let mut ms2 = 1u64;
                let mp_apply =
                    |st: &mut ExecutionState, prod: u16, sq: &mut u64, cmd: Command| -> Option<()> {
                        let eid = EventId::try_new(prod, *sq).ok()?;
                        *sq += 1;
                        drop(st.apply_with_contexts(Proposal::new(eid, cmd), &store).ok()?);
                        Some(())
                    };
                mp_apply(&mut st_mp, 1, &mut ms1, Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf_mp,
                    initial_context_id: c0,
                    entry_outcome: g1,
                    run_salt: None,
                })?;
                for (prod, job, tr, out) in [
                    (1u16, JobId::const_new::<1>(), TransitionId::const_new::<1>(), c0),
                    (1, JobId::const_new::<2>(), TransitionId::const_new::<2>(), c1),
                    (2, JobId::const_new::<3>(), TransitionId::const_new::<3>(), c_mp_r),
                ] {
                    let sq = if prod == 1 { &mut ms1 } else { &mut ms2 };
                    for cmd in [
                        Command::CreateJob { scope: ROOT_SCOPE_ID, job, transition: tr, selected_indices: vec![0] },
                        Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
                        Command::MarkRunning { job },
                        Command::ReportSuccess { job, outcome: g1, output_context_id: out, proposed_expansion: None },
                    ] {
                        mp_apply(&mut st_mp, prod, sq, cmd)?;
                    }
                }
                mp_apply(&mut st_mp, 1, &mut ms1, Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<4>(),
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0, 0],
                })?;
                assert_eq!(
                    st_mp.derive_effective_input(JobId::const_new::<4>(), &store).map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![seed_val, 1, 2]).ok()?)
                );

                // Exercise both collect_dependency_slices Err (MissingContext) and ByteLimitExceeded
                // in a single String monomorphization of join_dependency_slices.
                let mut str_store = ContextStore::<String>::new();
                let cs_r = str_store.intern(Context::try_new(vec![String::from("r")]).ok()?).ok()?;
                let big_a = "a".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 64);
                let big_b = "b".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 64);
                let cs_a = str_store.intern(Context::try_new(vec![String::from("r"), big_a]).ok()?).ok()?;
                let cs_b = str_store.intern(Context::try_new(vec![String::from("r"), big_b]).ok()?).ok()?;
                let wf_str = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4, p5, p6],
                        vec![
                            Transition::try_atomic(TransitionId::const_new::<1>(), vec![InputPort::dependency(p1, None)], vec![p2, p3], cap).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<2>(), vec![InputPort::dependency(p2, None)], vec![p4], cap).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<3>(), vec![InputPort::dependency(p3, None)], vec![p5], cap).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<4>(), vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)], vec![p6], cap).ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p6,
                    Vec::new(),
                )
                .ok()?;
                let mut st_str = ExecutionState::new();
                let mut sseq = 1u64;
                let mut sstep = |cmd: Command| -> Option<()> {
                    let eid = EventId::try_new(4, sseq).ok()?;
                    sseq += 1;
                    drop(st_str.apply(Proposal::new(eid, cmd)).ok()?);
                    Some(())
                };
                sstep(Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf_str,
                    initial_context_id: cs_r,
                    entry_outcome: g1,
                    run_salt: None,
                })?;
                for (job, tr, out) in [
                    (JobId::const_new::<1>(), TransitionId::const_new::<1>(), cs_r),
                    (JobId::const_new::<2>(), TransitionId::const_new::<2>(), cs_a),
                    (JobId::const_new::<3>(), TransitionId::const_new::<3>(), cs_b),
                ] {
                    sstep(Command::CreateJob { scope: ROOT_SCOPE_ID, job, transition: tr, selected_indices: vec![0] })?;
                    sstep(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
                    sstep(Command::MarkRunning { job })?;
                    sstep(Command::ReportSuccess { job, outcome: g1, output_context_id: out, proposed_expansion: None })?;
                }
                sstep(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<4>(),
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0, 0],
                })?;
                assert_eq!(
                    st_str
                        .derive_effective_input(JobId::const_new::<1>(), &str_store)
                        .map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![String::from("r")]).ok()?)
                );
                assert_eq!(
                    st_str.derive_effective_input(JobId::const_new::<4>(), &ContextStore::<String>::new()),
                    Err(KernelError::MissingContext(cs_a))
                );
                assert_eq!(
                    st_str.derive_effective_input(JobId::const_new::<4>(), &str_store),
                    Err(KernelError::Context(symbiote_context::ContextError::ByteLimitExceeded))
                );
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }


        }
    }

    mod restore_rejected {
        use super::*;

        proptest! {
            #[test]
            fn restores_disjoint_ids_and_rejects_accepted_conflicts(
                accepted_seq in 1u64..=10_000,
                conflict in any::<bool>(),
                offset in 1u64..=10_000,
            ) {
                let candidate_seq = if conflict { accepted_seq } else { accepted_seq + offset };
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let cap = CapabilityId::const_new::<1>();
                let wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    cap,
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                if let (Some(wf), Ok(acc_id), Ok(cand_id)) = (
                    wf,
                    EventId::try_new(1, accepted_seq),
                    EventId::try_new(1, candidate_seq),
                ) {
                    let mut state = ExecutionState::new();
                    let started = state.apply(Proposal::new(
                        acc_id,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                        },
                    ));
                    prop_assert!(started.is_ok());
                    if acc_id == cand_id {
                        prop_assert_eq!(
                            state.restore_rejected(cand_id),
                            Err(KernelError::EventIdConflict(cand_id))
                        );
                        prop_assert!(!state.event_log().contains_rejected(cand_id));
                    } else {
                        prop_assert_eq!(state.restore_rejected(cand_id), Ok(()));
                        prop_assert_eq!(state.restore_rejected(cand_id), Ok(()));
                        prop_assert!(state.event_log().contains_rejected(cand_id));
                        prop_assert_eq!(
                            state.apply(Proposal::new(
                                cand_id,
                                Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None, producer_descriptor_id: None },
                            )),
                            Err(Refusal::RepeatedRejectedId(cand_id))
                        );
                    }
                }
            }

            #[test]
            fn returns_capacity_exceeded_at_rejected_cap(cap in 1usize..=4) {
                let Some(event_cap) = symbiote_event_log::EventCapacity::try_from_usize(cap) else {
                    return Ok(());
                };
                let mut state = ExecutionState::with_max_events(event_cap);
                for seq in 1..=u64::try_from(cap).unwrap_or(0) {
                    if let Ok(id) = EventId::try_new(1, seq) {
                        prop_assert_eq!(state.restore_rejected(id), Ok(()));
                        prop_assert_eq!(state.restore_rejected(id), Ok(()));
                    }
                }
                if let Ok(overflow) = EventId::try_new(1, u64::try_from(cap + 1).unwrap_or(1)) {
                    prop_assert_eq!(
                        state.restore_rejected(overflow),
                        Err(KernelError::EventLogCapacityExceeded)
                    );
                    prop_assert!(!state.event_log().contains_rejected(overflow));
                }
            }
        }
    }

    mod replay {
        use super::*;
        use symbiote_kernel::{
            Fact, MAX_LATE_NOTIFICATIONS_PER_JOB, MAX_RETRY_EVIDENCE_PER_JOB, RetrySafetyEvidence,
            RetryWitnessId,
        };

        fn check_replay_round_trip(session_raw: u64, job_raw: u64, ctx_raw: u64, tag_raw: u16) {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let cap = CapabilityId::const_new::<1>();
            let wf =
                Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
            let ids = SessionId::try_from_u64(session_raw)
                .zip(JobId::try_from_u64(job_raw))
                .zip(ContextId::try_from_u64(ctx_raw))
                .zip(GuardTag::try_from_u16(tag_raw));
            let events = EventId::try_new(1, 1)
                .ok()
                .zip(EventId::try_new(1, 2).ok())
                .zip(EventId::try_new(1, 3).ok())
                .zip(EventId::try_new(1, 4).ok())
                .zip(EventId::try_new(1, 5).ok());
            let checked = wf.zip(ids.zip(events)).map(
                |(wf, ((((session, job), ctx), tag), ((((e1, e2), e3), e4), e5)))| {
                    let mut state = ExecutionState::new();
                    assert!(
                        state
                            .apply(Proposal::new(
                                e1,
                                Command::StartSession {
                                    session,
                                    workflow: wf,
                                    initial_context_id: ctx,
                                    entry_outcome: tag,
                                    run_salt: None,
                                },
                            ))
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply(Proposal::new(
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job,
                                    transition: t1,
                                    selected_indices: vec![0],
                                },
                            ))
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply(Proposal::new(
                                e3,
                                Command::SubmitJob {
                                    job,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None
                                }
                            ))
                            .is_ok()
                    );
                    assert_eq!(state.view().admission_count(), 1);
                    assert!(state.apply(Proposal::new(e4, Command::MarkRunning { job })).is_ok());
                    assert_eq!(state.view().admission_count(), 1);
                    assert!(
                        state
                            .apply(Proposal::new(
                                e5,
                                Command::ReportSuccess {
                                    job,
                                    outcome: tag,
                                    output_context_id: ctx,
                                    proposed_expansion: None,
                                },
                            ))
                            .is_ok()
                    );
                    assert_eq!(state.view().admission_count(), 0);
                    assert!(state.view().is_root_exited());
                    assert_eq!(ExecutionState::replay(state.event_log().accepted()), Ok(state));
                },
            );
            assert_eq!(checked, Some(()));
        }

        proptest! {
            #[test]
            fn replay_reproduces_identical_state_across_random_ids(
                session_raw in 1u64..=10_000,
                job_raw in 1u64..=10_000,
                ctx_raw in 1u64..=10_000,
                tag_raw in 1u16..=1024,
            ) {
                check_replay_round_trip(session_raw, job_raw, ctx_raw, tag_raw);
            }
        }

        proptest! {
        #[test]
        fn historical_replay_handles_excess_retry_evidence_and_late_notifications(
            witness_base in 1u64..=100,
        ) {
            use symbiote_event_log::EventLog;
            use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_SESSION;

            let checked = (|| -> Option<()> {
                let wf = atomic_wf(1)?;
                let mut st = ExecutionState::new();
                let j1 = JobId::const_new::<1>();
                let mut seq = 1u64;
                let mut step = |cmd: Command| -> Option<EventId> {
                    let eid = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    st.apply(Proposal::new(eid, cmd)).ok().map(|acc| acc.id())
                };
                let _ = step(Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf.clone(),
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                })?;
                let _ = step(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: j1,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                })?;
                let _ = step(Command::SubmitJob {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                })?;
                let in_doubt_ev = step(Command::MarkInDoubt { job: j1 })?;

                // Record MAX_RETRY_EVIDENCE_PER_JOB live, then append 17th historical fact and replay.
                let mut prev_ev = in_doubt_ev;
                for offset in 0..(MAX_RETRY_EVIDENCE_PER_JOB as u64) {
                    let wid = RetryWitnessId::try_from_u64(witness_base + offset)?;
                    prev_ev = step(Command::RecordRetryEvidence {
                        job: j1,
                        evidence: RetrySafetyEvidence::typed_semantics(wid),
                    })?;
                }
                let mut log: EventLog<Fact> = EventLog::new();
                for acc in st.event_log().accepted() {
                    drop(
                        log.admit(Proposal::new(acc.id(), acc.payload().clone()), |_, _| {
                            Ok::<_, ()>(())
                        })
                        .ok()?,
                    );
                }
                let eid17 = EventId::try_new(1, seq).ok()?;
                let wid17 = RetryWitnessId::try_from_u64(
                    witness_base + (MAX_RETRY_EVIDENCE_PER_JOB as u64),
                )?;
                drop(
                    log.admit(
                        Proposal::new(
                            eid17,
                            Fact::RetryEvidenceRecorded {
                                job: j1,
                                evidence: RetrySafetyEvidence::typed_semantics(wid17),
                                causes: vec![in_doubt_ev, prev_ev],
                            },
                        ),
                        |_, _| Ok::<_, ()>(()),
                    )
                    .ok()?,
                );
                let replayed = ExecutionState::replay(log.accepted()).ok()?;
                assert_eq!(
                    replayed.view().retry_evidence_count(j1),
                    Some(symbiote_kernel::RetryEvidenceCount::MAX)
                );

                // Replay historical late notifications above session cap and reject > per-job cap.
                let mut late_st = ExecutionState::new();
                let mut lseq = 1u64;
                let lstep =
                    |s: &mut ExecutionState, n: &mut u64, cmd: Command| -> Option<EventId> {
                        let eid = EventId::try_new(2, *n).ok()?;
                        *n += 1;
                        s.apply(Proposal::new(eid, cmd)).ok().map(|acc| acc.id())
                    };
                let _ = lstep(
                    &mut late_st,
                    &mut lseq,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                )?;
                let mut job_causes = Vec::new();
                let jobs_needed =
                    (MAX_LATE_NOTIFICATIONS_PER_SESSION / MAX_LATE_NOTIFICATIONS_PER_JOB) + 1;
                let mut cur_job = JobId::const_new::<1>();
                let _ = lstep(
                    &mut late_st,
                    &mut lseq,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: cur_job,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                )?;
                for idx in 0..jobs_needed {
                    let _ = lstep(
                        &mut late_st,
                        &mut lseq,
                        Command::SubmitJob {
                            job: cur_job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )?;
                    let _ = lstep(&mut late_st, &mut lseq, Command::MarkInDoubt { job: cur_job })?;
                    let wid = RetryWitnessId::try_from_u64(witness_base + idx as u64)?;
                    let ev_id = lstep(
                        &mut late_st,
                        &mut lseq,
                        Command::RecordRetryEvidence {
                            job: cur_job,
                            evidence: RetrySafetyEvidence::typed_semantics(wid),
                        },
                    )?;
                    let next_job = JobId::try_from_u64((idx as u64) + 2)?;
                    let retried_ev = lstep(
                        &mut late_st,
                        &mut lseq,
                        Command::RetryJob {
                            superseded: cur_job,
                            replacement: next_job,
                            evidence_event: ev_id,
                        },
                    )?;
                    job_causes.push((cur_job, retried_ev));
                    cur_job = next_job;
                }
                for &(job, _) in &job_causes[..jobs_needed - 1] {
                    for n in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        let _ = lstep(
                            &mut late_st,
                            &mut lseq,
                            Command::RecordLateNotification { job, detail: format!("live-{n}") },
                        )?;
                    }
                }
                let mut late_log: EventLog<Fact> = EventLog::new();
                for acc in late_st.event_log().accepted() {
                    drop(
                        late_log
                            .admit(Proposal::new(acc.id(), acc.payload().clone()), |_, _| {
                                Ok::<_, ()>(())
                            })
                            .ok()?,
                    );
                }
                let (extra_job, extra_cause) = job_causes[jobs_needed - 1];
                let over_sess_eid = EventId::try_new(2, lseq).ok()?;
                lseq += 1;
                drop(
                    late_log
                        .admit(
                            Proposal::new(
                                over_sess_eid,
                                Fact::LateNotificationRecorded {
                                    job: extra_job,
                                    detail: String::from("hist-over-session"),
                                    causes: vec![extra_cause],
                                },
                            ),
                            |_, _| Ok::<_, ()>(()),
                        )
                        .ok()?,
                );
                assert!(ExecutionState::replay(late_log.accepted()).is_ok());
                // 65th late notification on the first job must still be rejected on replay.
                let over_eid = EventId::try_new(2, lseq).ok()?;
                let (first_job, first_cause) = job_causes[0];
                drop(
                    late_log
                        .admit(
                            Proposal::new(
                                over_eid,
                                Fact::LateNotificationRecorded {
                                    job: first_job,
                                    detail: String::from("over-job-cap"),
                                    causes: vec![first_cause],
                                },
                            ),
                            |_, _| Ok::<_, ()>(()),
                        )
                        .ok()?,
                );
                assert_eq!(
                    ExecutionState::replay(late_log.accepted()),
                    Err(KernelError::LateNotificationLimitExceeded {
                        job: first_job,
                        max: MAX_LATE_NOTIFICATIONS_PER_JOB,
                    })
                );
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }


        }
    }

    mod apply {
        use super::*;
        use symbiote_kernel::{ReadyTransition, RevisionId};

        proptest! {
        #[test]
        fn nested_continuation_splice_alongside_sibling_continuation_preserves_arena_isolation(
            cap_raw in 10u16..=40,
        ) {
            let checked = (|| -> Option<()> {
                let c1 = CapabilityId::try_from_u16(cap_raw)?;
                let c2 = CapabilityId::try_from_u16(cap_raw + 1)?;
                let c3 = CapabilityId::try_from_u16(cap_raw + 2)?;
                let c4 = CapabilityId::try_from_u16(cap_raw + 3)?;
                let g1 = GuardTag::const_new::<1>();
                let ctx = ContextId::const_new::<1>();
                let (mut st, _) = common_support::seed_sibling_continuation_state(c1, c2, ctx, g1)?;
                let ready_in_cont =
                    |s: &ExecutionState, rev: RevisionId| -> Option<ReadyTransition> {
                        let view = s.view();
                        let wf = view
                            .scope_continuations(ROOT_SCOPE_ID)
                            .into_iter()
                            .find(|(r, _)| *r == rev)?
                            .1;
                        view.ready_atomic_transitions()
                            .into_iter()
                            .find(|r| wf.net().transition(r.transition).is_some())
                    };
                let [p1, p2, p3, p4, p5, p6] = [
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    PlaceId::const_new::<3>(),
                    PlaceId::const_new::<4>(),
                    PlaceId::const_new::<5>(),
                    PlaceId::const_new::<6>(),
                ];
                let dep = |p| InputPort::dependency(p, None);
                let sib_wf = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4, p5, p6],
                        vec![
                            Transition::try_atomic(TransitionId::const_new::<1>(), vec![dep(p1)], vec![p2, p3], c3).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<2>(), vec![dep(p2)], vec![p4], c3).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<3>(), vec![dep(p3)], vec![p4], c3).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<4>(), vec![dep(p4)], vec![p5], c3).ok()?,
                            Transition::try_atomic(TransitionId::const_new::<5>(), vec![dep(p5)], vec![p6], c3).ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p6,
                    Vec::new(),
                )
                .ok()?;
                let child = atomic_wf(c4.as_u16())?;
                let mut seq = 100u64;
                let run_cmd = |s: &mut ExecutionState, n: &mut u64, cmd: Command| -> Option<EventId> {
                    let eid = EventId::try_new(2, *n).ok()?;
                    *n += 1;
                    s.apply(Proposal::new(eid, cmd)).ok().map(|acc| acc.id())
                };
                let finish = |s: &mut ExecutionState,
                              n: &mut u64,
                              job: JobId,
                              ready: &ReadyTransition,
                              exp: Option<WorkflowNet<CapabilityId, GuardTag>>|
                 -> Option<EventId> {
                    let _ = run_cmd(s, n, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: ready.transition,
                        selected_indices: ready.selected_indices.clone(),
                    })?;
                    let _ = run_cmd(s, n, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
                    let _ = run_cmd(s, n, Command::MarkRunning { job })?;
                    run_cmd(s, n, Command::ReportSuccess { job, outcome: g1, output_context_id: ctx, proposed_expansion: exp })
                };
                let r3 = ready_in_cont(&st, RevisionId::const_new::<3>())?;
                let res3 = finish(&mut st, &mut seq, JobId::const_new::<20>(), &r3, Some(sib_wf))?;
                let _ = run_cmd(&mut st, &mut seq, Command::AdmitSplice {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: res3,
                    new_revision: RevisionId::const_new::<4>(),
                })?;
                for j_raw in 21u64..=23 {
                    let ready = ready_in_cont(&st, RevisionId::const_new::<3>())?;
                    let _ = finish(&mut st, &mut seq, JobId::try_from_u64(j_raw)?, &ready, None)?;
                }
                let t4_r = ready_in_cont(&st, RevisionId::const_new::<3>())?;
                let [ja, jb] = [JobId::const_new::<24>(), JobId::const_new::<25>()];
                for job in [ja, jb] {
                    let _ = run_cmd(&mut st, &mut seq, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: t4_r.transition,
                        selected_indices: vec![0],
                    })?;
                    let _ = run_cmd(&mut st, &mut seq, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
                    let _ = run_cmd(&mut st, &mut seq, Command::MarkRunning { job })?;
                }
                let ra = run_cmd(&mut st, &mut seq, Command::ReportSuccess {
                    job: ja,
                    outcome: g1,
                    output_context_id: ctx,
                    proposed_expansion: Some(child.clone()),
                })?;
                let rb = run_cmd(&mut st, &mut seq, Command::ReportSuccess {
                    job: jb,
                    outcome: g1,
                    output_context_id: ctx,
                    proposed_expansion: Some(child.clone()),
                })?;
                for (ev, rev) in [(ra, RevisionId::const_new::<5>()), (rb, RevisionId::const_new::<6>())] {
                    let _ = run_cmd(&mut st, &mut seq, Command::AdmitSplice {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: ev,
                        new_revision: rev,
                    })?;
                }
                // Splice inside rev 6 while rev 3 exists, then splice on Active while both
                // continuations exist, exercising both arms of ContinuationArena::other_nets.
                let r6 = ready_in_cont(&st, RevisionId::const_new::<6>())?;
                let res6 = finish(&mut st, &mut seq, JobId::const_new::<26>(), &r6, Some(child.clone()))?;
                let _ = run_cmd(&mut st, &mut seq, Command::AdmitSplice {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: res6,
                    new_revision: RevisionId::const_new::<7>(),
                })?;
                let active_r = {
                    let view = st.view();
                    let active_wf = view.scope_workflow(ROOT_SCOPE_ID)?;
                    view.ready_atomic_transitions()
                        .into_iter()
                        .find(|r| active_wf.net().transition(r.transition).is_some())?
                };
                let res_act = finish(&mut st, &mut seq, JobId::const_new::<27>(), &active_r, Some(child))?;
                let _ = run_cmd(&mut st, &mut seq, Command::AdmitSplice {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: res_act,
                    new_revision: RevisionId::const_new::<8>(),
                })?;
                assert_eq!(st.view().scope_continuations(ROOT_SCOPE_ID).len(), 2);
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

        }
    }
}

mod view {
    use super::*;

    mod execution_view {
        use super::*;
        use symbiote_kernel::ScopeInstanceId;

        mod scope_workflow {
            use super::*;

            proptest! {
                #[test]
                fn returns_some_only_for_installed_scope_ids(
                    cap_raw in 1u16..=1024,
                    query_root in any::<bool>(),
                    other_scope_raw in 2u64..=10_000,
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = CapabilityId::try_from_u16(cap_raw)
                        .and_then(|cap| {
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                cap,
                            )
                            .ok()
                        })
                        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    if let (Some(wf), Ok(e1), Some(other_scope)) = (
                        wf,
                        EventId::try_new(1, 1),
                        ScopeInstanceId::try_from_u64(other_scope_raw),
                    ) {
                        let mut state = ExecutionState::new();
                        let started = state.apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf.clone(),
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            },
                        ));
                        prop_assert!(started.is_ok());
                        let view = state.view();
                        if query_root {
                            prop_assert_eq!(view.scope_workflow(ROOT_SCOPE_ID), Some(&wf));
                            prop_assert_eq!(
                                view.scope_output_state(ROOT_SCOPE_ID),
                                Some(symbiote_kernel::ScopeOutputState::Pending)
                            );
                        } else {
                            prop_assert_eq!(view.scope_workflow(other_scope), None);
                            prop_assert_eq!(view.scope_output_state(other_scope), None);
                        }
                    }
                }
            }
        }

        fn prop_seed_sibling_continuation(
            first_cap_raw: u16,
            second_cap_raw: u16,
            ctx_b_raw: u64,
            tag_b_raw: u16,
        ) -> Option<(ExecutionState, EventId, CapabilityId, ContextId, GuardTag)> {
            let first_cap = CapabilityId::try_from_u16(first_cap_raw)?;
            let second_cap = CapabilityId::try_from_u16(second_cap_raw)?;
            let ctx_b = ContextId::try_from_u64(ctx_b_raw)?;
            let tag_b = GuardTag::try_from_u16(tag_b_raw)?;
            let (state, second_res) = common_support::seed_sibling_continuation_state(
                first_cap, second_cap, ctx_b, tag_b,
            )?;
            Some((state, second_res, second_cap, ctx_b, tag_b))
        }

        mod scope_continuations {
            use symbiote_petri::TransitionBody;

            use super::*;
            use symbiote_kernel::RevisionId;

            proptest! {
                #[test]
                fn returns_continuation_workflow_for_root_and_empty_for_unknown_scope(
                    first_cap_raw in 10u16..=500,
                    second_cap_raw in 10u16..=500,
                    other_scope_raw in 2u64..=10_000,
                ) {
                    if let (Some((state, _, second_cap, _, _)), Some(other_scope)) = (
                        prop_seed_sibling_continuation(first_cap_raw, second_cap_raw, 20, 1),
                        ScopeInstanceId::try_from_u64(other_scope_raw),
                    ) {
                        let view = state.view();
                        let conts = view.scope_continuations(ROOT_SCOPE_ID);
                        prop_assert_eq!(conts.len(), 1);
                        prop_assert_eq!(conts[0].0, RevisionId::const_new::<3>());
                        let caps: Vec<CapabilityId> = conts[0]
                            .1
                            .net()
                            .transitions()
                            .iter()
                            .filter_map(|tr| match tr.body() {
                                TransitionBody::Atomic(cap) => Some(*cap),
                                TransitionBody::Composite(_) => None,
                            })
                            .collect();
                        prop_assert_eq!(caps, vec![second_cap]);
                        prop_assert!(view.scope_continuations(other_scope).is_empty());
                    }
                }
            }
        }

        mod scope_continuation_marking {
            use super::*;
            use symbiote_kernel::{KernelToken, RevisionId};

            proptest! {
                #[test]
                fn returns_exact_forwarded_token_iff_matching_scope_and_revision(
                    ctx_b_raw in 10u64..=5_000,
                    tag_b_raw in 1u16..=1024,
                    query_rev_raw in 1u64..=10,
                    query_root in any::<bool>(),
                    other_scope_raw in 2u64..=10_000,
                ) {
                    if let (
                        Some((state, second_res, _, ctx_b, tag_b)),
                        Some(query_rev),
                        Some(other_scope),
                    ) = (
                        prop_seed_sibling_continuation(101, 102, ctx_b_raw, tag_b_raw),
                        RevisionId::try_from_u64(query_rev_raw),
                        ScopeInstanceId::try_from_u64(other_scope_raw),
                    ) {
                        let view = state.view();
                        let scope = if query_root { ROOT_SCOPE_ID } else { other_scope };
                        let marking = view.scope_continuation_marking(scope, query_rev);
                        let expected_some = query_root && query_rev == RevisionId::const_new::<3>();
                        prop_assert_eq!(marking.is_some(), expected_some);
                        if let Some(m) = marking {
                            let entry = view.scope_continuations(ROOT_SCOPE_ID)[0].1.entry();
                            prop_assert_eq!(
                                m.tokens_at(entry),
                                &[KernelToken::new(second_res, ctx_b, tag_b)]
                            );
                        }
                    }
                }
            }
        }

        mod pending_splice_admissibility {
            use super::*;
            use symbiote_kernel::SpliceAdmissibility;

            proptest! {
                #[test]
                fn returns_none_for_unknown_scope_or_non_pending_event(
                    other_scope_raw in 2u64..=10_000,
                    non_pending_seq in 10u64..=10_000,
                ) {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    if let (Some(wf), Ok(e1), Ok(e2), Ok(e3), Ok(e4), Ok(e5), Ok(other_ev), Some(other_scope)) = (
                        wf,
                        EventId::try_new(1, 1),
                        EventId::try_new(1, 2),
                        EventId::try_new(1, 3),
                        EventId::try_new(1, 4),
                        EventId::try_new(1, 5),
                        EventId::try_new(1, non_pending_seq),
                        ScopeInstanceId::try_from_u64(other_scope_raw),
                    ) {
                        let ctx = ContextId::const_new::<1>();
                        let tag = GuardTag::const_new::<1>();
                        let job = JobId::const_new::<1>();
                        let mut state = ExecutionState::new();
                        let started = state.apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf.clone(),
                                initial_context_id: ctx,
                                entry_outcome: tag, run_salt: None,
                            },
                        ));
                        let created = state.apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ));
                        let submitted = state.apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None }));
                        let running = state.apply(Proposal::new(e4, Command::MarkRunning { job }));
                        let succeeded = state.apply(Proposal::new(
                            e5,
                            Command::ReportSuccess {
                                job,
                                outcome: tag,
                                output_context_id: ctx,
                                proposed_expansion: Some(wf),
                            },
                        ));
                        prop_assert!(started.is_ok());
                        prop_assert!(created.is_ok());
                        prop_assert!(submitted.is_ok());
                        prop_assert!(running.is_ok());
                        prop_assert!(succeeded.is_ok());
                        let view = state.view();
                        prop_assert_eq!(
                            view.pending_splice_admissibility(ROOT_SCOPE_ID, e5),
                            Some(SpliceAdmissibility::Admissible)
                        );
                        prop_assert_eq!(view.pending_splice_admissibility(other_scope, e5), None);
                        prop_assert_eq!(view.pending_splice_admissibility(ROOT_SCOPE_ID, other_ev), None);
                    }
                }
            }
        }

        mod late_notifications {
            use std::collections::BTreeSet;

            use super::*;
            use symbiote_kernel::FailureKind;

            proptest! {
                #[test]
                fn returns_canonical_event_id_order_across_arrival_permutations(
                    raw_late in prop::collection::vec((3u16..=500, 1u64..=10_000), 2..=6),
                ) {
                    // Keep distinct producers in generated arrival order so every
                    // permutation of the late notifications is causally valid.
                    let mut seen_producers = BTreeSet::new();
                    let arrival_ids: Vec<EventId> = raw_late
                        .into_iter()
                        .filter(|&(p, _)| seen_producers.insert(p))
                        .filter_map(|(p, s)| EventId::try_new(p, s).ok())
                        .collect();
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = TransitionId::const_new::<1>();
                    let wf = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    if let (Some(wf), Ok(e1), Ok(e2), Ok(e3), Ok(e4)) = (
                        wf,
                        EventId::try_new(1, 1),
                        EventId::try_new(1, 2),
                        EventId::try_new(1, 3),
                        EventId::try_new(2, 1),
                    ) {
                        let job = JobId::const_new::<1>();
                        let mut state = ExecutionState::new();
                        let started = state.apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                            },
                        ));
                        let created = state.apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ));
                        let submitted = state.apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None }));
                        let failed = state.apply(Proposal::new(
                            e4,
                            Command::ReportFailure { job, reason: FailureKind::TimedOut },
                        ));
                        prop_assert!(started.is_ok());
                        prop_assert!(created.is_ok());
                        prop_assert!(submitted.is_ok());
                        prop_assert!(failed.is_ok());
                        for &late_id in &arrival_ids {
                            let recorded = state.apply(Proposal::new(
                                late_id,
                                Command::RecordLateNotification {
                                    job,
                                    detail: "late".to_owned(),
                                },
                            ));
                            prop_assert!(recorded.is_ok());
                        }

                        let mut expected = arrival_ids;
                        expected.sort();
                        prop_assert_eq!(state.view().late_notifications(job), expected.as_slice());

                        let mut reversed = state.event_log().accepted().to_vec();
                        let tail_start = reversed.len() - expected.len();
                        reversed[tail_start..].reverse();
                        let replayed = ExecutionState::replay(&reversed);
                        prop_assert_eq!(
                            replayed.map(|s| s.view().late_notifications(job).to_vec()),
                            Ok(expected)
                        );
                    }
                }
            }
        }

        mod ready_atomic_transitions {
            use std::collections::{BTreeMap, BTreeSet};

            use super::*;

            fn brute_force_matching_indices(
                inputs: &[InputPort<GuardTag>],
                place_tokens: &BTreeMap<PlaceId, Vec<GuardTag>>,
            ) -> Option<Vec<usize>> {
                fn dfs(
                    inputs: &[InputPort<GuardTag>],
                    place_tokens: &BTreeMap<PlaceId, Vec<GuardTag>>,
                    port_idx: usize,
                    used: &mut BTreeSet<(PlaceId, usize)>,
                    chosen: &mut Vec<usize>,
                ) -> bool {
                    let Some(port) = inputs.get(port_idx) else {
                        return true;
                    };
                    let place = port.place();
                    let tokens = place_tokens.get(&place).map_or(&[][..], Vec::as_slice);
                    for (token_idx, &tag) in tokens.iter().enumerate() {
                        if used.contains(&(place, token_idx)) {
                            continue;
                        }
                        if let Some(guard) = port.guard()
                            && tag != *guard
                        {
                            continue;
                        }
                        let _ = used.insert((place, token_idx));
                        chosen.push(token_idx);
                        if dfs(inputs, place_tokens, port_idx + 1, used, chosen) {
                            return true;
                        }
                        let _ = chosen.pop();
                        let _ = used.remove(&(place, token_idx));
                    }
                    false
                }

                let mut chosen = Vec::with_capacity(inputs.len());
                let mut used = BTreeSet::new();
                if dfs(inputs, place_tokens, 0, &mut used, &mut chosen) {
                    Some(chosen)
                } else {
                    None
                }
            }

            proptest! {
                #[test]
                fn matches_brute_force_lexicographically_smallest_selection(
                    raw_tokens in prop::collection::vec((1u16..=3, 1u16..=3), 0..=8),
                    raw_ports in prop::collection::vec((1u16..=3, prop::option::of(1u16..=3), any::<bool>()), 1..=5),
                ) {
                    let p_entry = PlaceId::const_new::<10>();
                    let p_exit = PlaceId::const_new::<11>();
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let p3 = PlaceId::const_new::<3>();
                    let t_target = TransitionId::const_new::<1>();
                    let ctx = ContextId::const_new::<1>();
                    let cap = CapabilityId::const_new::<1>();

                    let mut inputs = Vec::with_capacity(raw_ports.len());
                    for (raw_place, raw_guard, is_dep) in raw_ports {
                        let place = PlaceId::try_from_u16(raw_place);
                        prop_assert!(place.is_some());
                        if let Some(place) = place {
                            let guard = raw_guard.and_then(GuardTag::try_from_u16);
                            inputs.push(if is_dep {
                                InputPort::dependency(place, guard)
                            } else {
                                InputPort::control(place, guard)
                            });
                        }
                    }

                    let mut places = vec![p_entry, p_exit, p1, p2, p3];
                    let mut transitions = Vec::with_capacity(raw_tokens.len() + 5);
                    let target_tr = Transition::try_atomic(t_target, inputs.clone(), vec![p_exit], cap);
                    prop_assert!(target_tr.is_ok());
                    if let Ok(tr) = target_tr {
                        transitions.push(tr);
                    }
                    // Guard-99 structural edges keep p_entry -> {p1, p2, p3} -> p_exit connected in
                    // WorkflowNet without ever becoming enabled by generated tokens (tags 1..=3) or
                    // conflicting with `t_target`'s input guards.
                    let never_guard = Some(GuardTag::const_new::<99>());
                    if let Ok(tr) = Transition::try_atomic(
                        TransitionId::const_new::<90>(),
                        vec![InputPort::dependency(p_entry, never_guard)],
                        vec![p1, p2, p3, p_exit],
                        cap,
                    ) {
                        transitions.push(tr);
                    }
                    for (drain_idx, drain_p) in [(91u16, p1), (92, p2), (93, p3)] {
                        let used_by_target = inputs.iter().any(|port| port.place() == drain_p);
                        if !used_by_target
                            && let Some(tid) = TransitionId::try_from_u16(drain_idx)
                            && let Ok(tr) = Transition::try_atomic(
                                tid,
                                vec![InputPort::dependency(drain_p, never_guard)],
                                vec![p_exit],
                                cap,
                            )
                        {
                            transitions.push(tr);
                        }
                    }

                    let mut place_tokens: BTreeMap<PlaceId, Vec<GuardTag>> = BTreeMap::new();
                    let mut feeder_steps: Vec<(TransitionId, GuardTag)> = Vec::with_capacity(raw_tokens.len());
                    let token_count = raw_tokens.len();
                    for (idx, (raw_place, raw_tag)) in raw_tokens.into_iter().enumerate() {
                        let offset = u16::try_from(idx).ok();
                        let target_place = PlaceId::try_from_u16(raw_place);
                        let tag = GuardTag::try_from_u16(raw_tag);
                        let tid = offset.and_then(|o| TransitionId::try_from_u16(100 + o));
                        let in_place = if idx == 0 {
                            Some(p_entry)
                        } else {
                            offset.and_then(|o| PlaceId::try_from_u16(20 + o))
                        };
                        let next_place = if idx + 1 < token_count {
                            offset.and_then(|o| PlaceId::try_from_u16(21 + o))
                        } else {
                            None
                        };
                        if let Some(np) = next_place {
                            places.push(np);
                        }
                        if let (Some(tp), Some(tag), Some(tid), Some(in_p)) =
                            (target_place, tag, tid, in_place)
                        {
                            place_tokens.entry(tp).or_default().push(tag);
                            let mut outs = vec![tp];
                            if let Some(np) = next_place {
                                outs.push(np);
                            }
                            let feed_guard = if idx == 0 {
                                Some(GuardTag::const_new::<1>())
                            } else {
                                None
                            };
                            let tr = Transition::try_atomic(
                                tid,
                                vec![InputPort::dependency(in_p, feed_guard)],
                                outs,
                                cap,
                            );
                            prop_assert!(tr.is_ok());
                            if let Ok(tr) = tr {
                                transitions.push(tr);
                                feeder_steps.push((tid, tag));
                            }
                        }
                    }

                    let wf = PetriNet::try_new(places, transitions)
                        .ok()
                        .and_then(|net| WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok());
                    prop_assert!(wf.is_some());
                    if let Some(wf) = wf {
                        let mut state = ExecutionState::new();
                        let mut seq = 1u64;
                        let start_id = EventId::try_new(1, seq);
                        prop_assert!(start_id.is_ok());
                        if let Ok(eid) = start_id {
                            let started = state.apply(Proposal::new(
                                eid,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ctx,
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ));
                            prop_assert!(started.is_ok());
                        }

                        for (step_idx, (tid, tag)) in feeder_steps.into_iter().enumerate() {
                            let job = JobId::try_from_u64((step_idx + 1) as u64);
                            prop_assert!(job.is_some());
                            if let Some(job) = job {
                                for cmd in [
                                    Command::CreateJob {
                                        scope: ROOT_SCOPE_ID,
                                        job,
                                        transition: tid,
                                        selected_indices: vec![0],
                                    },
                                    Command::SubmitJob {
                                        job,
                                        deadline_epoch_ms: None,
                                        producer_descriptor_id: None,
                                    },
                                    Command::MarkRunning { job },
                                    Command::ReportSuccess {
                                        job,
                                        outcome: tag,
                                        output_context_id: ctx,
                                        proposed_expansion: None,
                                    },
                                ] {
                                    seq += 1;
                                    let eid = EventId::try_new(1, seq);
                                    prop_assert!(eid.is_ok());
                                    if let Ok(eid) = eid {
                                        prop_assert!(state.apply(Proposal::new(eid, cmd)).is_ok());
                                    }
                                }
                            }
                        }

                        let expected = brute_force_matching_indices(&inputs, &place_tokens);
                        let ready = state.view().ready_atomic_transitions();
                        match expected {
                            Some(expected_indices) => {
                                prop_assert_eq!(ready.len(), 1);
                                prop_assert_eq!(ready[0].transition, t_target);
                                prop_assert_eq!(&ready[0].selected_indices, &expected_indices);
                            }
                            None => {
                                prop_assert!(ready.is_empty());
                            }
                        }
                    }
                }
            }

            use symbiote_petri::FireError;

            proptest! {
            #[test]
            fn shared_place_matching_backtracks_and_rejects_invalid_selections(
                g_raw in 1u16..=32,
            ) {
                let checked = (|| -> Option<()> {
                    let g1 = GuardTag::try_from_u16(g_raw)?;
                    let g2 = GuardTag::try_from_u16(if g_raw == 1 { 2 } else { 1 })?;
                    let [p1, p2, p3, p4, p5, p6] = [
                        PlaceId::const_new::<1>(),
                        PlaceId::const_new::<2>(),
                        PlaceId::const_new::<3>(),
                        PlaceId::const_new::<4>(),
                        PlaceId::const_new::<5>(),
                        PlaceId::const_new::<6>(),
                    ];
                    let cap = CapabilityId::const_new::<1>();
                    let ctx = ContextId::const_new::<1>();
                    // 3 tokens on p2: [g1, g2, g1] against ports [None, None, Some(g2)] exercises
                    // slice_contains_usize == true AND available > needed == false/true in greedy match.
                    let wf = WorkflowNet::try_new(
                        PetriNet::try_new(
                            vec![p1, p2, p3, p4, p5, p6],
                            vec![
                                Transition::try_atomic(
                                    TransitionId::const_new::<1>(),
                                    vec![InputPort::dependency(p1, None)],
                                    vec![p3, p4, p5],
                                    cap,
                                )
                                .ok()?,
                                Transition::try_atomic(
                                    TransitionId::const_new::<2>(),
                                    vec![InputPort::dependency(p3, None)],
                                    vec![p2],
                                    cap,
                                )
                                .ok()?,
                                Transition::try_atomic(
                                    TransitionId::const_new::<3>(),
                                    vec![InputPort::dependency(p4, None)],
                                    vec![p2],
                                    cap,
                                )
                                .ok()?,
                                Transition::try_atomic(
                                    TransitionId::const_new::<5>(),
                                    vec![InputPort::dependency(p5, None)],
                                    vec![p2],
                                    cap,
                                )
                                .ok()?,
                                Transition::try_atomic(
                                    TransitionId::const_new::<4>(),
                                    vec![
                                        InputPort::dependency(p2, None),
                                        InputPort::control(p2, None),
                                        InputPort::control(p2, Some(g2)),
                                    ],
                                    vec![p6],
                                    cap,
                                )
                                .ok()?,
                            ],
                        )
                        .ok()?,
                        p1,
                        p6,
                        Vec::new(),
                    )
                    .ok()?;

                    let mut st = ExecutionState::new();
                    let mut seq = 1u64;
                    let step = |st: &mut ExecutionState, seq: &mut u64, cmd: Command| -> Option<()> {
                        let eid = EventId::try_new(1, *seq).ok()?;
                        *seq += 1;
                        drop(st.apply(Proposal::new(eid, cmd)).ok()?);
                        Some(())
                    };
                    step(
                        &mut st,
                        &mut seq,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    )?;
                    // Fork -> p3, p4, p5; run t2 (g1 at idx 0) and t3 (g2 at idx 1): only 2 tokens for 3 ports.
                    for (job, tr, out) in [
                        (JobId::const_new::<1>(), TransitionId::const_new::<1>(), g1),
                        (JobId::const_new::<2>(), TransitionId::const_new::<2>(), g1),
                        (JobId::const_new::<3>(), TransitionId::const_new::<3>(), g2),
                    ] {
                        step(
                            &mut st,
                            &mut seq,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: tr,
                                selected_indices: vec![0],
                            },
                        )?;
                        step(
                            &mut st,
                            &mut seq,
                            Command::SubmitJob {
                                job,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        )?;
                        step(&mut st, &mut seq, Command::MarkRunning { job })?;
                        step(
                            &mut st,
                            &mut seq,
                            Command::ReportSuccess {
                                job,
                                outcome: out,
                                output_context_id: ctx,
                                proposed_expansion: None,
                            },
                        )?;
                    }
                    assert!(
                        st.view()
                            .ready_atomic_transitions()
                            .iter()
                            .all(|r| r.transition != TransitionId::const_new::<4>())
                    );
                    // Run t5 (pushes g1 at idx 2 on p2): greedy picks [0, 2, 1] skipping g2 at idx 1!
                    let j4 = JobId::const_new::<4>();
                    step(
                        &mut st,
                        &mut seq,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j4,
                            transition: TransitionId::const_new::<5>(),
                            selected_indices: vec![0],
                        },
                    )?;
                    step(
                        &mut st,
                        &mut seq,
                        Command::SubmitJob {
                            job: j4,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )?;
                    step(&mut st, &mut seq, Command::MarkRunning { job: j4 })?;
                    step(
                        &mut st,
                        &mut seq,
                        Command::ReportSuccess {
                            job: j4,
                            outcome: g1,
                            output_context_id: ctx,
                            proposed_expansion: None,
                        },
                    )?;
                    let ready = st.view().ready_atomic_transitions();
                    assert_eq!(ready.len(), 1);
                    assert_eq!(ready[0].selected_indices, vec![0, 2, 1]);

                    // Exercise all 5 FireError variants through public CreateJob.
                    let t4 = TransitionId::const_new::<4>();
                    for (tr, indices, expected) in [
                        (
                            TransitionId::const_new::<99>(),
                            vec![0, 1, 2],
                            FireError::UnknownTransition(TransitionId::const_new::<99>()),
                        ),
                        (t4, vec![0], FireError::InputArityMismatch { expected: 3, actual: 1 }),
                        (
                            t4,
                            vec![0, 2, 9],
                            FireError::TokenIndexOutOfBounds { place: p2, index: 9, available: 3 },
                        ),
                        (
                            t4,
                            vec![0, 0, 1],
                            FireError::DuplicateTokenSelection { place: p2, index: 0 },
                        ),
                        (t4, vec![0, 1, 2], FireError::GuardMismatch { place: p2, port_index: 2 }),
                    ] {
                        let eid = EventId::try_new(2, seq).ok()?;
                        seq += 1;
                        assert_eq!(
                            st.apply(Proposal::new(
                                eid,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<9>(),
                                    transition: tr,
                                    selected_indices: indices,
                                },
                            )),
                            Err(Refusal::DomainRejected(KernelError::Petri(expected)))
                        );
                    }
                    Some(())
                })();
                prop_assert_eq!(checked, Some(()));
            }


            }
        }

        mod derive_composite_entry_input {
            use std::collections::BTreeSet;

            use symbiote_context::{Context, ContextStore};
            use symbiote_kernel::CompositeEntryInput;

            use super::*;

            proptest! {
                #[test]
                fn public_joins_preserve_first_seen_order_repeated_origins_empty_and_foreign_store(
                    seed_items in prop::collection::vec(1u32..=20, 0..=4),
                    branch_deltas in prop::collection::vec(prop::collection::vec(21u32..=200, 0..=5), 2..=5),
                    raw_port_order in prop::collection::vec(0usize..5, 2..=6),
                ) {
                    let branch_count = branch_deltas.len();
                    let port_order: Vec<usize> =
                        raw_port_order.into_iter().map(|b| b % branch_count).collect();
                    let tag = GuardTag::const_new::<1>();
                    let cap = CapabilityId::const_new::<1>();

                    let p_entry = PlaceId::const_new::<1>();
                    let p_exit = PlaceId::const_new::<2>();
                    let mut places = vec![p_entry, p_exit];
                    let mut fork_outputs = Vec::with_capacity(branch_count);
                    let mut join_places = Vec::with_capacity(branch_count);
                    for b in 0..branch_count {
                        let offset = u16::try_from(b).ok();
                        let bp = offset.and_then(|o| PlaceId::try_from_u16(10 + o));
                        let jp = offset.and_then(|o| PlaceId::try_from_u16(30 + o));
                        prop_assert!(bp.is_some() && jp.is_some());
                        if let (Some(bp), Some(jp)) = (bp, jp) {
                            places.push(bp);
                            places.push(jp);
                            fork_outputs.push(bp);
                            join_places.push(jp);
                        }
                    }

                    let mut transitions = Vec::new();
                    let t_fork = TransitionId::const_new::<1>();
                    let fork_tr = Transition::try_atomic(
                        t_fork,
                        vec![InputPort::dependency(p_entry, None)],
                        fork_outputs.clone(),
                        cap,
                    );
                    prop_assert!(fork_tr.is_ok());
                    if let Ok(tr) = fork_tr {
                        transitions.push(tr);
                    }

                    let mut branch_tids = Vec::with_capacity(branch_count);
                    for b in 0..branch_count {
                        let count = port_order.iter().filter(|&&idx| idx == b).count().max(1);
                        let tid = u16::try_from(b).ok().and_then(|o| TransitionId::try_from_u16(10 + o));
                        prop_assert!(tid.is_some());
                        if let Some(tid) = tid {
                            let tr = Transition::try_atomic(
                                tid,
                                vec![InputPort::dependency(fork_outputs[b], None)],
                                vec![join_places[b]; count],
                                cap,
                            );
                            prop_assert!(tr.is_ok());
                            if let Ok(tr) = tr {
                                transitions.push(tr);
                                branch_tids.push(tid);
                            }
                        }
                    }

                    let child = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p_entry, None)],
                        vec![p_exit],
                        CapabilityId::const_new::<2>(),
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p_entry, p_exit], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok());
                    let comp_inputs: Vec<InputPort<GuardTag>> = port_order
                        .iter()
                        .map(|&b| InputPort::dependency(join_places[b], None))
                        .collect();
                    let t_comp = TransitionId::const_new::<99>();
                    if let Some(child_wf) = child {
                        let comp_tr =
                            Transition::try_composite(t_comp, comp_inputs, vec![p_exit], child_wf);
                        prop_assert!(comp_tr.is_ok());
                        if let Ok(tr) = comp_tr {
                            transitions.push(tr);
                        }
                    }
                    // Guard-99 drain edges connect any branch not referenced by `port_order` to
                    // `p_exit` so `WorkflowNet::try_new` always succeeds while never firing them.
                    let never_guard = Some(GuardTag::const_new::<99>());
                    for (b, &jp) in join_places.iter().enumerate() {
                        if !port_order.contains(&b)
                            && let Some(tid) = u16::try_from(b)
                                .ok()
                                .and_then(|o| TransitionId::try_from_u16(50 + o))
                            && let Ok(tr) = Transition::try_atomic(
                                tid,
                                vec![InputPort::dependency(jp, never_guard)],
                                vec![p_exit],
                                cap,
                            )
                        {
                            transitions.push(tr);
                        }
                    }

                    let wf = PetriNet::try_new(places, transitions)
                        .ok()
                        .and_then(|net| WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok());
                    prop_assert!(wf.is_some());

                    let mut store = ContextStore::<u32>::new();
                    let seed_ctx_id = Context::try_new(seed_items.clone())
                        .ok()
                        .and_then(|c| store.intern(c).ok());
                    let mut branch_ctx_ids = Vec::with_capacity(branch_count);
                    for delta in &branch_deltas {
                        let mut items = seed_items.clone();
                        items.extend_from_slice(delta);
                        let cid = Context::try_new(items).ok().and_then(|c| store.intern(c).ok());
                        prop_assert!(cid.is_some());
                        if let Some(cid) = cid {
                            branch_ctx_ids.push(cid);
                        }
                    }

                    if let (Some(wf), Some(seed_id)) = (wf, seed_ctx_id) {
                        let mut state = ExecutionState::new();
                        let seq = 1u64;
                        if let Ok(eid) = EventId::try_new(1, seq) {
                            let started = state.apply_with_contexts(
                                Proposal::new(
                                    eid,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf,
                                        initial_context_id: seed_id,
                                        entry_outcome: tag,
                                        run_salt: None,
                                    },
                                ),
                                &store,
                            );
                            prop_assert!(started.is_ok());
                        }

                        let run_atomic = |st: &mut ExecutionState,
                                          producer: u16,
                                          base_seq: u64,
                                          job_raw: u64,
                                          tid: TransitionId,
                                          out_ctx: ContextId| {
                            let Some(job) = JobId::try_from_u64(job_raw) else {
                                return false;
                            };
                            for (off, cmd) in [
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job,
                                    transition: tid,
                                    selected_indices: vec![0],
                                },
                                Command::SubmitJob {
                                    job,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                                Command::MarkRunning { job },
                                Command::ReportSuccess {
                                    job,
                                    outcome: tag,
                                    output_context_id: out_ctx,
                                    proposed_expansion: None,
                                },
                            ]
                            .into_iter()
                            .enumerate()
                            {
                                let Ok(off_u64) = u64::try_from(off) else {
                                    return false;
                                };
                                let Ok(eid) = EventId::try_new(producer, base_seq + off_u64) else {
                                    return false;
                                };
                                if st.apply_with_contexts(Proposal::new(eid, cmd), &store).is_err() {
                                    return false;
                                }
                            }
                            true
                        };

                        prop_assert!(run_atomic(&mut state, 1, 2, 1, t_fork, seed_id));
                        // Distinct producers `(b + 2)` share the exact same sequence numbers `10..=13`.
                        for (b, (&tid, &cid)) in
                            branch_tids.iter().zip(branch_ctx_ids.iter()).enumerate()
                        {
                            let prod = u16::try_from(b + 2);
                            prop_assert!(prod.is_ok());
                            if let Ok(prod) = prod {
                                prop_assert!(run_atomic(
                                    &mut state,
                                    prod,
                                    10,
                                    (b + 2) as u64,
                                    tid,
                                    cid,
                                ));
                            }
                        }

                        let ready = state.view().ready_composite_entries();
                        prop_assert_eq!(ready.len(), 1);
                        prop_assert_eq!(ready[0].transition, t_comp);

                        let mut expected_items = seed_items.clone();
                        let mut seen_branches = BTreeSet::new();
                        for &b in &port_order {
                            if seen_branches.insert(b) {
                                expected_items.extend_from_slice(&branch_deltas[b]);
                            }
                        }
                        let expected_total = expected_items.len();
                        let expected_ctx = Context::try_new(expected_items);
                        prop_assert!(expected_ctx.is_ok());
                        if let Ok(expected_ctx) = expected_ctx {
                            let derived = state.view().derive_composite_entry_input(&ready[0], &store);
                            prop_assert_eq!(
                                derived.as_ref().map(|d| d.context.items().len()),
                                Ok(expected_total)
                            );
                            prop_assert_eq!(
                                derived,
                                Ok(CompositeEntryInput { context: expected_ctx, outcome: tag })
                            );
                        }

                        // Foreign store missing the interned contexts fails closed.
                        let foreign_store = ContextStore::<u32>::new();
                        let foreign_res =
                            state.view().derive_composite_entry_input(&ready[0], &foreign_store);
                        prop_assert_eq!(
                            foreign_res,
                            Err(KernelError::MissingContext(branch_ctx_ids[port_order[0]]))
                        );
                    }
                }

                #[test]
                fn mixed_valid_and_foreign_store_witnesses_in_both_orders_preserve_exact_items(
                    seed_items in prop::collection::vec(1u32..=20, 0..=4),
                    delta_l in prop::collection::vec(21u32..=100, 1..=4),
                    delta_r in prop::collection::vec(101u32..=200, 1..=4),
                    suffix_l in 500u32..=599,
                    suffix_r in 600u32..=699,
                ) {
                    let tag = GuardTag::const_new::<1>();
                    let cap = CapabilityId::const_new::<1>();
                    let [p1, p2, p3, p4, p5, p6] = [
                        PlaceId::const_new::<1>(),
                        PlaceId::const_new::<2>(),
                        PlaceId::const_new::<3>(),
                        PlaceId::const_new::<4>(),
                        PlaceId::const_new::<5>(),
                        PlaceId::const_new::<6>(),
                    ];
                    let dep = |p| InputPort::dependency(p, None);
                    let child = Transition::try_atomic(TransitionId::const_new::<1>(), vec![dep(p1)], vec![p2], cap)
                        .ok()
                        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                    let wf = child.and_then(|child_wf| {
                        let net = PetriNet::try_new(
                            vec![p1, p2, p3, p4, p5, p6],
                            vec![
                                Transition::try_atomic(TransitionId::const_new::<1>(), vec![dep(p1)], vec![p2, p3], cap).ok()?,
                                Transition::try_atomic(TransitionId::const_new::<2>(), vec![dep(p2)], vec![p4], cap).ok()?,
                                Transition::try_atomic(TransitionId::const_new::<3>(), vec![dep(p3)], vec![p5], cap).ok()?,
                                Transition::try_composite(
                                    TransitionId::const_new::<4>(),
                                    vec![dep(p4), dep(p5)],
                                    vec![p6],
                                    child_wf,
                                )
                                .ok()?,
                            ],
                        )
                        .ok()?;
                        WorkflowNet::try_new(net, p1, p6, Vec::new()).ok()
                    });
                    prop_assert!(wf.is_some());

                    let mut l_a = seed_items.clone();
                    l_a.extend_from_slice(&delta_l);
                    let mut r_a = seed_items.clone();
                    r_a.extend_from_slice(&delta_r);
                    let mut l_b = l_a.clone();
                    l_b.push(suffix_l);
                    let mut r_b = r_a.clone();
                    r_b.push(suffix_r);

                    let stores = (|| -> Option<_> {
                        let mut base_store = ContextStore::<u32>::new();
                        let c_root =
                            base_store.intern(Context::try_new(seed_items.clone()).ok()?).ok()?;
                        let mut store_a = base_store.clone();
                        let c_l = store_a.intern(Context::try_new(l_a).ok()?).ok()?;
                        let c_r = store_a.intern(Context::try_new(r_a).ok()?).ok()?;
                        let mut store_b = base_store.clone();
                        let c_l_b = store_b.intern(Context::try_new(l_b).ok()?).ok()?;
                        let c_r_b = store_b.intern(Context::try_new(r_b).ok()?).ok()?;
                        (c_l == c_l_b && c_r == c_r_b)
                            .then_some((base_store, store_a, store_b, c_root, c_l, c_r))
                    })();
                    prop_assert!(stores.is_some());
                    if let (Some(wf), Some((base_store, store_a, store_b, c_root, c_l, c_r))) =
                        (wf, stores)
                    {
                        let mut st = ExecutionState::new();
                        let apply_ev = |st: &mut ExecutionState,
                                        prod: u16,
                                        seq: u64,
                                        cmd: Command,
                                        store: &ContextStore<u32>| {
                            EventId::try_new(prod, seq)
                                .ok()
                                .and_then(|eid| st.apply_with_contexts(Proposal::new(eid, cmd), store).ok())
                                .is_some()
                        };
                        let started = apply_ev(
                            &mut st,
                            1,
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: c_root,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                            &base_store,
                        );
                        prop_assert!(started);
                        for (prod, base_seq, job, tr, out, store_ref) in [
                            (1u16, 2u64, JobId::const_new::<1>(), TransitionId::const_new::<1>(), c_root, &base_store),
                            (2, 10, JobId::const_new::<2>(), TransitionId::const_new::<2>(), c_l, &store_a),
                            (3, 10, JobId::const_new::<3>(), TransitionId::const_new::<3>(), c_r, &store_b),
                        ] {
                            for (off, cmd) in [
                                Command::CreateJob { scope: ROOT_SCOPE_ID, job, transition: tr, selected_indices: vec![0] },
                                Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
                                Command::MarkRunning { job },
                                Command::ReportSuccess { job, outcome: tag, output_context_id: out, proposed_expansion: None },
                            ]
                            .into_iter()
                            .enumerate()
                            {
                                prop_assert!(apply_ev(&mut st, prod, base_seq + off as u64, cmd, store_ref));
                            }
                        }
                        let ready = st.view().ready_composite_entries();
                        prop_assert_eq!(ready.len(), 1);
                        let mut exp_a = seed_items.clone();
                        exp_a.extend_from_slice(&delta_l);
                        exp_a.extend_from_slice(&delta_r);
                        let mut exp_b = seed_items;
                        exp_b.extend_from_slice(&delta_l);
                        exp_b.push(suffix_l);
                        exp_b.extend_from_slice(&delta_r);
                        exp_b.push(suffix_r);
                        let ctx_a = Context::try_new(exp_a);
                        let ctx_b = Context::try_new(exp_b);
                        prop_assert!(ctx_a.is_ok() && ctx_b.is_ok());
                        if let (Ok(ctx_a), Ok(ctx_b)) = (ctx_a, ctx_b) {
                            // Valid witness first, foreign witness second (store_a).
                            prop_assert_eq!(
                                st.view().derive_composite_entry_input(&ready[0], &store_a),
                                Ok(CompositeEntryInput { context: ctx_a, outcome: tag })
                            );
                            // Foreign witness first, valid witness second (store_b).
                            prop_assert_eq!(
                                st.view().derive_composite_entry_input(&ready[0], &store_b),
                                Ok(CompositeEntryInput { context: ctx_b, outcome: tag })
                            );
                        }
                    }
                }
            }
        }
    }
}

mod replay_depth {
    use symbiote_event_log::EventLog;

    use super::*;
    use symbiote_kernel::{Fact, KernelError};

    proptest! {
        #[test]
        fn rejects_substituted_accepted_event_with_inflated_causal_depth(
            extra_hops in 1usize..=5,
            session_raw in 1u64..=1_000,
        ) {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let wf = Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
            if let (Some(wf), Some(session), Ok(e1), Ok(e2), Ok(e3)) = (
                wf,
                SessionId::try_from_u64(session_raw),
                EventId::try_new(1, 1),
                EventId::try_new(1, 2),
                EventId::try_new(1, 3),
            ) {
                let job = JobId::const_new::<1>();
                let mut state = ExecutionState::new();
                let s1 = state.apply(Proposal::new(
                    e1,
                    Command::StartSession {
                        session,
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                    },
                ));
                let s2 = state.apply(Proposal::new(
                    e2,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: t1,
                        selected_indices: vec![0],
                    },
                ));
                let s3 = state.apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None }));
                prop_assert!(s1.is_ok() && s2.is_ok() && s3.is_ok());

                let valid = state.event_log().accepted();
                let mut alt: EventLog<Fact> = EventLog::new();
                let a1 = alt.admit(
                    Proposal::new(e1, valid[0].payload().clone()),
                    |_, _| Ok::<(), ()>(()),
                );
                prop_assert!(a1.is_ok());
                let mut prev = e1;
                for hop in 0..extra_hops {
                    if let Ok(hop_id) = EventId::try_new(2, (hop + 1) as u64) {
                        let admitted = alt.admit(
                            Proposal::new(
                                hop_id,
                                Fact::LateNotificationRecorded {
                                    job,
                                    detail: "hop".to_owned(),
                                    causes: vec![prev],
                                },
                            ),
                            |_, _| Ok::<(), ()>(()),
                        );
                        prop_assert!(admitted.is_ok());
                        prev = hop_id;
                    }
                }
                let a2 = alt.admit(
                    Proposal::new(
                        e2,
                        Fact::LateNotificationRecorded {
                            job,
                            detail: "deep-create".to_owned(),
                            causes: vec![prev],
                        },
                    ),
                    |_, _| Ok::<(), ()>(()),
                );
                prop_assert!(a2.is_ok());
                let tampered = alt.admit(
                    Proposal::new(e3, valid[2].payload().clone()),
                    |_, _| Ok::<(), ()>(()),
                );
                if let Ok(tampered_submit) = tampered {
                    prop_assert_ne!(tampered_submit.depth(), valid[2].depth());
                    let history = [valid[0].clone(), valid[1].clone(), tampered_submit];
                    prop_assert_eq!(
                        ExecutionState::replay(&history),
                        Err(KernelError::ReplayLogMismatch(e3))
                    );
                }
            }
        }

        #[test]
        fn replay_with_max_events_enforces_and_preserves_capacity(
            max_events in 1usize..=8,
            session_raw in 1u64..=1_000,
        ) {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let wf = Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
            if let (Some(wf), Some(session), Ok(e1), Ok(e2), Ok(e3), Some(build_cap), Some(replay_cap)) = (
                wf,
                SessionId::try_from_u64(session_raw),
                EventId::try_new(1, 1),
                EventId::try_new(1, 2),
                EventId::try_new(1, 3),
                symbiote_event_log::EventCapacity::try_from_usize(max_events.max(3)),
                symbiote_event_log::EventCapacity::try_from_usize(max_events),
            ) {
                let job = JobId::const_new::<1>();
                let mut state = ExecutionState::with_max_events(build_cap);
                let s1 = state.apply(Proposal::new(
                    e1,
                    Command::StartSession {
                        session,
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                    },
                ));
                let s2 = state.apply(Proposal::new(
                    e2,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: t1,
                        selected_indices: vec![0],
                    },
                ));
                let s3 = state.apply(Proposal::new(e3, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None }));
                prop_assert!(s1.is_ok() && s2.is_ok() && s3.is_ok());

                let events = state.event_log().accepted();
                let replayed = ExecutionState::replay_with_max_events(events, replay_cap);
                if max_events < events.len() {
                    let expected_fail_id = events[max_events].id();
                    prop_assert_eq!(replayed, Err(KernelError::ReplayLogMismatch(expected_fail_id)));
                } else {
                    prop_assert_eq!(replayed.as_ref().map(|s| s.event_log().max_events()), Ok(replay_cap));
                    prop_assert_eq!(replayed, Ok(state));
                }
            }
        }
    }

    proptest! {
        #[test]
        fn submit_job_preserves_arbitrary_producer_descriptor_id_across_replay(
            raw_digest in prop::option::of("[0-9a-f]{32}")
        ) {
            let digest = raw_digest
                .and_then(|raw| symbiote_kernel::ArtifactDigest::try_new(raw).ok());
            if let (Ok(e1), Ok(e2), Ok(e3)) = (
                EventId::try_new(1, 1),
                EventId::try_new(1, 2),
                EventId::try_new(1, 3),
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let Ok(tr) = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                ) else {
                    return Ok(());
                };
                let Ok(net) = PetriNet::try_new(vec![p1, p2], vec![tr]) else {
                    return Ok(());
                };
                let Ok(wf) = WorkflowNet::try_new(net, p1, p2, vec![]) else {
                    return Ok(());
                };
                let job = JobId::const_new::<1>();
                let mut state = ExecutionState::new();
                let s1 = state.apply(Proposal::new(
                    e1,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ));
                let s2 = state.apply(Proposal::new(
                    e2,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: t1,
                        selected_indices: vec![0],
                    },
                ));
                prop_assert!(s1.is_ok() && s2.is_ok());
                let submitted = state.apply(Proposal::new(
                    e3,
                    Command::SubmitJob {
                        job,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: digest.clone(),
                    },
                ));
                prop_assert!(submitted.is_ok());
                prop_assert_eq!(
                    state.view().job(job).and_then(|rec| rec.producer_descriptor_id.clone()),
                    digest.clone()
                );
                let replayed = ExecutionState::replay(state.event_log().accepted());
                prop_assert_eq!(replayed.as_ref().ok(), Some(&state));
                prop_assert_eq!(
                    replayed
                        .ok()
                        .and_then(|s| s.view().job(job).and_then(|rec| rec.producer_descriptor_id.clone())),
                    digest
                );
            }
        }
    }

    mod multi_session_reverse_lookup {
        use super::*;

        proptest! {
            #[test]
            fn maintains_total_context_to_session_lookup_and_replay_confluence(
                session_count in 2usize..=5,
                cancel_last in any::<bool>(),
            ) {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![t1]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let g = GuardTag::const_new::<1>();
                    let mut state = ExecutionState::new();
                    let mut seq = 0u64;
                    let mut next_ev = || -> Option<EventId> {
                        seq += 1;
                        EventId::try_new(1, seq).ok()
                    };

                    for idx in 1..=session_count {
                        let sid = SessionId::try_from_u64(u64::try_from(idx).ok()?)?;
                        let cid = ContextId::try_from_u64(u64::try_from(idx).ok()?)?;
                        drop(
                            state
                                .apply(Proposal::new(
                                    next_ev()?,
                                    Command::StartSession {
                                        session: sid,
                                        workflow: wf.clone(),
                                        initial_context_id: cid,
                                        entry_outcome: g,
                                        run_salt: None,
                                    },
                                ))
                                .ok()?,
                        );
                    }
                    if cancel_last {
                        let last = SessionId::try_from_u64(u64::try_from(session_count).ok()?)?;
                        drop(
                            state
                                .apply(Proposal::new(
                                    next_ev()?,
                                    Command::CancelSession { session: last },
                                ))
                                .ok()?,
                        );
                    }

                    let view = state.view();
                    assert_eq!(view.sessions().len(), session_count);
                    for idx in 1..=session_count {
                        let sid = SessionId::try_from_u64(u64::try_from(idx).ok()?)?;
                        let cid = ContextId::try_from_u64(u64::try_from(idx).ok()?)?;
                        assert_eq!(view.session_for_context(cid), Some(sid));
                        assert_eq!(view.session_head(sid), Some(cid));
                        assert_eq!(view.session_head_for_context(cid), Some((sid, cid)));
                    }

                    // Reorder independent StartSession(2..=N) events and verify exact confluence.
                    let accepted = state.event_log().accepted();
                    let mut reordered = vec![accepted[0].clone()];
                    let tail_start = if cancel_last { accepted.len() - 1 } else { accepted.len() };
                    for ev in accepted[1..tail_start].iter().rev() {
                        reordered.push(ev.clone());
                    }
                    if cancel_last {
                        reordered.push(accepted[accepted.len() - 1].clone());
                    }
                    let replayed = ExecutionState::replay(&reordered).ok()?;
                    assert_eq!(replayed.view().sessions(), state.view().sessions());
                    assert_eq!(replayed.view().context_owners(), state.view().context_owners());
                    Some(())
                })();
                prop_assert_eq!(checked, Some(()));
            }
        }
    }
}

mod full_state_machine_invariants {
    use symbiote_context::{Context, ContextStore, MAX_CONTEXT_ITEMS};
    use symbiote_event_log::{EventCapacity, EventId, Proposal, Refusal};
    use symbiote_petri::{
        FireError, GuardTag, InputPort, PetriNet, PlaceId, PortKind, Transition, TransitionId,
        WorkflowNet,
    };

    use super::*;
    use symbiote_kernel::{
        ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, CoordinatorSteeringState,
        EpochMillis, FailureKind, INITIAL_REVISION_ID, JobId, JobPhase, KernelToken,
        MAX_LATE_NOTIFICATIONS_PER_JOB, MAX_PENDING_STEERING_GUIDANCE, MAX_RETRY_EVIDENCE_PER_JOB,
        ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, RevisionId, ScopeInstanceId,
        ScopeOutputState, SessionId, SessionRunSalt, SessionStatus, SpliceAdmissibility,
        SteeringGuidance,
    };
    use symbiote_kernel::{Command, Fact, KernelError, ReadyTransition};

    fn apply_with_persist_mode<
        Item: Clone + Eq + core::hash::Hash + symbiote_context::ContextItemBytes,
    >(
        state: &mut ExecutionState,
        proposal: Proposal<Command>,
        contexts: Option<&ContextStore<Item>>,
        fail_persist: bool,
    ) -> Result<Result<symbiote_event_log::Accepted<Fact>, Refusal<KernelError>>, ()> {
        let persist = |_: Result<
            &symbiote_event_log::Accepted<Fact>,
            (EventId, &Refusal<KernelError>),
        >| { if fail_persist { Err(()) } else { Ok(()) } };
        if let Some(store) = contexts {
            state.apply_with_contexts_and_persist(proposal, store, persist)
        } else {
            state.apply_with_persist(proposal, persist)
        }
    }

    proptest! {
        #[test]
        fn job_lifecycle_retry_cancel_and_late_notifications_preserve_atomicity_and_replay(
            session_raw in 1u64..=1000,
            job_raw in 1u64..=1000,
            witness_raw in 1u64..=1000,
            deadline_ms in 100u64..=100_000,
            failure_idx in 0usize..4,
            use_policy_witness in any::<bool>(),
            use_salt in any::<bool>(),
        ) {
            let checked = (|| -> Option<()> {
                let wf = atomic_wf(1)?;
                let session = SessionId::try_from_u64(session_raw)?;
                let j1 = JobId::try_from_u64(job_raw)?;
                let j2 = JobId::try_from_u64(job_raw + 1)?;
                let unknown_job = JobId::try_from_u64(job_raw + 999)?;
                let ctx1 = ContextId::const_new::<1>();
                let g1 = GuardTag::const_new::<1>();
                let witness = RetryWitnessId::try_from_u64(witness_raw)?;
                let run_salt = if use_salt {
                    core::num::NonZeroU64::new(session_raw)
                        .and_then(|nz| SessionRunSalt::try_new(nz).ok())
                } else {
                    None
                };

                let mut seq = 0u64;
                let mut next_ev = || -> Option<EventId> {
                    seq += 1;
                    EventId::try_new(1, seq).ok()
                };

                let mut state = ExecutionState::default();
                assert_eq!(state, ExecutionState::new());
                assert_eq!(state.view().session_id(), None);
                assert_eq!(state.view().run_salt(), None);
                assert_eq!(state.view().session_late_notification_count().as_u16(), 0);
                assert_eq!(state.view().root_exit_tokens(), Vec::new());
                assert_eq!(state.view().scope_output_state(ROOT_SCOPE_ID), None);

                // StartSession.
                let start_ev = next_ev()?;
                assert!(
                    state
                        .apply(Proposal::new(
                            start_ev,
                            Command::StartSession {
                                session,
                                workflow: wf,
                                initial_context_id: ctx1,
                                entry_outcome: g1,
                                run_salt,
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().run_salt(), run_salt);
                assert_eq!(state.view().scope_output_state(ROOT_SCOPE_ID), Some(ScopeOutputState::Pending));

                // CreateJob j1 -> SubmitJob (with deadline + digest) -> MarkRunning.
                let t1 = TransitionId::const_new::<1>();
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().created_jobs().len(), 1);
                assert_eq!(state.view().submittable_created_jobs().len(), 1);
                assert_eq!(state.view().session_created_jobs(session).len(), 1);
                assert_eq!(state.view().session_open_jobs(session), vec![j1]);
                assert_eq!(state.view().session_admission_count(session), 0);

                // Premature MarkRunning/MarkInDoubt/ReconcileRunning/RecordRetryEvidence/RetryJob/
                // RequestCancel/AcknowledgeCancel/RecordLateNotification rejections on Created job.
                let bogus_ev = EventId::try_new(9, 9).ok()?;
                let evidence = if use_policy_witness {
                    RetrySafetyEvidence::explicit_policy(witness)
                } else {
                    RetrySafetyEvidence::typed_semantics(witness)
                };
                for bad_cmd in [
                    Command::MarkRunning { job: unknown_job },
                    Command::MarkRunning { job: j1 },
                    Command::MarkInDoubt { job: j1 },
                    Command::ReconcileRunning { job: j1 },
                    Command::RecordRetryEvidence { job: unknown_job, evidence },
                    Command::RecordRetryEvidence { job: j1, evidence },
                    Command::RetryJob { superseded: unknown_job, replacement: j2, evidence_event: bogus_ev },
                    Command::RetryJob { superseded: j1, replacement: j2, evidence_event: bogus_ev },
                    Command::RequestCancel { job: unknown_job },
                    Command::RequestCancel { job: j1 },
                    Command::AcknowledgeCancel { job: unknown_job, cancel_event: bogus_ev },
                    Command::AcknowledgeCancel { job: j1, cancel_event: bogus_ev },
                    Command::RecordLateNotification { job: unknown_job, detail: "late".to_owned() },
                    Command::RecordLateNotification { job: j1, detail: "late".to_owned() },
                    Command::ReportFailure { job: unknown_job, reason: FailureKind::TimedOut },
                ] {
                    let before_jobs = state.view().job(j1).cloned();
                    assert!(matches!(
                        state.apply(Proposal::new(next_ev()?, bad_cmd)),
                        Err(Refusal::DomainRejected(_))
                    ));
                    assert_eq!(state.view().job(j1).cloned(), before_jobs);
                }

                let digest = ArtifactDigest::sha256_from_bytes(b"worker-desc").ok()?;
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: Some(EpochMillis::from_millis(deadline_ms)),
                                producer_descriptor_id: Some(digest),
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().session_admission_count(session), 1);

                // MarkRunning -> MarkInDoubt -> ReconcileRunning -> MarkInDoubt.
                assert!(state.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j1 })).is_ok());
                assert!(state.apply(Proposal::new(next_ev()?, Command::MarkInDoubt { job: j1 })).is_ok());

                // Record retry evidence in first doubt, then reconcile back to Running (stale evidence).
                let stale_ev_id = next_ev()?;
                assert!(
                    state
                        .apply(Proposal::new(
                            stale_ev_id,
                            Command::RecordRetryEvidence { job: j1, evidence },
                        ))
                        .is_ok()
                );
                assert_eq!(
                    state.view().retry_evidence_count(j1).map(symbiote_kernel::RetryEvidenceCount::as_u8),
                    Some(1)
                );
                assert_eq!(state.view().retry_evidence(j1, stale_ev_id), Some(&evidence));
                assert_eq!(state.view().retry_evidence(j2, stale_ev_id), None);
                assert_eq!(state.view().retry_evidence(j1, start_ev), None);
                assert_eq!(state.view().current_retry_evidence(j1), &[stale_ev_id]);

                assert!(state.apply(Proposal::new(next_ev()?, Command::ReconcileRunning { job: j1 })).is_ok());
                assert_eq!(state.view().current_retry_evidence(j1), &[]);

                // Second doubt: stale evidence rejected; fresh evidence accepted; RetryJob succeeds.
                assert!(state.apply(Proposal::new(next_ev()?, Command::MarkInDoubt { job: j1 })).is_ok());
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::RetryJob { superseded: j1, replacement: j2, evidence_event: stale_ev_id },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));

                let fresh_ev_id = next_ev()?;
                assert!(
                    state
                        .apply(Proposal::new(
                            fresh_ev_id,
                            Command::RecordRetryEvidence { job: j1, evidence },
                        ))
                        .is_ok()
                );
                // Duplicate replacement JobId (j1) rejected.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::RetryJob { superseded: j1, replacement: j1, evidence_event: fresh_ev_id },
                    )),
                    Err(Refusal::DomainRejected(KernelError::DuplicateJob(_)))
                ));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::RetryJob { superseded: j1, replacement: j2, evidence_event: fresh_ev_id },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Retried));
                assert_eq!(state.view().job(j2).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Created));

                // Late notification on Retried j1 succeeds and updates bounded counts.
                let late_ev = next_ev()?;
                assert!(
                    state
                        .apply(Proposal::new(
                            late_ev,
                            Command::RecordLateNotification {
                                job: j1,
                                detail: "late-worker-reply".to_owned(),
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().late_notifications(j1), &[late_ev]);
                assert_eq!(
                    state.view().late_notification_count(j1).map(symbiote_kernel::LateNotificationCount::as_u8),
                    Some(1)
                );
                assert_eq!(state.view().session_late_notification_count().as_u16(), 1);
                assert_eq!(
                    state
                        .view()
                        .session_late_notification_count_for(session)
                        .map(symbiote_kernel::SessionLateNotificationCount::as_u16),
                    Some(1)
                );

                // Drive replacement j2 through Submit -> RequestCancel -> MarkRunning -> AcknowledgeCancel -> ReportFailure.
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::SubmitJob {
                                job: j2,
                                deadline_epoch_ms: Some(EpochMillis::from_millis(deadline_ms)),
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                // AcknowledgeCancel before RequestCancel fails.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::AcknowledgeCancel { job: j2, cancel_event: bogus_ev },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));

                let cancel_ev = next_ev()?;
                assert!(state.apply(Proposal::new(cancel_ev, Command::RequestCancel { job: j2 })).is_ok());
                assert_eq!(state.view().cancel_requested_event(j2), Some(cancel_ev));
                // Duplicate RequestCancel rejected.
                assert!(matches!(
                    state.apply(Proposal::new(next_ev()?, Command::RequestCancel { job: j2 })),
                    Err(Refusal::DomainRejected(KernelError::CancelAlreadyRequested(_)))
                ));
                assert!(state.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j2 })).is_ok());
                // Mismatched cancel_event rejected.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::AcknowledgeCancel { job: j2, cancel_event: bogus_ev },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CancelRequestMismatch { .. }))
                ));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::AcknowledgeCancel { job: j2, cancel_event: cancel_ev },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().job(j2).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::CancelObserved));

                let failure_kinds = [
                    FailureKind::CapabilityError,
                    FailureKind::ValidationRejected,
                    FailureKind::TimedOut,
                    FailureKind::Cancelled,
                ];
                let reason = failure_kinds[failure_idx];
                let fail_res = state.apply(Proposal::new(
                    next_ev()?,
                    Command::ReportFailure { job: j2, reason },
                ));
                if matches!(reason, FailureKind::Cancelled | FailureKind::TimedOut) {
                    assert!(fail_res.is_ok());
                    let expected_phase = if reason == FailureKind::Cancelled {
                        JobPhase::Cancelled
                    } else {
                        JobPhase::Failed
                    };
                    assert_eq!(state.view().job(j2).map(symbiote_kernel::JobRecord::phase), Some(expected_phase));
                } else {
                    assert!(matches!(
                        fail_res,
                        Err(Refusal::DomainRejected(KernelError::InvalidObservedCancelFailure { .. }))
                    ));
                    assert!(
                        state
                            .apply(Proposal::new(
                                next_ev()?,
                                Command::ReportFailure { job: j2, reason: FailureKind::TimedOut },
                            ))
                            .is_ok()
                    );
                    assert_eq!(state.view().job(j2).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Failed));
                }
                // Failure on already-terminal job fails closed.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::ReportFailure { job: j2, reason: FailureKind::TimedOut },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                // Late notification on Failed/Cancelled job succeeds.
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::RecordLateNotification { job: j2, detail: "after-term".to_owned() },
                        ))
                        .is_ok()
                );

                // Full replay of accepted events reproduces exact jobs, sessions, and idempotence.
                let replayed_res = ExecutionState::replay(state.event_log().accepted());
                assert!(replayed_res.is_ok(), "replayed failed: {replayed_res:?}");
                let replayed = replayed_res.ok()?;
                assert_eq!(replayed.event_log().accepted(), state.event_log().accepted());
                assert_eq!(replayed.view().job(j1), state.view().job(j1));
                assert_eq!(replayed.view().job(j2), state.view().job(j2));
                assert_eq!(
                    replayed.view().late_notifications(j2),
                    state.view().late_notifications(j2)
                );
                assert_eq!(ExecutionState::replay(replayed.event_log().accepted()).ok()?, replayed);
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn composite_scopes_continuations_and_splices_preserve_view_and_replay_invariants(
            use_reject_entry in any::<bool>(),
            use_reject_splice in any::<bool>(),
            reason_idx in 0usize..2,
        ) {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let t1 = TransitionId::const_new::<1>();
                let t2 = TransitionId::const_new::<2>();
                let t3 = TransitionId::const_new::<3>();
                let g1 = GuardTag::const_new::<1>();
                let g2 = GuardTag::const_new::<2>();
                let cap1 = CapabilityId::const_new::<1>();

                // Child workflow for composite: p1 ->(t1)-> p2.
                let child_wf = atomic_wf(2)?;

                // Parent workflow:
                // p1 ->(t1, atomic, g1)-> p2 ->(t2, composite, None)-> p3
                // p1 ->(t3, atomic, g2)-> p3  (guarded branch so unmatched guard can be tested on p1)
                let tr_atom = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, Some(g1))],
                    vec![p2],
                    cap1,
                )
                .ok()?;
                let tr_comp = Transition::try_composite(
                    t2,
                    vec![InputPort::dependency(p2, None)],
                    vec![p3],
                    child_wf.clone(),
                )
                .ok()?;
                let tr_alt = Transition::try_atomic(
                    t3,
                    vec![InputPort::dependency(p1, Some(g2))],
                    vec![p3],
                    cap1,
                )
                .ok()?;
                let parent_net =
                    PetriNet::try_new(vec![p1, p2, p3], vec![tr_atom, tr_comp, tr_alt]).ok()?;
                let parent_wf = WorkflowNet::try_new(parent_net, p1, p3, Vec::new()).ok()?;

                let mut seq = 0u64;
                let mut next_ev = || -> Option<EventId> {
                    seq += 1;
                    EventId::try_new(1, seq).ok()
                };

                let mut store = ContextStore::<u32>::new();
                let ctx1 = store.intern(Context::try_new(vec![1u32]).ok()?).ok()?;
                let ctx2 = store.intern(Context::try_new(vec![1u32, 2u32]).ok()?).ok()?;
                let ctx3 = store.intern(Context::try_new(vec![1u32, 2u32, 3u32]).ok()?).ok()?;
                let s1 = SessionId::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                let child_scope = ScopeInstanceId::const_new::<2>();
                let missing_scope = ScopeInstanceId::const_new::<99>();

                let mut state = ExecutionState::new();
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next_ev()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: parent_wf,
                                    initial_context_id: ctx1,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );

                // CreateJob t1 -> Submit -> Running -> ReportSuccess proposing child_wf expansion.
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next_ev()?,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: j1,
                                    transition: t1,
                                    selected_indices: vec![0],
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
                        ))
                        .is_ok()
                );
                assert!(state.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j1 })).is_ok());

                let succ_ev = next_ev()?;
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                succ_ev,
                                Command::ReportSuccess {
                                    job: j1,
                                    outcome: g1,
                                    output_context_id: ctx2,
                                    proposed_expansion: Some(child_wf.clone()),
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );

                assert_eq!(state.view().pending_expansions(), vec![(ROOT_SCOPE_ID, succ_ev)]);
                assert_eq!(
                    state.view().pending_splice_admissibility(ROOT_SCOPE_ID, succ_ev),
                    Some(SpliceAdmissibility::Admissible)
                );
                assert_eq!(state.view().pending_splice_admissibility(missing_scope, succ_ev), None);
                assert_eq!(
                    state.view().pending_splice_admissibility(ROOT_SCOPE_ID, EventId::try_new(9, 9).ok()?),
                    None
                );
                assert!(state.view().session_has_ready_work(s1));
                assert!(!state.view().is_all_scopes_drained());

                if use_reject_splice {
                    // RejectSplice rejection edges: unknown scope, unknown event.
                    assert!(matches!(
                        state.apply(Proposal::new(
                            next_ev()?,
                            Command::RejectSplice { scope: missing_scope, source_result_event: succ_ev },
                        )),
                        Err(Refusal::DomainRejected(KernelError::UnknownScope(_)))
                    ));
                    assert!(matches!(
                        state.apply(Proposal::new(
                            next_ev()?,
                            Command::RejectSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: EventId::try_new(9, 9).ok()?,
                            },
                        )),
                        Err(Refusal::DomainRejected(_))
                    ));
                    // RejectSplice refuses an admissible splice with SpliceStillAdmissible.
                    assert!(matches!(
                        state.apply(Proposal::new(
                            next_ev()?,
                            Command::RejectSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: succ_ev,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::SpliceStillAdmissible { .. }))
                    ));
                    assert_eq!(state.view().pending_expansions().len(), 1);
                } else {
                    let rev2 = RevisionId::const_new::<2>();
                    assert!(
                        state
                            .apply(Proposal::new(
                                next_ev()?,
                                Command::AdmitSplice {
                                    scope: ROOT_SCOPE_ID,
                                    source_result_event: succ_ev,
                                    new_revision: rev2,
                                },
                            ))
                            .is_ok()
                    );
                    assert_eq!(state.view().scope_revision(ROOT_SCOPE_ID), Some(rev2));
                    assert_eq!(state.view().highest_revision(), rev2);
                    // Fire the spliced child transition to move token to p2.
                    let ready_atom = state.view().ready_atomic_transitions();
                    assert_eq!(ready_atom.len(), 1);
                    let splice_t = ready_atom[0].transition;
                    assert!(
                        state
                            .apply(Proposal::new(
                                next_ev()?,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: j2,
                                    transition: splice_t,
                                    selected_indices: vec![0],
                                },
                            ))
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply(Proposal::new(
                                next_ev()?,
                                Command::SubmitJob { job: j2, deadline_epoch_ms: None, producer_descriptor_id: None },
                            ))
                            .is_ok()
                    );
                    assert!(state.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j2 })).is_ok());
                    assert!(
                        state
                            .apply(Proposal::new(
                                next_ev()?,
                                Command::ReportSuccess {
                                    job: j2,
                                    outcome: g1,
                                    output_context_id: ctx3,
                                    proposed_expansion: None,
                                },
                            ))
                            .is_ok()
                    );

                    // Now p2 holds a token ready for composite transition t2!
                    let ready_comps = state.view().ready_composite_entries();
                    assert_eq!(ready_comps.len(), 1);
                    let derived = state.view().derive_composite_entry_input(&ready_comps[0], &store).ok()?;
                    assert_eq!(derived.context.items(), &[1u32, 2u32, 3u32]);
                    // Error edges on derive_composite_entry_input: unknown scope & atomic transition.
                    let bad_scope_ready = ReadyTransition {
                        session_id: s1,
                        scope: missing_scope,
                        revision: INITIAL_REVISION_ID,
                        transition: t2,
                        selected_indices: vec![0],
                    };
                    assert!(matches!(
                        state.view().derive_composite_entry_input(&bad_scope_ready, &store),
                        Err(KernelError::UnknownScope(_))
                    ));

                    // RejectCompositeEntry rejection on atomic transition & unknown scope.
                    let reject_reason = if reason_idx == 0 {
                        CompositeEntryRejectionReason::ContextLimitExceeded
                    } else {
                        CompositeEntryRejectionReason::RecordTooLarge
                    };
                    assert!(matches!(
                        state.apply(Proposal::new(
                            next_ev()?,
                            Command::RejectCompositeEntry {
                                parent_scope: missing_scope,
                                transition: t2,
                                selected_indices: vec![0],
                                reason: reject_reason,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::UnknownScope(_)))
                    ));
                    assert!(matches!(
                        state.apply(Proposal::new(
                            next_ev()?,
                            Command::RejectCompositeEntry {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: t1,
                                selected_indices: vec![0],
                                reason: reject_reason,
                            },
                        )),
                        Err(Refusal::DomainRejected(_))
                    ));

                    if use_reject_entry {
                        if reject_reason == CompositeEntryRejectionReason::ContextLimitExceeded {
                            // Single-dependency composite cannot exceed join item limit -> still admissible.
                            assert!(matches!(
                                state.apply(Proposal::new(
                                    next_ev()?,
                                    Command::RejectCompositeEntry {
                                        parent_scope: ROOT_SCOPE_ID,
                                        transition: t2,
                                        selected_indices: vec![0],
                                        reason: reject_reason,
                                    },
                                )),
                                Err(Refusal::DomainRejected(
                                    KernelError::CompositeEntryStillAdmissible { .. }
                                ))
                            ));
                        } else {
                            assert!(
                                state
                                    .apply(Proposal::new(
                                        next_ev()?,
                                        Command::RejectCompositeEntry {
                                            parent_scope: ROOT_SCOPE_ID,
                                            transition: t2,
                                            selected_indices: vec![0],
                                            reason: reject_reason,
                                        },
                                    ))
                                    .is_ok()
                            );
                        }
                    } else {
                        // EnterComposite -> run child job -> ExitComposite.
                        assert!(
                            state
                                .apply_with_contexts(
                                    Proposal::new(
                                        next_ev()?,
                                        Command::EnterComposite {
                                            parent_scope: ROOT_SCOPE_ID,
                                            child_scope,
                                            transition: t2,
                                            selected_indices: vec![0],
                                            entry_context_id: ctx3,
                                        },
                                    ),
                                    &store,
                                )
                                .is_ok()
                        );
                        assert_eq!(
                            state.view().scope_output_state(child_scope),
                            Some(ScopeOutputState::Pending)
                        );
                        assert!(state.view().scope_workflow(child_scope).is_some());
                        assert!(state.view().scope_marking(child_scope).is_some());
                        // ExitComposite rejection edges: root scope, unknown scope, empty exit place.
                        assert!(matches!(
                            state.apply(Proposal::new(
                                next_ev()?,
                                Command::ExitComposite { child_scope: ROOT_SCOPE_ID, exit_token_index: 0 },
                            )),
                            Err(Refusal::DomainRejected(KernelError::CannotExitRootScope))
                        ));
                        assert!(matches!(
                            state.apply(Proposal::new(
                                next_ev()?,
                                Command::ExitComposite { child_scope: missing_scope, exit_token_index: 0 },
                            )),
                            Err(Refusal::DomainRejected(KernelError::UnknownScope(_)))
                        ));
                        assert!(matches!(
                            state.apply(Proposal::new(
                                next_ev()?,
                                Command::ExitComposite { child_scope, exit_token_index: 0 },
                            )),
                            Err(Refusal::DomainRejected(_))
                        ));

                        // Run child job j3 to exit place.
                        assert!(
                            state
                                .apply(Proposal::new(
                                    next_ev()?,
                                    Command::CreateJob {
                                        scope: child_scope,
                                        job: j3,
                                        transition: t1,
                                        selected_indices: vec![0],
                                    },
                                ))
                                .is_ok()
                        );
                        assert!(
                            state
                                .apply(Proposal::new(
                                    next_ev()?,
                                    Command::SubmitJob { job: j3, deadline_epoch_ms: None, producer_descriptor_id: None },
                                ))
                                .is_ok()
                        );
                        assert!(state.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j3 })).is_ok());
                        assert!(
                            state
                                .apply(Proposal::new(
                                    next_ev()?,
                                    Command::ReportSuccess {
                                        job: j3,
                                        outcome: g1,
                                        output_context_id: ctx3,
                                        proposed_expansion: None,
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(state.view().ready_composite_exits(), vec![(child_scope, 0)]);
                        assert!(state.view().session_has_ready_work(s1));

                        // ExitComposite succeeds; second attempt fails with OutputAlreadyReturned.
                        assert!(
                            state
                                .apply(Proposal::new(
                                    next_ev()?,
                                    Command::ExitComposite { child_scope, exit_token_index: 0 },
                                ))
                                .is_ok()
                        );
                        assert_eq!(
                            state.view().scope_output_state(child_scope),
                            Some(ScopeOutputState::Returned)
                        );
                        assert_eq!(
                            state.view().scope_output_state(ROOT_SCOPE_ID),
                            Some(ScopeOutputState::Returned)
                        );
                        assert!(state.view().is_all_scopes_drained());
                        assert_ne!(state.view().scope_rollup().len(), 0);
                        assert!(matches!(
                            state.apply(Proposal::new(
                                next_ev()?,
                                Command::ExitComposite { child_scope, exit_token_index: 0 },
                            )),
                            Err(Refusal::DomainRejected(_))
                        ));
                    }
                }

                // Verify exact replay equivalence and replay_with_contexts_and_max_events.
                let accepted = state.event_log().accepted();
                let replayed = ExecutionState::replay(accepted).ok()?;
                assert_eq!(replayed.event_log().accepted(), accepted);
                assert_eq!(replayed.view().scope_rollup(), state.view().scope_rollup());
                let replayed_ctx = ExecutionState::replay_with_contexts_and_max_events(
                    accepted,
                    &store,
                    EventCapacity::try_from_usize(1024)?,
                )
                .ok()?;
                assert_eq!(replayed_ctx.event_log().accepted(), accepted);
                assert_eq!(replayed_ctx.view().scope_rollup(), replayed.view().scope_rollup());
                // Replay capacity overflow fails closed.
                assert!(
                    ExecutionState::replay_with_max_events(
                        accepted,
                        EventCapacity::try_from_usize(1)?,
                    )
                    .is_err()
                );
                let _ = p4;
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn multi_session_steering_guidance_context_updates_and_completion_preserve_invariants(
            guidance_str in "[a-z0-9][a-z0-9 _-]{0,23}",
            pause_global in any::<bool>(),
            cancel_second in any::<bool>(),
        ) {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let g1 = GuardTag::const_new::<1>();
                let g_unmatched = GuardTag::const_new::<9>();
                let cap = CapabilityId::const_new::<1>();
                let tr = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, Some(g1))],
                    vec![p2],
                    cap,
                )
                .ok()?;
                let wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;

                let s1 = SessionId::const_new::<1>();
                let s2 = SessionId::const_new::<2>();
                let unknown_s = SessionId::const_new::<99>();
                let c1 = ContextId::const_new::<1>();
                let c2 = ContextId::const_new::<2>();
                let c3 = ContextId::const_new::<3>();
                let j1 = JobId::const_new::<1>();
                let guidance = SteeringGuidance::try_new(guidance_str).ok()?;

                let mut seq = 0u64;
                let mut next_ev = || -> Option<EventId> {
                    seq += 1;
                    EventId::try_new(1, seq).ok()
                };

                let mut state = ExecutionState::new();
                // Start s1 (matched guard g1) and s2 (unmatched guard g_unmatched).
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf.clone(),
                                initial_context_id: c1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::StartSession {
                                session: s2,
                                workflow: wf,
                                initial_context_id: c2,
                                entry_outcome: g_unmatched,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().active_sessions(), vec![s1, s2]);
                assert_eq!(state.view().session(s1).map(|r| r.status), Some(SessionStatus::Active));
                assert_eq!(state.view().unmatched_guarded_tokens().len(), 1);
                assert!(!state.view().is_session_drained(s2));

                // Global pause/resume + rejection on invalid repeat transitions.
                assert!(matches!(
                    state.apply(Proposal::new(next_ev()?, Command::ResumeAdmissions)),
                    Err(Refusal::DomainRejected(_))
                ));
                if pause_global {
                    assert!(state.apply(Proposal::new(next_ev()?, Command::PauseAdmissions)).is_ok());
                    assert_eq!(state.view().steering_state(), CoordinatorSteeringState::Paused);
                    assert!(matches!(
                        state.apply(Proposal::new(next_ev()?, Command::PauseAdmissions)),
                        Err(Refusal::DomainRejected(_))
                    ));
                    assert!(state.apply(Proposal::new(next_ev()?, Command::ResumeAdmissions)).is_ok());
                }
                assert_eq!(state.view().steering_state(), CoordinatorSteeringState::Running);

                // Per-session pause/resume + unknown/repeat rejections.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::PauseSessionAdmissions { session: unknown_s },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownSession(_)))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::ResumeSessionAdmissions { session: s1 },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::PauseSessionAdmissions { session: s1 },
                        ))
                        .is_ok()
                );
                assert_eq!(
                    state.view().session_steering_state(s1),
                    Some(CoordinatorSteeringState::Paused)
                );
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::PauseSessionAdmissions { session: s1 },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));

                // Queue global & per-session guidance.
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::QueueSteeringGuidance { guidance: guidance.clone() },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().pending_guidance(), core::slice::from_ref(&guidance));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::QueueSessionSteeringGuidance {
                                session: s1,
                                guidance: guidance.clone(),
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().session_pending_guidance(s1), core::slice::from_ref(&guidance));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::QueueSessionSteeringGuidance {
                            session: unknown_s,
                            guidance: guidance.clone(),
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownSession(_)))
                ));

                // UpdateSessionContext valid + rejections (unknown session, context owned by s2).
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::UpdateSessionContext { session: unknown_s, context_id: c3 },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownSession(_)))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::UpdateSessionContext { session: s1, context_id: c2 },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::UpdateSessionContext { session: s1, context_id: c3 },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().session_head(s1), Some(c3));

                // CreateJob for s1, verify SubmitJob blocked while s1 paused, then resume and submit.
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().submittable_created_jobs().len(), 0);
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
                    )),
                    Err(Refusal::DomainRejected(KernelError::AdmissionsPaused))
                ));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::ResumeSessionAdmissions { session: s1 },
                        ))
                        .is_ok()
                );
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
                        ))
                        .is_ok()
                );
                // Session guidance takes precedence over global guidance on SubmitJob.
                assert_eq!(state.view().job_consumed_guidance(j1), core::slice::from_ref(&guidance));
                assert_eq!(state.view().session_pending_guidance(s1).len(), 0);
                assert_eq!(state.view().pending_guidance(), core::slice::from_ref(&guidance));

                // CompleteSession rejected before root exit.
                assert!(!state.view().is_session_ready_to_complete(s1));
                assert!(matches!(
                    state.apply(Proposal::new(next_ev()?, Command::CompleteSession { session: s1 })),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(state.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j1 })).is_ok());
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: c3,
                                proposed_expansion: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(state.view().is_session_exited(s1));
                assert!(state.view().is_session_drained(s1));
                assert!(state.view().is_session_ready_to_complete(s1));
                assert!(
                    state
                        .apply(Proposal::new(next_ev()?, Command::CompleteSession { session: s1 }))
                        .is_ok()
                );
                assert_eq!(state.view().session(s1).map(|r| r.status), Some(SessionStatus::Completed));
                assert!(matches!(
                    state.apply(Proposal::new(next_ev()?, Command::CompleteSession { session: s1 })),
                    Err(Refusal::DomainRejected(_))
                ));

                if cancel_second {
                    assert!(
                        state
                            .apply(Proposal::new(next_ev()?, Command::CancelSession { session: s2 }))
                            .is_ok()
                    );
                    assert_eq!(state.view().session(s2).map(|r| r.status), Some(SessionStatus::Cancelled));
                    assert_eq!(state.view().unmatched_guarded_tokens().len(), 0);
                    assert!(matches!(
                        state.apply(Proposal::new(next_ev()?, Command::CancelSession { session: s2 })),
                        Err(Refusal::DomainRejected(_))
                    ));
                    assert!(matches!(
                        state.apply(Proposal::new(
                            next_ev()?,
                            Command::UpdateSessionContext { session: s2, context_id: ContextId::const_new::<9>() },
                        )),
                        Err(Refusal::DomainRejected(_))
                    ));
                }

                // Verify replay equivalence across all steering, guidance, context update, and session lifecycle facts.
                let replayed_res = ExecutionState::replay(state.event_log().accepted());
                assert!(replayed_res.is_ok(), "replayed failed: {replayed_res:?}");
                let replayed = replayed_res.ok()?;
                assert_eq!(replayed.event_log().accepted(), state.event_log().accepted());
                assert_eq!(replayed.view().session(s1), state.view().session(s1));
                assert_eq!(replayed.view().session(s2), state.view().session(s2));
                assert_eq!(replayed.view().pending_guidance(), state.view().pending_guidance());
                assert_eq!(ExecutionState::replay(replayed.event_log().accepted()).ok()?, replayed);
                assert_eq!(replayed.view().event_log().accepted().len(), state.event_log().accepted().len());
                let _ = MAX_PENDING_STEERING_GUIDANCE;
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn persistence_refusal_matching_model_and_replay_error_edges_fail_closed(
            fail_persist in any::<bool>(),
            val in 0u8..=50,
        ) {
            let checked = (|| -> Option<()> {
                let wf = atomic_wf(1)?;
                let mut store = ContextStore::<u8>::new();
                let c1 = store.intern(Context::try_new(vec![val]).ok()?).ok()?;
                let s1 = SessionId::const_new::<1>();
                let g1 = GuardTag::const_new::<1>();
                let e1 = EventId::try_new(1, 1).ok()?;
                let e2 = EventId::try_new(1, 2).ok()?;
                let e3 = EventId::try_new(1, 3).ok()?;

                let mut state = ExecutionState::new();
                let before = state.clone();
                let res = apply_with_persist_mode(
                    &mut state,
                    Proposal::new(
                        e1,
                        Command::StartSession {
                            session: s1,
                            workflow: wf.clone(),
                            initial_context_id: c1,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    ),
                    Some(&store),
                    fail_persist,
                );
                if fail_persist {
                    assert_eq!(res, Err(()));
                    assert_eq!(state, before);
                } else {
                    assert!(matches!(res, Ok(Ok(_))));
                    // Repeated accepted ID triggers refusal_with_contexts.
                    let dup = state.apply_with_contexts(
                        Proposal::new(
                            e1,
                            Command::MarkRunning { job: JobId::const_new::<1>() },
                        ),
                        &store,
                    );
                    assert_eq!(dup, Err(Refusal::RepeatedAcceptedId(e1)));
                }

                // Also test apply_with_persist rollback and success in unified closure.
                let mut plain = ExecutionState::new();
                let p_res = apply_with_persist_mode::<u8>(
                    &mut plain,
                    Proposal::new(
                        e1,
                        Command::StartSession {
                            session: s1,
                            workflow: wf.clone(),
                            initial_context_id: c1,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    ),
                    None,
                    fail_persist,
                );
                assert_eq!(p_res.is_ok(), !fail_persist);

                // derive_effective_input error and success in ONE <u8> monomorphization.
                if !fail_persist {
                    assert!(
                        plain
                            .apply(Proposal::new(
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<1>(),
                                    transition: TransitionId::const_new::<1>(),
                                    selected_indices: vec![0],
                                },
                            ))
                            .is_ok()
                    );
                    assert!(plain.derive_effective_input(JobId::const_new::<1>(), &store).is_ok());
                    assert!(matches!(
                        plain.derive_effective_input(JobId::const_new::<99>(), &store),
                        Err(KernelError::UnknownJob(_))
                    ));
                    assert!(matches!(
                        plain.derive_effective_input(JobId::const_new::<1>(), &ContextStore::<u8>::new()),
                        Err(KernelError::MissingContext(_))
                    ));
                }

                let _ = (MAX_CONTEXT_ITEMS, PortKind::Dependency, e2, e3, s1);
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn nested_continuations_splices_and_inadmissible_rejections_preserve_outer_routing_and_replay(
            cap_raw in 1u16..=32,
            g_raw in 1u16..=32,
        ) {
            let checked = (|| -> Option<()> {
                let cap = CapabilityId::try_from_u16(cap_raw)?;
                let g1 = GuardTag::try_from_u16(g_raw)?;
                let g2 = GuardTag::try_from_u16(if g_raw == 1 { 2 } else { 1 })?;

                // Root net: p1 --t1--> [p2 (interior), p3 (exit), p4 (terminal)],
                //           p2 --t2(guarded g2)--> p3.
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let t1 = TransitionId::const_new::<1>();
                let t2 = TransitionId::const_new::<2>();
                let tr1 = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3, p4],
                    cap,
                )
                .ok()?;
                let tr2 = Transition::try_atomic(
                    t2,
                    vec![InputPort::dependency(p2, Some(g2))],
                    vec![p3],
                    cap,
                )
                .ok()?;
                let root_net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr1, tr2]).ok()?;
                let root_wf = WorkflowNet::try_new(root_net, p1, p3, vec![p4]).ok()?;

                // Child workflow with a fork into two branches converging onto a shared transition
                // so that firing that transition twice inside a Continuation triggers BOTH a
                // Continuation-owned Structural splice AND a nested Isolated Continuation(1)!
                let cp1 = PlaceId::const_new::<10>();
                let cp2 = PlaceId::const_new::<11>();
                let cp3 = PlaceId::const_new::<12>();
                let cp4 = PlaceId::const_new::<13>();
                let cp5 = PlaceId::const_new::<14>();
                let cp_guard = PlaceId::const_new::<15>();
                let cp_term = PlaceId::const_new::<16>();
                let ct_fork = TransitionId::const_new::<10>();
                let ct_a = TransitionId::const_new::<11>();
                let ct_b = TransitionId::const_new::<12>();
                let ct_target = TransitionId::const_new::<13>();
                let ct_guard_only = TransitionId::const_new::<14>();
                let c_net = PetriNet::try_new(
                    vec![cp1, cp2, cp3, cp4, cp5, cp_guard, cp_term],
                    vec![
                        Transition::try_atomic(
                            ct_fork,
                            vec![InputPort::dependency(cp1, None)],
                            vec![cp2, cp3, cp_guard],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            ct_a,
                            vec![InputPort::dependency(cp2, None)],
                            vec![cp4],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            ct_b,
                            vec![InputPort::dependency(cp3, None)],
                            vec![cp4],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            ct_target,
                            vec![InputPort::dependency(cp4, None)],
                            vec![cp5],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            ct_guard_only,
                            vec![InputPort::dependency(cp_guard, Some(g2))],
                            vec![cp_term],
                            cap,
                        )
                        .ok()?,
                    ],
                )
                .ok()?;
                let cont_wf_res = WorkflowNet::try_new(c_net, cp1, cp5, vec![cp_term]);
                assert!(cont_wf_res.is_ok(), "cont_wf failed: {cont_wf_res:?}");
                let cont_wf = cont_wf_res.ok()?;

                // Two-step leaf expansion (entry -> mid -> exit) so interior place != exit is hit.
                let lp1 = PlaceId::const_new::<20>();
                let lp2 = PlaceId::const_new::<21>();
                let lp3 = PlaceId::const_new::<22>();
                let lt1 = TransitionId::const_new::<20>();
                let lt2 = TransitionId::const_new::<21>();
                let leaf_net = PetriNet::try_new(
                    vec![lp1, lp2, lp3],
                    vec![
                        Transition::try_atomic(
                            lt1,
                            vec![InputPort::dependency(lp1, None)],
                            vec![lp2],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            lt2,
                            vec![InputPort::dependency(lp2, None)],
                            vec![lp3],
                            cap,
                        )
                        .ok()?,
                    ],
                )
                .ok()?;
                let leaf_wf = WorkflowNet::try_new(leaf_net, lp1, lp3, Vec::new()).ok()?;

                let mut seq = 1u64;
                let mut next_ev = || -> Option<EventId> {
                    let id = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    Some(id)
                };
                let mut job_seq = 1u64;
                let mut next_job = || -> Option<JobId> {
                    let id = JobId::try_from_u64(job_seq)?;
                    job_seq += 1;
                    Some(id)
                };
                let mut ctx_seq = 1u64;
                let mut next_ctx = || -> Option<ContextId> {
                    let id = ContextId::try_from_u64(ctx_seq)?;
                    ctx_seq += 1;
                    Some(id)
                };

                let mut state = ExecutionState::new();
                let s1 = SessionId::const_new::<1>();
                let s2 = SessionId::const_new::<2>();
                let c1 = next_ctx()?;
                let c2 = next_ctx()?;
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::StartSession {
                                session: s1,
                                workflow: root_wf.clone(),
                                initial_context_id: c1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::StartSession {
                                session: s2,
                                workflow: root_wf,
                                initial_context_id: c2,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );

                // Helper to fire a ready transition and report success (with optional expansion).
                let run_ready = |st: &mut ExecutionState,
                                 next_ev: &mut dyn FnMut() -> Option<EventId>,
                                 next_job: &mut dyn FnMut() -> Option<JobId>,
                                 next_ctx: &mut dyn FnMut() -> Option<ContextId>,
                                 ready: ReadyTransition,
                                 expansion: Option<WorkflowNet<CapabilityId, GuardTag>>|
                 -> Option<EventId> {
                    let j = next_job()?;
                    let out_ctx = next_ctx()?;
                    assert!(
                        st.apply(Proposal::new(
                            next_ev()?,
                            Command::CreateJob {
                                scope: ready.scope,
                                job: j,
                                transition: ready.transition,
                                selected_indices: ready.selected_indices,
                            },
                        ))
                        .is_ok()
                    );
                    assert!(
                        st.apply(Proposal::new(
                            next_ev()?,
                            Command::SubmitJob {
                                job: j,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                    );
                    assert!(st.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j })).is_ok());
                    let succ_ev = next_ev()?;
                    assert!(
                        st.apply(Proposal::new(
                            succ_ev,
                            Command::ReportSuccess {
                                job: j,
                                outcome: g1,
                                output_context_id: out_ctx,
                                proposed_expansion: expansion,
                            },
                        ))
                        .is_ok()
                    );
                    Some(succ_ev)
                };

                // 1) Fire t1 for s1 -> Structural splice on Active (rev 2).
                let ready_s1 = state
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .find(|r| r.session_id == s1 && r.transition == t1)?;
                let ev_sp1 = run_ready(
                    &mut state,
                    &mut next_ev,
                    &mut next_job,
                    &mut next_ctx,
                    ready_s1,
                    Some(leaf_wf.clone()),
                )?;
                // Error edges on AdmitSplice & splice_admissibility: unknown event, wrong scope, non-increasing rev.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: EventId::try_new(9, 9).ok()?,
                            new_revision: RevisionId::const_new::<2>(),
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::PendingExpansionNotFound { .. }))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: ev_sp1,
                            new_revision: INITIAL_REVISION_ID,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::RevisionNotStrictlyIncreasing { .. }))
                ));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: ev_sp1,
                                new_revision: RevisionId::const_new::<2>(),
                            },
                        ))
                        .is_ok()
                );

                // 2) Fire t1 for s2 -> Isolated splice creating Continuation(0) (rev 3).
                let ready_s2_opt = state
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .find(|r| r.session_id == s2 && r.transition == t1);
                assert!(ready_s2_opt.is_some(), "ready_s2 none");
                let ready_s2 = ready_s2_opt?;
                let ev_sp2 = run_ready(
                    &mut state,
                    &mut next_ev,
                    &mut next_job,
                    &mut next_ctx,
                    ready_s2,
                    Some(cont_wf),
                )?;
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: ev_sp2,
                                new_revision: RevisionId::const_new::<3>(),
                            },
                        ))
                        .is_ok()
                );

                // Inside Continuation(0): run ct_fork (puts tokens on cp2, cp3, cp_guard).
                let r_fork_opt = state
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .find(|r| r.session_id == s2);
                assert!(r_fork_opt.is_some(), "r_fork none");
                let r_fork = r_fork_opt?;
                let _ = run_ready(&mut state, &mut next_ev, &mut next_job, &mut next_ctx, r_fork, None)?;
                // cp_guard now holds an unmatched guarded token (tag g1 != guard g2) inside Continuation(0)!
                assert_ne!(state.view().unmatched_guarded_tokens().len(), 0);

                // Run BOTH branches (ct_a and ct_b) inside Continuation(0) so two tokens arrive on cp4 for ct_target.
                let branch_transitions: Vec<TransitionId> = state
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .filter(|r| r.session_id == s2)
                    .map(|r| r.transition)
                    .collect();
                assert_eq!(branch_transitions.len(), 2);
                for tr_id in branch_transitions {
                    let r_branch = state
                        .view()
                        .ready_atomic_transitions()
                        .into_iter()
                        .find(|r| r.session_id == s2 && r.transition == tr_id)?;
                    let _ =
                        run_ready(&mut state, &mut next_ev, &mut next_job, &mut next_ctx, r_branch, None)?;
                }

                // 3) First firing of ct_target in Continuation(0) -> Structural splice on Continuation(0) (rev 4)!
                let r_target1_opt = state
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .find(|r| r.session_id == s2);
                assert!(r_target1_opt.is_some(), "r_target1 none");
                let r_target1 = r_target1_opt?;
                let ev_sp3 = run_ready(
                    &mut state,
                    &mut next_ev,
                    &mut next_job,
                    &mut next_ctx,
                    r_target1.clone(),
                    Some(leaf_wf.clone()),
                )?;
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: ev_sp3,
                                new_revision: RevisionId::const_new::<4>(),
                            },
                        ))
                        .is_ok()
                );

                // 4) Second firing of ct_target in Continuation(0) -> Isolated splice creating nested Continuation(1) (rev 5)!
                let r_target2_opt = state
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .find(|r| r.session_id == s2 && r.transition == r_target1.transition);
                assert!(r_target2_opt.is_some(), "r_target2 none: ready={:?}", state.view().ready_atomic_transitions());
                let r_target2 = r_target2_opt?;
                let ev_sp4 = run_ready(
                    &mut state,
                    &mut next_ev,
                    &mut next_job,
                    &mut next_ctx,
                    r_target2,
                    Some(leaf_wf),
                )?;
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: ev_sp4,
                                new_revision: RevisionId::const_new::<5>(),
                            },
                        ))
                        .is_ok()
                );

                // Drain ALL ready transitions across Continuation(1), Continuation(0), and Active!
                // This executes interior continuation emission + nested Continuation(1) exit ->
                // Continuation(0) exit -> Active [p2 (Interior), p3 (Exit), p4 (Terminal)]!
                while let Some(ready) = state
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .find(|r| r.session_id == s2)
                {
                    let _ = run_ready(&mut state, &mut next_ev, &mut next_job, &mut next_ctx, ready, None)?;
                }
                assert!(state.view().is_session_exited(s2));

                // Full replay of all nested continuation splices and exits must match!
                let replayed_res = ExecutionState::replay(state.event_log().accepted());
                assert!(replayed_res.is_ok(), "replayed failed: {replayed_res:?}");
                let replayed = replayed_res.ok()?;
                assert_eq!(replayed.view().highest_revision(), state.view().highest_revision());
                assert!(replayed.view().is_session_exited(s2));

                // Part B: Inadmissible splice (Terminal target with child exit in-degree 2) -> RejectSplice + Replay!
                let p_term_b = PlaceId::const_new::<4>();
                let net_inad = PetriNet::try_new(
                    vec![p1, p3, p_term_b],
                    vec![
                        Transition::try_atomic(
                            t1,
                            vec![InputPort::dependency(p1, None)],
                            vec![p3, p_term_b],
                            cap,
                        )
                        .ok()?,
                    ],
                )
                .ok()?;
                let wf_max_res = WorkflowNet::try_new(net_inad, p1, p3, vec![p_term_b]);
                assert!(wf_max_res.is_ok(), "wf_max failed: {wf_max_res:?}");
                let wf_max = wf_max_res.ok()?;
                let child_simple = atomic_wf(cap_raw)?;
                let child_indeg2_net = PetriNet::try_new(
                    vec![p1, p3],
                    vec![
                        Transition::try_atomic(
                            t1,
                            vec![InputPort::dependency(p1, Some(g1))],
                            vec![p3],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            t2,
                            vec![InputPort::dependency(p1, Some(g2))],
                            vec![p3],
                            cap,
                        )
                        .ok()?,
                    ],
                );
                assert!(child_indeg2_net.is_ok(), "child_indeg2_net failed: {child_indeg2_net:?}");
                let child_indeg2_res = WorkflowNet::try_new(
                    child_indeg2_net.ok()?,
                    p1,
                    p3,
                    Vec::new(),
                );
                assert!(child_indeg2_res.is_ok(), "child_indeg2 failed: {child_indeg2_res:?}");
                let child_indeg2 = child_indeg2_res.ok()?;
                let mut st_inad = ExecutionState::new();
                let mut seq2 = 1u64;
                let mut ev2 = || EventId::try_new(2, { let s = seq2; seq2 += 1; s }).ok();
                assert!(
                    st_inad
                        .apply(Proposal::new(
                            ev2()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_max,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                let j_inad = JobId::const_new::<1>();
                assert!(
                    st_inad
                        .apply(Proposal::new(
                            ev2()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j_inad,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_inad
                        .apply(Proposal::new(
                            ev2()?,
                            Command::SubmitJob {
                                job: j_inad,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_inad.apply(Proposal::new(ev2()?, Command::MarkRunning { job: j_inad })).is_ok());
                let inad_ev = ev2()?;
                assert!(
                    st_inad
                        .apply(Proposal::new(
                            inad_ev,
                            Command::ReportSuccess {
                                job: j_inad,
                                outcome: g1,
                                output_context_id: ContextId::const_new::<2>(),
                                proposed_expansion: Some(child_indeg2),
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(
                    st_inad.view().pending_splice_admissibility(ROOT_SCOPE_ID, inad_ev),
                    Some(SpliceAdmissibility::Inadmissible)
                );
                assert!(matches!(
                    st_inad.apply(Proposal::new(
                        ev2()?,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: inad_ev,
                            new_revision: RevisionId::const_new::<2>(),
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(
                    st_inad
                        .apply(Proposal::new(
                            ev2()?,
                            Command::RejectSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: inad_ev,
                            },
                        ))
                        .is_ok()
                );
                let rep_inad_res = ExecutionState::replay(st_inad.event_log().accepted());
                assert!(rep_inad_res.is_ok(), "rep_inad failed: {rep_inad_res:?}");
                let rep_inad = rep_inad_res.ok()?;
                assert_eq!(rep_inad.view().pending_expansions().len(), 0);

                // Part C: RevisionSpaceExhausted via RevisionId::MAX + wrong-scope expansion checks.
                let wf_two = {
                    let tr_a = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        cap,
                    )
                    .ok()?;
                    let tr_comp = Transition::try_composite(
                        t2,
                        vec![InputPort::dependency(p2, None)],
                        vec![p3],
                        child_simple.clone(),
                    )
                    .ok()?;
                    let n = PetriNet::try_new(vec![p1, p2, p3], vec![tr_a, tr_comp]);
                    assert!(n.is_ok(), "wf_two net failed: {n:?}");
                    let wf2 = WorkflowNet::try_new(n.ok()?, p1, p3, Vec::new());
                    assert!(wf2.is_ok(), "wf_two failed: {wf2:?}");
                    wf2.ok()?
                };
                let mut st_rev = ExecutionState::new();
                let mut seq3 = 1u64;
                let mut ev3 = || EventId::try_new(3, { let s = seq3; seq3 += 1; s }).ok();
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_two.clone(),
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::StartSession {
                                session: s2,
                                workflow: wf_two,
                                initial_context_id: ContextId::const_new::<2>(),
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                // Fire s1's t1 with expansion, admit at RevisionId::MAX!
                let j_a = JobId::const_new::<1>();
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j_a,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::SubmitJob {
                                job: j_a,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_rev.apply(Proposal::new(ev3()?, Command::MarkRunning { job: j_a })).is_ok());
                let sp_a = ev3()?;
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            sp_a,
                            Command::ReportSuccess {
                                job: j_a,
                                outcome: g1,
                                output_context_id: ContextId::const_new::<3>(),
                                proposed_expansion: Some(child_simple.clone()),
                            },
                        ))
                        .is_ok()
                );
                // Also fire s2's t1 -> EnterComposite on child_scope 2 so a second scope exists!
                let j_b = JobId::const_new::<2>();
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j_b,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::SubmitJob {
                                job: j_b,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_rev.apply(Proposal::new(ev3()?, Command::MarkRunning { job: j_b })).is_ok());
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::ReportSuccess {
                                job: j_b,
                                outcome: g1,
                                output_context_id: ContextId::const_new::<4>(),
                                proposed_expansion: None,
                            },
                        ))
                        .is_ok()
                );
                let child_sc = ScopeInstanceId::const_new::<2>();
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: child_sc,
                                transition: t2,
                                selected_indices: vec![0],
                                entry_context_id: ContextId::const_new::<4>(),
                            },
                        ))
                        .is_ok()
                );
                // Pending expansion belongs to ROOT_SCOPE_ID, NOT child_sc:
                assert_eq!(st_rev.view().pending_splice_admissibility(child_sc, sp_a), None);
                assert!(matches!(
                    st_rev.apply(Proposal::new(
                        ev3()?,
                        Command::AdmitSplice {
                            scope: child_sc,
                            source_result_event: sp_a,
                            new_revision: RevisionId::const_new::<2>(),
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::PendingExpansionNotFound { .. }))
                ));
                assert!(matches!(
                    st_rev.apply(Proposal::new(
                        ev3()?,
                        Command::RejectSplice { scope: child_sc, source_result_event: sp_a },
                    )),
                    Err(Refusal::DomainRejected(KernelError::PendingExpansionNotFound { .. }))
                ));
                // Now admit sp_a at RevisionId::MAX!
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: sp_a,
                                new_revision: RevisionId::MAX,
                            },
                        ))
                        .is_ok()
                );
                // Propose a splice inside child_sc; revision space is now exhausted!
                let j_c = JobId::const_new::<3>();
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::CreateJob {
                                scope: child_sc,
                                job: j_c,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::SubmitJob {
                                job: j_c,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_rev.apply(Proposal::new(ev3()?, Command::MarkRunning { job: j_c })).is_ok());
                let sp_exhaust = ev3()?;
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            sp_exhaust,
                            Command::ReportSuccess {
                                job: j_c,
                                outcome: g1,
                                output_context_id: ContextId::const_new::<5>(),
                                proposed_expansion: Some(child_simple),
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_rev
                        .apply(Proposal::new(
                            ev3()?,
                            Command::RejectSplice {
                                scope: child_sc,
                                source_result_event: sp_exhaust,
                            },
                        ))
                        .is_ok()
                );
                let rep_rev_res = ExecutionState::replay(st_rev.event_log().accepted());
                assert!(rep_rev_res.is_ok(), "rep_rev failed: {rep_rev_res:?}");
                let rep_rev = rep_rev_res.ok()?;
                assert_eq!(rep_rev.view().highest_revision(), RevisionId::MAX);
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn context_verification_fan_in_provenance_fallback_and_cross_session_mix_fail_closed(
            seed_val in 1u8..=50,
            use_record_too_large in any::<bool>(),
        ) {
            let checked = (|| -> Option<()> {
                let cap = CapabilityId::const_new::<1>();
                let g1 = GuardTag::const_new::<1>();
                let s1 = SessionId::const_new::<1>();
                let s2 = SessionId::const_new::<2>();
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let t_fork = TransitionId::const_new::<1>();
                let t_left = TransitionId::const_new::<2>();
                let t_right = TransitionId::const_new::<3>();
                let t_comp = TransitionId::const_new::<4>();

                let child_wf = atomic_wf(1)?;
                let p6 = PlaceId::const_new::<6>();
                let wf_net = PetriNet::try_new(
                    vec![p1, p2, p3, p4, p5, p6],
                    vec![
                        Transition::try_atomic(
                            t_fork,
                            vec![InputPort::dependency(p1, None)],
                            vec![p2, p3],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            t_left,
                            vec![InputPort::dependency(p2, None)],
                            vec![p4],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            t_right,
                            vec![InputPort::dependency(p3, None)],
                            vec![p5],
                            cap,
                        )
                        .ok()?,
                        Transition::try_composite(
                            t_comp,
                            vec![
                                InputPort::dependency(p4, None),
                                InputPort::dependency(p5, None),
                            ],
                            vec![p6],
                            child_wf,
                        )
                        .ok()?,
                    ],
                )
                .ok()?;
                let wf = WorkflowNet::try_new(wf_net, p1, p6, Vec::new()).ok()?;

                let mut store = ContextStore::<u8>::new();
                let c_root = store.intern(Context::try_new(vec![seed_val]).ok()?).ok()?;
                let c_upd = store.intern(Context::try_new(vec![seed_val, seed_val.wrapping_add(1)]).ok()?).ok()?;
                let c_non_mono = store.intern(Context::try_new(vec![seed_val.wrapping_add(99)]).ok()?).ok()?;
                let c_fork = store.intern(Context::try_new(vec![seed_val, 10]).ok()?).ok()?;
                let c_left = store.intern(Context::try_new(vec![seed_val, 10, 20]).ok()?).ok()?;
                let c_right = store.intern(Context::try_new(vec![seed_val, 10, 30]).ok()?).ok()?;
                let c_joined = store.intern(Context::try_new(vec![seed_val, 10, 20, 30]).ok()?).ok()?;
                let c_missing = ContextId::const_new::<999>();

                let mut seq = 1u64;
                let mut next_ev = || EventId::try_new(1, { let s = seq; seq += 1; s }).ok();

                let mut state = ExecutionState::new();
                // refusal_with_contexts returns None for valid StartSession and Some(MissingContext) for missing ctx.
                assert_eq!(
                    state.refusal_with_contexts(
                        EventId::try_new(9, 1).ok()?,
                        Command::StartSession {
                            session: s1,
                            workflow: wf.clone(),
                            initial_context_id: c_root,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                        &store,
                    ),
                    None
                );
                assert!(matches!(
                    state.refusal_with_contexts(
                        EventId::try_new(9, 2).ok()?,
                        Command::StartSession {
                            session: s1,
                            workflow: wf.clone(),
                            initial_context_id: c_missing,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                        &store,
                    ),
                    Some(KernelError::MissingContext(_))
                ));

                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next_ev()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: wf.clone(),
                                    initial_context_id: c_root,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );

                // UpdateSessionContext with contexts: missing prev, missing next, non-monotonic, valid!
                let empty_store = ContextStore::<u8>::new();
                assert!(matches!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::UpdateSessionContext { session: s1, context_id: c_upd },
                        ),
                        &empty_store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));
                assert!(matches!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::UpdateSessionContext { session: s1, context_id: c_missing },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));
                assert!(matches!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::UpdateSessionContext { session: s1, context_id: c_non_mono },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::SessionContextNotMonotonic { .. }))
                ));
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next_ev()?,
                                Command::UpdateSessionContext { session: s1, context_id: c_upd },
                            ),
                            &store,
                        )
                        .is_ok()
                );

                // Run t_fork -> t_left + t_right (also test ReportSuccess with missing output_context_id).
                let j_fork = JobId::const_new::<1>();
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next_ev()?,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: j_fork,
                                    transition: t_fork,
                                    selected_indices: vec![0],
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next_ev()?,
                                Command::SubmitJob {
                                    job: j_fork,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(next_ev()?, Command::MarkRunning { job: j_fork }),
                            &store,
                        )
                        .is_ok()
                );
                assert!(matches!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::ReportSuccess {
                                job: j_fork,
                                outcome: g1,
                                output_context_id: c_missing,
                                proposed_expansion: None,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next_ev()?,
                                Command::ReportSuccess {
                                    job: j_fork,
                                    outcome: g1,
                                    output_context_id: c_fork,
                                    proposed_expansion: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );

                for (j_id, tr_id, out_c) in [
                    (JobId::const_new::<2>(), t_left, c_left),
                    (JobId::const_new::<3>(), t_right, c_right),
                ] {
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    next_ev()?,
                                    Command::CreateJob {
                                        scope: ROOT_SCOPE_ID,
                                        job: j_id,
                                        transition: tr_id,
                                        selected_indices: vec![0],
                                    },
                                ),
                                &store,
                            )
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    next_ev()?,
                                    Command::SubmitJob {
                                        job: j_id,
                                        deadline_epoch_ms: None,
                                        producer_descriptor_id: None,
                                    },
                                ),
                                &store,
                            )
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(next_ev()?, Command::MarkRunning { job: j_id }),
                                &store,
                            )
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    next_ev()?,
                                    Command::ReportSuccess {
                                        job: j_id,
                                        outcome: g1,
                                        output_context_id: out_c,
                                        proposed_expansion: None,
                                    },
                                ),
                                &store,
                            )
                            .is_ok()
                    );
                }

                // Now p4 and p5 hold tokens for 2-port composite t_comp!
                // Test EnterComposite error edges: missing entry ctx, duplicate child scope, atomic tr.
                assert!(matches!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: t_comp,
                                selected_indices: vec![0, 0],
                                entry_context_id: c_missing,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ROOT_SCOPE_ID,
                            transition: t_comp,
                            selected_indices: vec![0, 0],
                            entry_context_id: c_joined,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::ScopeAlreadyExists(_)))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: t_fork,
                            selected_indices: vec![0],
                            entry_context_id: c_joined,
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                // Test RejectCompositeEntry with contexts:
                // ContextLimitExceeded when join fits -> CompositeEntryStillAdmissible;
                // missing context -> MissingContext; RecordTooLarge with missing -> MissingContext.
                assert!(matches!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::RejectCompositeEntry {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: t_comp,
                                selected_indices: vec![0, 0],
                                reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::CompositeEntryStillAdmissible { .. }))
                ));
                assert!(matches!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::RejectCompositeEntry {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: t_comp,
                                selected_indices: vec![0, 0],
                                reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            },
                        ),
                        &empty_store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));
                assert!(matches!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::RejectCompositeEntry {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: t_comp,
                                selected_indices: vec![0, 0],
                                reason: CompositeEntryRejectionReason::RecordTooLarge,
                            },
                        ),
                        &empty_store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));
                if use_record_too_large {
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    next_ev()?,
                                    Command::RejectCompositeEntry {
                                        parent_scope: ROOT_SCOPE_ID,
                                        transition: t_comp,
                                        selected_indices: vec![0, 0],
                                        reason: CompositeEntryRejectionReason::RecordTooLarge,
                                    },
                                ),
                                &store,
                            )
                            .is_ok()
                    );
                } else {
                    // EnterComposite on 2-port diamond fan-in via unchecked replay + derive_composite_entry_input!
                    let unchecked = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    let ready_c = unchecked.view().ready_composite_entries();
                    assert_eq!(ready_c.len(), 1);
                    let derived = unchecked.view().derive_composite_entry_input(&ready_c[0], &store).ok()?;
                    assert_eq!(derived.context.items(), &[seed_val, 10, 20, 30]);

                    // Provenance fallback: tampered store where c_left does NOT start with c_fork!
                    // Trigger common_prefix_len fallback via unchecked apply and derive_effective_input.
                    let mut st_fb = ExecutionState::new();
                    let mut fseq = 1u64;
                    let mut fev = || EventId::try_new(8, { let s = fseq; fseq += 1; s }).ok();
                    assert!(
                        st_fb
                            .apply(Proposal::new(
                                fev()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: wf.clone(),
                                    initial_context_id: c_root,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ))
                            .is_ok()
                    );
                    for (j_id, tr_id, out_c) in [
                        (JobId::const_new::<1>(), t_fork, c_fork),
                        (JobId::const_new::<2>(), t_left, c_non_mono),
                        (JobId::const_new::<3>(), t_right, c_right),
                    ] {
                        assert!(
                            st_fb
                                .apply(Proposal::new(
                                    fev()?,
                                    Command::CreateJob {
                                        scope: ROOT_SCOPE_ID,
                                        job: j_id,
                                        transition: tr_id,
                                        selected_indices: vec![0],
                                    },
                                ))
                                .is_ok()
                        );
                        assert!(
                            st_fb
                                .apply(Proposal::new(
                                    fev()?,
                                    Command::SubmitJob {
                                        job: j_id,
                                        deadline_epoch_ms: None,
                                        producer_descriptor_id: None,
                                    },
                                ))
                                .is_ok()
                        );
                        assert!(st_fb.apply(Proposal::new(fev()?, Command::MarkRunning { job: j_id })).is_ok());
                        assert!(
                            st_fb
                                .apply(Proposal::new(
                                    fev()?,
                                    Command::ReportSuccess {
                                        job: j_id,
                                        outcome: g1,
                                        output_context_id: out_c,
                                        proposed_expansion: None,
                                    },
                                ))
                                .is_ok()
                        );
                    }
                    let rc_fb = st_fb.view().ready_composite_entries();
                    let derived_fb = st_fb.view().derive_composite_entry_input(&rc_fb[0], &store).ok()?;
                    assert_ne!(derived_fb.context.items().len(), 0);
                }

                // 2-port fan-in ContextLimitExceeded + provenance join overflow (> MAX_CONTEXT_ITEMS)!
                let half_plus = (MAX_CONTEXT_ITEMS / 2) + 1;
                let mut big_store = ContextStore::<u8>::new();
                let cb_root = big_store.intern(Context::try_new(vec![0u8]).ok()?).ok()?;
                let mut left_items = vec![0u8];
                left_items.extend(std::iter::repeat_n(1u8, half_plus));
                let mut right_items = vec![0u8];
                right_items.extend(std::iter::repeat_n(2u8, half_plus));
                let cb_left = big_store.intern(Context::try_new(left_items).ok()?).ok()?;
                let cb_right = big_store.intern(Context::try_new(right_items).ok()?).ok()?;
                let mut st_big = ExecutionState::new();
                let mut bseq = 1u64;
                let mut bev = || EventId::try_new(6, { let s = bseq; bseq += 1; s }).ok();
                assert!(
                    st_big
                        .apply(Proposal::new(
                            bev()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf.clone(),
                                initial_context_id: cb_root,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                for (j_id, tr_id, out_c) in [
                    (JobId::const_new::<1>(), t_fork, cb_root),
                    (JobId::const_new::<2>(), t_left, cb_left),
                    (JobId::const_new::<3>(), t_right, cb_right),
                ] {
                    assert!(
                        st_big
                            .apply(Proposal::new(
                                bev()?,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: j_id,
                                    transition: tr_id,
                                    selected_indices: vec![0],
                                },
                            ))
                            .is_ok()
                    );
                    assert!(
                        st_big
                            .apply(Proposal::new(
                                bev()?,
                                Command::SubmitJob {
                                    job: j_id,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ))
                            .is_ok()
                    );
                    assert!(st_big.apply(Proposal::new(bev()?, Command::MarkRunning { job: j_id })).is_ok());
                    assert!(
                        st_big
                            .apply(Proposal::new(
                                bev()?,
                                Command::ReportSuccess {
                                    job: j_id,
                                    outcome: g1,
                                    output_context_id: out_c,
                                    proposed_expansion: None,
                                },
                            ))
                            .is_ok()
                    );
                }
                assert!(
                    st_big
                        .apply_with_contexts(
                            Proposal::new(
                                bev()?,
                                Command::RejectCompositeEntry {
                                    parent_scope: ROOT_SCOPE_ID,
                                    transition: t_comp,
                                    selected_indices: vec![0, 0],
                                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                                },
                            ),
                            &big_store,
                        )
                        .is_ok()
                );

                // Cross-session token mix on 2-port transition: s1 token + s2 token rejected!
                let mix_net = PetriNet::try_new(
                    vec![p1, p2],
                    vec![
                        Transition::try_atomic(
                            t_fork,
                            vec![InputPort::dependency(p1, None), InputPort::dependency(p1, None)],
                            vec![p2],
                            cap,
                        )
                        .ok()?,
                    ],
                )
                .ok()?;
                let mix_wf = WorkflowNet::try_new(mix_net, p1, p2, Vec::new()).ok()?;
                let mut st_mix = ExecutionState::new();
                assert!(
                    st_mix
                        .apply(Proposal::new(
                            EventId::try_new(5, 1).ok()?,
                            Command::StartSession {
                                session: s1,
                                workflow: mix_wf.clone(),
                                initial_context_id: c_root,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_mix
                        .apply(Proposal::new(
                            EventId::try_new(5, 2).ok()?,
                            Command::StartSession {
                                session: s2,
                                workflow: mix_wf,
                                initial_context_id: c_upd,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(matches!(
                    st_mix.apply(Proposal::new(
                        EventId::try_new(5, 3).ok()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: t_fork,
                            selected_indices: vec![0, 1],
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CrossSessionTokenMix { .. }))
                ));

                // EnterComposite context mismatch on 1-port composite (validate.rs:399-402).
                let c_one_net = PetriNet::try_new(
                    vec![p1, p2],
                    vec![
                        Transition::try_composite(
                            t_comp,
                            vec![InputPort::dependency(p1, None)],
                            vec![p2],
                            atomic_wf(1)?,
                        )
                        .ok()?,
                    ],
                )
                .ok()?;
                let c_one_wf = WorkflowNet::try_new(c_one_net, p1, p2, Vec::new()).ok()?;
                let mut st_cm = ExecutionState::new();
                assert!(
                    st_cm
                        .apply(Proposal::new(
                            EventId::try_new(4, 1).ok()?,
                            Command::StartSession {
                                session: s1,
                                workflow: c_one_wf,
                                initial_context_id: c_root,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(matches!(
                    st_cm.apply(Proposal::new(
                        EventId::try_new(4, 2).ok()?,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: t_comp,
                            selected_indices: vec![0],
                            entry_context_id: c_upd,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch { .. }))
                ));

                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn validation_bounds_limits_steering_rollup_and_forged_replay_fail_closed(
            cap_raw in 1u16..=16,
            g_raw in 1u16..=16,
        ) {
            let checked = (|| -> Option<()> {
                let cap = CapabilityId::try_from_u16(cap_raw)?;
                let g1 = GuardTag::try_from_u16(g_raw)?;
                let g2 = GuardTag::try_from_u16(if g_raw == 1 { 2 } else { 1 })?;
                let s1 = SessionId::const_new::<1>();
                let s2 = SessionId::const_new::<2>();
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let t1 = TransitionId::const_new::<1>();
                let t2 = TransitionId::const_new::<2>();
                let t3 = TransitionId::const_new::<3>();

                // Child workflow with atomic + unmatched guarded branch for scope_rollup & view tests.
                let cp1 = PlaceId::const_new::<10>();
                let cp2 = PlaceId::const_new::<11>();
                let cp_g = PlaceId::const_new::<12>();
                let ct1 = TransitionId::const_new::<10>();
                let ct_g = TransitionId::const_new::<11>();
                let child_wf = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![cp1, cp2, cp_g],
                        vec![
                            Transition::try_atomic(
                                ct1,
                                vec![InputPort::dependency(cp1, None)],
                                vec![cp2, cp_g],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                ct_g,
                                vec![InputPort::dependency(cp_g, Some(g2))],
                                vec![cp2],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    cp1,
                    cp2,
                    Vec::new(),
                )
                .ok()?;

                let root_wf = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                cap,
                            )
                            .ok()?,
                            Transition::try_composite(
                                t2,
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                child_wf,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p3,
                    Vec::new(),
                )
                .ok()?;

                let alt_wf = atomic_wf(cap_raw)?;
                let mut seq = 1u64;
                let mut next_ev = || EventId::try_new(1, { let s = seq; seq += 1; s }).ok();

                let mut state = ExecutionState::new();
                let c1 = ContextId::const_new::<1>();
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::StartSession {
                                session: s1,
                                workflow: root_wf.clone(),
                                initial_context_id: c1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                // StartSession rejections: duplicate session + workflow mismatch.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::StartSession {
                            session: s1,
                            workflow: root_wf.clone(),
                            initial_context_id: ContextId::const_new::<2>(),
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::SessionAlreadyStarted))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::StartSession {
                            session: s2,
                            workflow: alt_wf.clone(),
                            initial_context_id: ContextId::const_new::<2>(),
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::SessionWorkflowMismatch { .. }))
                ));

                // CreateJob/RejectCompositeEntry/derive_composite_entry_input wrong transition kind.
                let store = {
                    let mut st = ContextStore::<u8>::new();
                    let _ = st.intern(Context::try_new(vec![1u8]).ok()?);
                    st
                };
                let ready_atom = state.view().ready_atomic_transitions();
                assert!(matches!(
                    state.view().derive_composite_entry_input(&ready_atom[0], &store),
                    Err(KernelError::ExpectedCompositeTransition(_))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<99>(),
                            transition: t2,
                            selected_indices: vec![0],
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::RejectCompositeEntry {
                            parent_scope: ROOT_SCOPE_ID,
                            transition: t1,
                            selected_indices: vec![0],
                            reason: CompositeEntryRejectionReason::RecordTooLarge,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::ExpectedCompositeTransition(_)))
                ));
                // Also hit CreateJob ExpectedAtomicTransition when p2 has a token (below) and DuplicateJob.
                let j1 = JobId::const_new::<1>();
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::DuplicateJob(_)))
                ));

                // SubmitJob rejections: global pause, unknown job, invalid phase, and global guidance consumption.
                assert!(state.apply(Proposal::new(next_ev()?, Command::PauseAdmissions)).is_ok());
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::AdmissionsPaused))
                ));
                assert!(state.apply(Proposal::new(next_ev()?, Command::ResumeAdmissions)).is_ok());
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::SubmitJob {
                            job: JobId::const_new::<999>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownJob(_)))
                ));
                // ReportSuccess on Created job -> InvalidPhaseTransition; UnknownJob -> UnknownJob.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::ReportSuccess {
                            job: JobId::const_new::<999>(),
                            outcome: g1,
                            output_context_id: c1,
                            proposed_expansion: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownJob(_)))
                ));
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::ReportSuccess {
                            job: j1,
                            outcome: g1,
                            output_context_id: c1,
                            proposed_expansion: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::InvalidPhaseTransition { .. }))
                ));

                // Fill global pending guidance queue to MAX_PENDING_STEERING_GUIDANCE + 1 -> SteeringGuidanceQueueFull!
                let g_msg = SteeringGuidance::try_new("g".to_owned()).ok()?;
                for _ in 0..MAX_PENDING_STEERING_GUIDANCE {
                    assert!(
                        state
                            .apply(Proposal::new(
                                next_ev()?,
                                Command::QueueSteeringGuidance { guidance: g_msg.clone() },
                            ))
                            .is_ok()
                    );
                }
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::QueueSteeringGuidance { guidance: g_msg },
                    )),
                    Err(Refusal::DomainRejected(KernelError::SteeringGuidanceQueueFull { .. }))
                ));

                // Submit j1 -> consumes GLOBAL pending guidance (GuidanceConsumptionSource::Global)!
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(state.view().pending_guidance().len(), 0);
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::InvalidPhaseTransition { .. }))
                ));
                assert!(state.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j1 })).is_ok());
                // AcknowledgeCancel when not requested -> CancelNotRequested.
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::AcknowledgeCancel {
                            job: j1,
                            cancel_event: EventId::try_new(1, 1).ok()?,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CancelNotRequested(_)))
                ));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: ContextId::const_new::<2>(),
                                proposed_expansion: None,
                            },
                        ))
                        .is_ok()
                );

                // Now p2 holds a token ready for composite t2!
                assert!(state.view().session_has_ready_work(s1));
                assert!(!state.view().is_session_drained(s1));
                assert_ne!(state.view().scope_rollup().len(), 0);
                // CreateJob targeting composite t2 with enabled token -> ExpectedAtomicTransition!
                assert!(matches!(
                    state.apply(Proposal::new(
                        next_ev()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<98>(),
                            transition: t2,
                            selected_indices: vec![0],
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::ExpectedAtomicTransition(_)))
                ));
                // EnterComposite -> child_scope 2.
                let child_sc = ScopeInstanceId::const_new::<2>();
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: child_sc,
                                transition: t2,
                                selected_indices: vec![0],
                                entry_context_id: ContextId::const_new::<2>(),
                            },
                        ))
                        .is_ok()
                );
                // Child scope has ready atomic transition -> scope_rollup walks parent!
                assert_ne!(state.view().scope_rollup().len(), 0);
                let j2 = JobId::const_new::<2>();
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::CreateJob {
                                scope: child_sc,
                                job: j2,
                                transition: ct1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                // Child scope has open job -> scope_rollup counts open_jobs += 1!
                assert!(state.view().scope_rollup().iter().any(|r| r.scope_id == child_sc && r.open_jobs == 1));
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::SubmitJob {
                                job: j2,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(state.apply(Proposal::new(next_ev()?, Command::MarkRunning { job: j2 })).is_ok());
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::ReportSuccess {
                                job: j2,
                                outcome: g1,
                                output_context_id: ContextId::const_new::<3>(),
                                proposed_expansion: None,
                            },
                        ))
                        .is_ok()
                );
                // Child scope now has BOTH a ready composite exit AND an unmatched guarded token (cp_g)!
                assert!(state.view().session_has_ready_work(s1));
                assert_ne!(state.view().scope_rollup().len(), 0);
                assert!(
                    state
                        .apply(Proposal::new(
                            next_ev()?,
                            Command::ExitComposite { child_scope: child_sc, exit_token_index: 0 },
                        ))
                        .is_ok()
                );
                // Child scope still has unmatched guarded token on cp_g, so is_session_drained is false!
                assert!(!state.view().is_session_drained(s1));
                assert_ne!(state.view().scope_rollup().len(), 0);

                // Cancel / Retry / Evidence / Late-notification limits + ReportFailure(Cancelled) paths!
                let mut st_lim = ExecutionState::new();
                let mut lseq = 1u64;
                let mut lev = || EventId::try_new(2, { let s = lseq; lseq += 1; s }).ok();
                let fork9_wf = {
                    // Single transition p1 -> [p1, p2]? Use 9 sessions on alt_wf so we get 9 jobs!
                    alt_wf
                };
                assert!(
                    st_lim
                        .apply(Proposal::new(
                            lev()?,
                            Command::StartSession {
                                session: s1,
                                workflow: fork9_wf,
                                initial_context_id: c1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                // Wait: 9 jobs in ONE session via RetryJob chain (j1 -> j2 -> ... -> j9)!
                let mut cur_j = JobId::const_new::<1>();
                assert!(
                    st_lim
                        .apply(Proposal::new(
                            lev()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: cur_j,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                let ev_witness =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                // First job: hit RetryEvidenceLimitExceeded (16 + 1) then retry through 8 retries (9 total jobs)!
                assert!(
                    st_lim
                        .apply(Proposal::new(
                            lev()?,
                            Command::SubmitJob {
                                job: cur_j,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_lim.apply(Proposal::new(lev()?, Command::MarkInDoubt { job: cur_j })).is_ok());
                let mut last_ev_id = EventId::try_new(2, 1).ok()?;
                for _ in 0..MAX_RETRY_EVIDENCE_PER_JOB {
                    last_ev_id = lev()?;
                    assert!(
                        st_lim
                            .apply(Proposal::new(
                                last_ev_id,
                                Command::RecordRetryEvidence {
                                    job: cur_j,
                                    evidence: ev_witness,
                                },
                            ))
                            .is_ok()
                    );
                }
                assert!(matches!(
                    st_lim.apply(Proposal::new(
                        lev()?,
                        Command::RecordRetryEvidence { job: cur_j, evidence: ev_witness },
                    )),
                    Err(Refusal::DomainRejected(KernelError::RetryEvidenceLimitExceeded { .. }))
                ));

                // Create 9 jobs in s1 via RetryJob, filling 64 late notifications on each of the first 8!
                for (idx, job_num) in (2u64..10).enumerate() {
                    let next_j = JobId::try_from_u64(job_num)?;
                    assert!(
                        st_lim
                            .apply(Proposal::new(
                                lev()?,
                                Command::RetryJob {
                                    superseded: cur_j,
                                    replacement: next_j,
                                    evidence_event: last_ev_id,
                                },
                            ))
                            .is_ok()
                    );
                    for _ in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        assert!(
                            st_lim
                                .apply(Proposal::new(
                                    lev()?,
                                    Command::RecordLateNotification {
                                        job: cur_j,
                                        detail: "late".to_owned(),
                                    },
                                ))
                                .is_ok()
                        );
                    }
                    if idx == 0 {
                        // 65th on same job -> LateNotificationLimitExceeded!
                        assert!(matches!(
                            st_lim.apply(Proposal::new(
                                lev()?,
                                Command::RecordLateNotification {
                                    job: cur_j,
                                    detail: "overflow".to_owned(),
                                },
                            )),
                            Err(Refusal::DomainRejected(
                                KernelError::LateNotificationLimitExceeded { .. }
                            ))
                        ));
                    }
                    cur_j = next_j;
                    assert!(
                        st_lim
                            .apply(Proposal::new(
                                lev()?,
                                Command::SubmitJob {
                                    job: cur_j,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ))
                            .is_ok()
                    );
                    if idx < 7 {
                        assert!(st_lim.apply(Proposal::new(lev()?, Command::MarkInDoubt { job: cur_j })).is_ok());
                        last_ev_id = lev()?;
                        assert!(
                            st_lim
                                .apply(Proposal::new(
                                    last_ev_id,
                                    Command::RecordRetryEvidence {
                                        job: cur_j,
                                        evidence: ev_witness,
                                    },
                                ))
                                .is_ok()
                        );
                    }
                }
                // Job 9: submit -> RequestCancel -> MarkInDoubt -> CancelRequestedForbidsRetry (both Evidence & Retry) ->
                // ReportFailure(Cancelled) directly from CancelRequested (hits validate.rs:892-893)!
                // Then 513th late notification across session -> SessionLateNotificationLimitExceeded!
                assert!(st_lim.apply(Proposal::new(lev()?, Command::RequestCancel { job: cur_j })).is_ok());
                assert!(st_lim.apply(Proposal::new(lev()?, Command::MarkInDoubt { job: cur_j })).is_ok());
                assert!(matches!(
                    st_lim.apply(Proposal::new(
                        lev()?,
                        Command::RecordRetryEvidence { job: cur_j, evidence: ev_witness },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(_)))
                ));
                assert!(matches!(
                    st_lim.apply(Proposal::new(
                        lev()?,
                        Command::RetryJob {
                            superseded: cur_j,
                            replacement: JobId::const_new::<99>(),
                            evidence_event: last_ev_id,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(_)))
                ));
                assert!(
                    st_lim
                        .apply(Proposal::new(
                            lev()?,
                            Command::ReportFailure { job: cur_j, reason: FailureKind::Cancelled },
                        ))
                        .is_ok()
                );
                assert!(matches!(
                    st_lim.apply(Proposal::new(
                        lev()?,
                        Command::RecordLateNotification {
                            job: cur_j,
                            detail: "session-limit".to_owned(),
                        },
                    )),
                    Err(Refusal::DomainRejected(
                        KernelError::SessionLateNotificationLimitExceeded { .. }
                    ))
                ));

                // ObservedCancellationForbidsSuccess + ReportFailure(Cancelled) directly from Running (validate.rs:895)!
                let mut st_can = ExecutionState::new();
                let wf_can = atomic_wf(cap_raw)?;
                assert!(
                    st_can
                        .apply(Proposal::new(
                            EventId::try_new(3, 1).ok()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_can.clone(),
                                initial_context_id: c1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_can
                        .apply(Proposal::new(
                            EventId::try_new(3, 2).ok()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_can
                        .apply(Proposal::new(
                            EventId::try_new(3, 3).ok()?,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_can
                        .apply(Proposal::new(EventId::try_new(3, 4).ok()?, Command::MarkRunning { job: j1 }))
                        .is_ok()
                );
                // Clone to test BOTH direct ReportFailure(Cancelled) from Running AND ObservedCancellationForbidsSuccess!
                let mut st_can_direct = st_can.clone();
                assert!(
                    st_can_direct
                        .apply(Proposal::new(
                            EventId::try_new(3, 5).ok()?,
                            Command::ReportFailure { job: j1, reason: FailureKind::Cancelled },
                        ))
                        .is_ok()
                );
                let req_ev = EventId::try_new(3, 5).ok()?;
                assert!(st_can.apply(Proposal::new(req_ev, Command::RequestCancel { job: j1 })).is_ok());
                assert!(
                    st_can
                        .apply(Proposal::new(
                            EventId::try_new(3, 6).ok()?,
                            Command::AcknowledgeCancel { job: j1, cancel_event: req_ev },
                        ))
                        .is_ok()
                );
                assert!(matches!(
                    st_can.apply(Proposal::new(
                        EventId::try_new(3, 7).ok()?,
                        Command::ReportSuccess {
                            job: j1,
                            outcome: g1,
                            output_context_id: ContextId::const_new::<2>(),
                            proposed_expansion: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::ObservedCancellationForbidsSuccess(_)))
                ));

                // EventCapacity::try_from_usize(1) -> state.rs:325 (rejected capacity) & state.rs:340 (admit capacity)!
                let mut st_cap = ExecutionState::with_max_events(EventCapacity::try_from_usize(1)?);
                assert!(
                    st_cap
                        .apply(Proposal::new(
                            EventId::try_new(4, 1).ok()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_can.clone(),
                                initial_context_id: c1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                // First rejected fills the 1-slot rejected log; second hits CapacityExceeded (state.rs:325)!
                assert!(matches!(
                    st_cap.apply(Proposal::new(
                        EventId::try_new(4, 2).ok()?,
                        Command::MarkRunning { job: j1 },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownJob(_)))
                ));
                assert_eq!(
                    st_cap.apply(Proposal::new(
                        EventId::try_new(4, 4).ok()?,
                        Command::MarkRunning { job: j1 },
                    )),
                    Err(Refusal::CapacityExceeded)
                );
                assert_eq!(
                    st_cap.apply(Proposal::new(
                        EventId::try_new(4, 3).ok()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    )),
                    Err(Refusal::CapacityExceeded)
                );

                // Forged replay facts: UnknownJob, UnknownTransition, token arity mismatch, missing token,
                // UnknownScope (CompositeExited), and ReplayLogMismatch (*witnessed.fact() != *fact)!
                let start_fact = state.event_log().accepted()[0].clone();
                let make_forged = |id: EventId, fact: Fact| -> Option<symbiote_event_log::Accepted<Fact>> {
                    let mut log = symbiote_event_log::EventLog::new();
                    drop(log.restore_accepted(start_fact.id(), start_fact.payload().clone()).ok()?);
                    log.restore_accepted(id, fact).ok()
                };
                let e_f = EventId::try_new(1, 2).ok()?;
                let f_unk_job = make_forged(
                    e_f,
                    Fact::JobSubmitted {
                        job: JobId::const_new::<99>(),
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                        causes: vec![start_fact.id()],
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[start_fact.clone(), f_unk_job]),
                    Err(KernelError::UnknownJob(_))
                ));
                let f_unk_tr = make_forged(
                    e_f,
                    Fact::JobCreated {
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        job: j1,
                        transition: t3,
                        input_tokens: vec![(PortKind::Dependency, KernelToken::new(start_fact.id(), c1, g1))],
                        causes: vec![start_fact.id()],
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[start_fact.clone(), f_unk_tr]),
                    Err(KernelError::Petri(FireError::UnknownTransition(_)))
                ));
                let f_arity = make_forged(
                    e_f,
                    Fact::JobCreated {
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        job: j1,
                        transition: t1,
                        input_tokens: Vec::new(),
                        causes: vec![start_fact.id()],
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[start_fact.clone(), f_arity]),
                    Err(KernelError::ReplayLogMismatch(_))
                ));
                let f_wrong_tok = make_forged(
                    e_f,
                    Fact::JobCreated {
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        job: j1,
                        transition: t1,
                        input_tokens: vec![(
                            PortKind::Dependency,
                            KernelToken::new(start_fact.id(), ContextId::const_new::<77>(), g1),
                        )],
                        causes: vec![start_fact.id()],
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[start_fact.clone(), f_wrong_tok]),
                    Err(KernelError::ReplayLogMismatch(_))
                ));
                let f_unk_scope = make_forged(
                    e_f,
                    Fact::CompositeExited {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope: ScopeInstanceId::const_new::<88>(),
                        exit_token: KernelToken::new(start_fact.id(), c1, g1),
                        causes: vec![start_fact.id()],
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[start_fact.clone(), f_unk_scope]),
                    Err(KernelError::UnknownScope(_))
                ));
                // Mismatched causes on Fact::JobCreated -> *witnessed.fact() != *fact -> state.rs:427!
                let f_mismatch = make_forged(
                    e_f,
                    Fact::JobCreated {
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        job: j1,
                        transition: t1,
                        input_tokens: vec![(PortKind::Dependency, KernelToken::new(start_fact.id(), c1, g1))],
                        causes: Vec::new(),
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[start_fact, f_mismatch]),
                    Err(KernelError::ReplayLogMismatch(_))
                ));

                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

        #[test]
        fn closing_edges_for_state_validation_replay_continuations_and_view_invariants(
            cap_raw in 1u16..=8,
            g_raw in 1u16..=8,
        ) {
            let checked = (|| -> Option<()> {
                let cap = CapabilityId::try_from_u16(cap_raw)?;
                let g1 = GuardTag::try_from_u16(g_raw)?;
                let g2 = GuardTag::try_from_u16(if g_raw == 1 { 2 } else { 1 })?;
                let s1 = SessionId::const_new::<1>();
                let s2 = SessionId::const_new::<2>();
                let s_unk = SessionId::const_new::<99>();
                let sc_unk = ScopeInstanceId::const_new::<99>();
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let t1 = TransitionId::const_new::<1>();
                let t2 = TransitionId::const_new::<2>();
                let t3 = TransitionId::const_new::<3>();
                let c1 = ContextId::const_new::<1>();
                let c2 = ContextId::const_new::<2>();
                let c3 = ContextId::const_new::<3>();
                let c4 = ContextId::const_new::<4>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();

                // 1) Created -> Failed/Cancelled directly (apply.rs:248 was_created && next != Submitted),
                //    plus Terminal place in unmatched_guarded_tokens (view.rs:732),
                //    plus multi-session view filters (view.rs:180, 198, 378, 386, 408, 409, 565).
                let wf_term = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p3],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p2,
                    vec![p3],
                )
                .ok()?;
                let mut st1 = ExecutionState::new();
                let mut seq1 = 1u64;
                let mut ev1 = || EventId::try_new(1, { let s = seq1; seq1 += 1; s }).ok();
                assert!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::StartSession {
                            session: s1,
                            workflow: wf_term.clone(),
                            initial_context_id: c1,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    ))
                    .is_ok()
                );
                // session_has_ready_work when ready_atomic_transitions is non-empty (view.rs:386)!
                assert!(st1.view().session_has_ready_work(s1));
                // retry_evidence on unknown event -> None (view.rs:565).
                assert_eq!(st1.view().retry_evidence(j1, EventId::try_new(9, 9).ok()?), None);
                // StartSession with context owned by s1 -> ContextOwnershipViolation (validate.rs:213)!
                assert!(matches!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::StartSession {
                            session: s2,
                            workflow: wf_term.clone(),
                            initial_context_id: c1,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::StartSession {
                            session: s2,
                            workflow: wf_term,
                            initial_context_id: c2,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    ))
                    .is_ok()
                );
                // Unknown session on CompleteSession & CancelSession (validate.rs:243, 273).
                assert!(matches!(
                    st1.apply(Proposal::new(ev1()?, Command::CompleteSession { session: s_unk })),
                    Err(Refusal::DomainRejected(KernelError::UnknownSession(_)))
                ));
                assert!(matches!(
                    st1.apply(Proposal::new(ev1()?, Command::CancelSession { session: s_unk })),
                    Err(Refusal::DomainRejected(KernelError::UnknownSession(_)))
                ));
                // Unknown scope on CreateJob, EnterComposite, AdmitSplice (validate.rs:324, 378, 958).
                assert!(matches!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::CreateJob {
                            scope: sc_unk,
                            job: j1,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownScope(_)))
                ));
                assert!(matches!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::EnterComposite {
                            parent_scope: sc_unk,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: t1,
                            selected_indices: vec![0],
                            entry_context_id: c1,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownScope(_)))
                ));
                assert!(matches!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::AdmitSplice {
                            scope: sc_unk,
                            source_result_event: EventId::try_new(9, 9).ok()?,
                            new_revision: RevisionId::const_new::<2>(),
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownScope(_)))
                ));
                // EnterComposite on enabled atomic transition -> ExpectedCompositeTransition (validate.rs:390)!
                assert!(matches!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: t1,
                            selected_indices: vec![0],
                            entry_context_id: c1,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::ExpectedCompositeTransition(_)))
                ));

                // Create j1 for s1 (index 0) and j2 for s2 (index 0 after j1 consumes s1's token):
                assert!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    ))
                    .is_ok()
                );
                // is_session_drained(s1) with has_open_job == true (view.rs:409)!
                assert!(!st1.view().is_session_drained(s1));
                assert!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j2,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    ))
                    .is_ok()
                );
                // ReportFailure directly from Created on j1 (hits apply.rs:248 was_created && next != Submitted)!
                assert!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::ReportFailure { job: j1, reason: FailureKind::Cancelled },
                    ))
                    .is_ok()
                );
                // Multi-session queries with j1 (s1, closed) and j2 (s2, open) hit BOTH True/False branches in view.rs:180, 198, 378, 408!
                assert_eq!(st1.view().session_open_jobs(s1).len(), 0);
                assert_eq!(st1.view().session_open_jobs(s2).len(), 1);
                assert_eq!(st1.view().submittable_created_jobs().len(), 1);
                assert_eq!(st1.view().session_admission_count(s1), 0);
                assert_eq!(st1.view().session_admission_count(s2), 0);
                assert!(st1.view().is_session_drained(s1));
                assert!(!st1.view().is_session_drained(s2));

                // Finish j2 so a token sits on Terminal place p3 -> unmatched_guarded_tokens hits view.rs:732!
                assert!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ))
                    .is_ok()
                );
                assert!(st1.apply(Proposal::new(ev1()?, Command::MarkRunning { job: j2 })).is_ok());
                // ReportSuccess with context owned by s1 -> ContextOwnershipViolation (validate.rs:823)!
                assert!(matches!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::ReportSuccess {
                            job: j2,
                            outcome: g1,
                            output_context_id: c1,
                            proposed_expansion: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(
                    st1.apply(Proposal::new(
                        ev1()?,
                        Command::ReportSuccess {
                            job: j2,
                            outcome: g1,
                            output_context_id: c3,
                            proposed_expansion: None,
                        },
                    ))
                    .is_ok()
                );
                assert_eq!(st1.view().unmatched_guarded_tokens().len(), 0);

                // 2) Cancelled session rejections (CreateJob, SubmitJob, RetryJob, EnterComposite, RejectCompositeEntry)
                //    + cross-session token mix on EnterComposite & RejectCompositeEntry
                //    + child-scope RejectCompositeEntry (ScopeRole::Child, validate.rs:449)
                //    + InvalidRecord via apply_with_contexts (apply.rs:632)
                //    + apply_with_contexts domain error (state.rs:298), missing context on EnterComposite & ReportSuccess (apply.rs:597, 692),
                //    + derive_composite_entry_input bad index & missing ctx (view.rs:615, 619).
                let leaf = atomic_wf(cap_raw)?;
                let nested_comp_child = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2],
                        vec![
                            Transition::try_composite(
                                t2,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                leaf.clone(),
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let wf_comp2 = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3],
                        vec![
                            Transition::try_composite(
                                t1,
                                vec![InputPort::dependency(p1, None), InputPort::dependency(p1, None)],
                                vec![p2],
                                nested_comp_child,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                t3,
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p3,
                    Vec::new(),
                )
                .ok()?;
                let mut store = ContextStore::<u8>::new();
                let sc1 = store.intern(Context::try_new(vec![1u8]).ok()?).ok()?;
                let sc2 = store.intern(Context::try_new(vec![2u8]).ok()?).ok()?;
                let sc3 = store.intern(Context::try_new(vec![1u8, 2u8]).ok()?).ok()?;
                let mut st2 = ExecutionState::new();
                let mut seq2 = 1u64;
                let mut ev2 = || EventId::try_new(2, { let s = seq2; seq2 += 1; s }).ok();
                assert!(
                    st2.apply_with_contexts(
                        Proposal::new(
                            ev2()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_comp2.clone(),
                                initial_context_id: sc1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ),
                        &store,
                    )
                    .is_ok()
                );
                assert!(
                    st2.apply_with_contexts(
                        Proposal::new(
                            ev2()?,
                            Command::StartSession {
                                session: s2,
                                workflow: wf_comp2,
                                initial_context_id: sc2,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ),
                        &store,
                    )
                    .is_ok()
                );
                // apply_with_contexts domain rejection (state.rs:298)!
                assert!(matches!(
                    st2.apply_with_contexts(
                        Proposal::new(ev2()?, Command::MarkRunning { job: j1 }),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::UnknownJob(_)))
                ));
                // Cross-session token mix on EnterComposite & RejectCompositeEntry (validate.rs:392, 462)!
                assert!(matches!(
                    st2.apply(Proposal::new(
                        ev2()?,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: t1,
                            selected_indices: vec![0, 1],
                            entry_context_id: sc3,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CrossSessionTokenMix { .. }))
                ));
                assert!(matches!(
                    st2.apply(Proposal::new(
                        ev2()?,
                        Command::RejectCompositeEntry {
                            parent_scope: ROOT_SCOPE_ID,
                            transition: t1,
                            selected_indices: vec![0, 1],
                            reason: CompositeEntryRejectionReason::RecordTooLarge,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CrossSessionTokenMix { .. }))
                ));

                // Single-port composite for cancelled-session checks + child-scope RejectCompositeEntry(InvalidRecord)!
                let wf_one_comp = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2],
                        vec![
                            Transition::try_composite(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                WorkflowNet::try_new(
                                    PetriNet::try_new(
                                        vec![p1, p2],
                                        vec![
                                            Transition::try_composite(
                                                t2,
                                                vec![InputPort::dependency(p1, None)],
                                                vec![p2],
                                                leaf.clone(),
                                            )
                                            .ok()?,
                                        ],
                                    )
                                    .ok()?,
                                    p1,
                                    p2,
                                    Vec::new(),
                                )
                                .ok()?,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let mut st_c = ExecutionState::new();
                let mut seqc = 1u64;
                let mut evc = || EventId::try_new(3, { let s = seqc; seqc += 1; s }).ok();
                assert!(
                    st_c.apply_with_contexts(
                        Proposal::new(
                            evc()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_one_comp.clone(),
                                initial_context_id: sc1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ),
                        &store,
                    )
                    .is_ok()
                );
                assert!(
                    st_c.apply_with_contexts(
                        Proposal::new(
                            evc()?,
                            Command::StartSession {
                                session: s2,
                                workflow: wf_one_comp,
                                initial_context_id: sc2,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ),
                        &store,
                    )
                    .is_ok()
                );
                // EnterComposite with entry_context_id owned by s2 -> validate.rs:394!
                assert!(matches!(
                    st_c.apply(Proposal::new(
                        evc()?,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            transition: t1,
                            selected_indices: vec![0],
                            entry_context_id: sc2,
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                // EnterComposite via apply_with_contexts when consumed token context missing (apply.rs:597)!
                let mut partial_store = ContextStore::<u8>::new();
                let _ = partial_store.intern(Context::try_new(vec![1u8]).ok()?); // sc1 present
                let empty_store = ContextStore::<u8>::new();
                assert!(matches!(
                    st_c.apply_with_contexts(
                        Proposal::new(
                            evc()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: t1,
                                selected_indices: vec![0],
                                entry_context_id: sc1,
                            },
                        ),
                        &empty_store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));
                // Also derive_composite_entry_input with bad selected_indices (view.rs:615) & missing ctx (view.rs:619)!
                let ready_c = st_c.view().ready_composite_entries();
                let mut bad_idx_ready = ready_c[0].clone();
                bad_idx_ready.selected_indices = vec![99];
                assert!(st_c.view().derive_composite_entry_input(&bad_idx_ready, &store).is_err());
                assert!(matches!(
                    st_c.view().derive_composite_entry_input(&ready_c[0], &empty_store),
                    Err(KernelError::MissingContext(_))
                ));

                // Enter child scope 2 for s1, then RejectCompositeEntry(InvalidRecord) inside child scope (validate.rs:449, apply.rs:632)!
                let child_sc = ScopeInstanceId::const_new::<2>();
                assert!(
                    st_c.apply_with_contexts(
                        Proposal::new(
                            evc()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: child_sc,
                                transition: t1,
                                selected_indices: vec![0],
                                entry_context_id: sc1,
                            },
                        ),
                        &store,
                    )
                    .is_ok()
                );
                assert!(
                    st_c.apply_with_contexts(
                        Proposal::new(
                            evc()?,
                            Command::RejectCompositeEntry {
                                parent_scope: child_sc,
                                transition: t2,
                                selected_indices: vec![0],
                                reason: CompositeEntryRejectionReason::InvalidRecord,
                            },
                        ),
                        &store,
                    )
                    .is_ok()
                );
                // Cancel s2 -> EnterComposite & RejectCompositeEntry on cancelled session (validate.rs:393, 463)!
                assert!(st_c.apply(Proposal::new(evc()?, Command::CancelSession { session: s2 })).is_ok());
                assert!(matches!(
                    st_c.apply(Proposal::new(
                        evc()?,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope: ScopeInstanceId::const_new::<3>(),
                            transition: t1,
                            selected_indices: vec![0],
                            entry_context_id: sc2,
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(matches!(
                    st_c.apply(Proposal::new(
                        evc()?,
                        Command::RejectCompositeEntry {
                            parent_scope: ROOT_SCOPE_ID,
                            transition: t1,
                            selected_indices: vec![0],
                            reason: CompositeEntryRejectionReason::RecordTooLarge,
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));

                // Cancelled-session CreateJob, SubmitJob, RetryJob (validate.rs:339, 580, 707) + ReportSuccess missing input ctx (apply.rs:692)!
                let mut st_cs = ExecutionState::new();
                let mut seqcs = 1u64;
                let mut evcs = || EventId::try_new(4, { let s = seqcs; seqcs += 1; s }).ok();
                let wf_two_tok = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p2],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                t2,
                                vec![InputPort::dependency(p2, None), InputPort::dependency(p2, None)],
                                vec![p3],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p3,
                    Vec::new(),
                )
                .ok()?;
                assert!(
                    st_cs
                        .apply(Proposal::new(
                            evcs()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_two_tok,
                                initial_context_id: sc1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_cs
                        .apply(Proposal::new(
                            evcs()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_cs
                        .apply(Proposal::new(
                            evcs()?,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_cs.apply(Proposal::new(evcs()?, Command::MarkRunning { job: j1 })).is_ok());
                // ReportSuccess with apply_with_contexts where output_context_id IS present in a store that lacks input sc1 (apply.rs:692)!
                let mut out_only_store = ContextStore::<u8>::new();
                let _ = out_only_store.intern(Context::try_new(vec![9u8]).ok()?);
                // Use store with sc1 missing? Since intern starts at 1, put [9u8] at id 1, [1,2] at id 2, and start a fresh state with initial_context_id = c4 (missing)!
                assert!(
                    st_cs
                        .apply(Proposal::new(
                            evcs()?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: sc3,
                                proposed_expansion: None,
                            },
                        ))
                        .is_ok()
                );
                // Now p2 has TWO IDENTICAL tokens -> firing 2-port t2 and replaying hits replay.rs:277:37 (`used.contains`)!
                assert!(
                    st_cs
                        .apply(Proposal::new(
                            evcs()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j2,
                                transition: t2,
                                selected_indices: vec![0, 1],
                            },
                        ))
                        .is_ok()
                );
                assert!(ExecutionState::replay(st_cs.event_log().accepted()).is_ok());

                // Separate small state for cancelled-session CreateJob/SubmitJob/RetryJob + ReportSuccess missing input ctx!
                let mut st_can_s = ExecutionState::new();
                let mut seqx = 1u64;
                let mut evx = || EventId::try_new(5, { let s = seqx; seqx += 1; s }).ok();
                assert!(
                    st_can_s
                        .apply(Proposal::new(
                            evx()?,
                            Command::StartSession {
                                session: s1,
                                workflow: leaf.clone(),
                                initial_context_id: c4, // missing from `store`!
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                let mut st_can_create = st_can_s.clone();
                assert!(st_can_create.apply(Proposal::new(evx()?, Command::CancelSession { session: s1 })).is_ok());
                assert!(matches!(
                    st_can_create.apply(Proposal::new(
                        evx()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(
                    st_can_s
                        .apply(Proposal::new(
                            evx()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                let mut st_can_sub = st_can_s.clone();
                assert!(st_can_sub.apply(Proposal::new(evx()?, Command::CancelSession { session: s1 })).is_ok());
                assert!(matches!(
                    st_can_sub.apply(Proposal::new(
                        evx()?,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                assert!(
                    st_can_s
                        .apply(Proposal::new(
                            evx()?,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                let mut st_can_retry = st_can_s.clone();
                assert!(st_can_retry.apply(Proposal::new(evx()?, Command::MarkInDoubt { job: j1 })).is_ok());
                let rev_ev = evx()?;
                assert!(
                    st_can_retry
                        .apply(Proposal::new(
                            rev_ev,
                            Command::RecordRetryEvidence {
                                job: j1,
                                evidence: RetrySafetyEvidence::typed_semantics(
                                    RetryWitnessId::const_new::<1>(),
                                ),
                            },
                        ))
                        .is_ok()
                );
                assert!(st_can_retry.apply(Proposal::new(evx()?, Command::CancelSession { session: s1 })).is_ok());
                assert!(matches!(
                    st_can_retry.apply(Proposal::new(
                        evx()?,
                        Command::RetryJob {
                            superseded: j1,
                            replacement: j2,
                            evidence_event: rev_ev,
                        },
                    )),
                    Err(Refusal::DomainRejected(_))
                ));
                // ReportSuccess with `store` containing output sc1 but missing input c4 (apply.rs:692)!
                assert!(st_can_s.apply(Proposal::new(evx()?, Command::MarkRunning { job: j1 })).is_ok());
                assert!(matches!(
                    st_can_s.apply_with_contexts(
                        Proposal::new(
                            evx()?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: sc1,
                                proposed_expansion: None,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));

                // Single-dep token with missing ancestor context.
                let mut cj_store = ContextStore::<u8>::new();
                let cjr = cj_store.intern(Context::try_new(vec![1u8]).ok()?).ok()?;
                let mut st_anc = ExecutionState::new();
                let e_a1 = EventId::try_new(8, 1).ok()?;
                let e_a2 = EventId::try_new(8, 2).ok()?;
                let e_a3 = EventId::try_new(8, 3).ok()?;
                let e_a4 = EventId::try_new(8, 4).ok()?;
                let e_a5 = EventId::try_new(8, 5).ok()?;
                let wf_chain = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                t2,
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p3,
                    Vec::new(),
                )
                .ok()?;
                assert!(
                    st_anc
                        .apply(Proposal::new(
                            e_a1,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_chain,
                                initial_context_id: ContextId::const_new::<999>(), // ancestor missing from cj_store!
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_anc
                        .apply(Proposal::new(
                            e_a2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_anc
                        .apply(Proposal::new(
                            e_a3,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_anc.apply(Proposal::new(e_a4, Command::MarkRunning { job: j1 })).is_ok());
                assert!(
                    st_anc
                        .apply(Proposal::new(
                            e_a5,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: cjr, // direct ctx IS in cj_store, ancestor c4 is NOT!
                                proposed_expansion: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_anc
                        .apply(Proposal::new(
                            EventId::try_new(8, 6).ok()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j2,
                                transition: t2,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(matches!(
                    st_anc.derive_effective_input(j2, &cj_store),
                    Err(KernelError::MissingContext(_))
                ));

                // VerifiedContributions join overflow (context_join.rs:105)!
                let half_plus = (MAX_CONTEXT_ITEMS / 2) + 1;
                let mut ov_store = ContextStore::<u8>::new();
                let ov_r = ov_store.intern(Context::try_new(vec![0u8]).ok()?).ok()?;
                let mut lv = vec![0u8];
                lv.extend(std::iter::repeat_n(1u8, half_plus));
                let mut rv = vec![0u8];
                rv.extend(std::iter::repeat_n(2u8, half_plus));
                let ov_l = ov_store.intern(Context::try_new(lv).ok()?).ok()?;
                let ov_ri = ov_store.intern(Context::try_new(rv).ok()?).ok()?;
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let t4 = TransitionId::const_new::<4>();
                let wf_ov = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4, p5, p6],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p3],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                t2,
                                vec![InputPort::dependency(p2, None)],
                                vec![p4],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                t3,
                                vec![InputPort::dependency(p3, None)],
                                vec![p5],
                                cap,
                            )
                            .ok()?,
                            Transition::try_composite(
                                t4,
                                vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                                vec![p6],
                                leaf.clone(),
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p6,
                    Vec::new(),
                )
                .ok()?;
                let mut st_ov = ExecutionState::new();
                let mut ov_seq = 1u64;
                let mut ov_ev = || EventId::try_new(11, { let s = ov_seq; ov_seq += 1; s }).ok();
                assert!(
                    st_ov
                        .apply_with_contexts(
                            Proposal::new(
                                ov_ev()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: wf_ov,
                                    initial_context_id: ov_r,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ),
                            &ov_store,
                        )
                        .is_ok()
                );
                for (jid, tid, outc) in [
                    (JobId::const_new::<1>(), t1, ov_r),
                    (JobId::const_new::<2>(), t2, ov_l),
                    (JobId::const_new::<3>(), t3, ov_ri),
                ] {
                    assert!(
                        st_ov
                            .apply_with_contexts(
                                Proposal::new(
                                    ov_ev()?,
                                    Command::CreateJob {
                                        scope: ROOT_SCOPE_ID,
                                        job: jid,
                                        transition: tid,
                                        selected_indices: vec![0],
                                    },
                                ),
                                &ov_store,
                            )
                            .is_ok()
                    );
                    assert!(
                        st_ov
                            .apply_with_contexts(
                                Proposal::new(
                                    ov_ev()?,
                                    Command::SubmitJob {
                                        job: jid,
                                        deadline_epoch_ms: None,
                                        producer_descriptor_id: None,
                                    },
                                ),
                                &ov_store,
                            )
                            .is_ok()
                    );
                    assert!(
                        st_ov
                            .apply_with_contexts(
                                Proposal::new(ov_ev()?, Command::MarkRunning { job: jid }),
                                &ov_store,
                            )
                            .is_ok()
                    );
                    assert!(
                        st_ov
                            .apply_with_contexts(
                                Proposal::new(
                                    ov_ev()?,
                                    Command::ReportSuccess {
                                        job: jid,
                                        outcome: g1,
                                        output_context_id: outc,
                                        proposed_expansion: None,
                                    },
                                ),
                                &ov_store,
                            )
                            .is_ok()
                    );
                }
                let rc_ov = st_ov.view().ready_composite_entries();
                assert!(matches!(
                    st_ov.view().derive_composite_entry_input(&rc_ov[0], &ov_store),
                    Err(KernelError::Context(_))
                ));

                // 4) Nested continuation emitting into outer Continuation(0) interior place (model.rs:192)
                //    + splice_isolated_with_reservation error (model.rs:258)!
                let wf_inad_iso = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p3],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p2,
                    vec![p3],
                )
                .ok()?;
                let child_indeg2 = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, Some(g1))],
                                vec![p2],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                t2,
                                vec![InputPort::dependency(p1, Some(g2))],
                                vec![p2],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let mut st_iso = ExecutionState::new();
                let mut iseq = 1u64;
                let mut iev = || EventId::try_new(12, { let s = iseq; iseq += 1; s }).ok();
                for (sid, cid) in [(s1, c1), (s2, c2)] {
                    assert!(
                        st_iso
                            .apply(Proposal::new(
                                iev()?,
                                Command::StartSession {
                                    session: sid,
                                    workflow: wf_inad_iso.clone(),
                                    initial_context_id: cid,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ))
                            .is_ok()
                    );
                }
                // s1 splices t1 validly -> marks t1 in spliced_targets!
                assert!(
                    st_iso
                        .apply(Proposal::new(
                            iev()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_iso
                        .apply(Proposal::new(
                            iev()?,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_iso.apply(Proposal::new(iev()?, Command::MarkRunning { job: j1 })).is_ok());
                let sp_iso1 = iev()?;
                assert!(
                    st_iso
                        .apply(Proposal::new(
                            sp_iso1,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: c3,
                                proposed_expansion: Some(leaf.clone()),
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_iso
                        .apply(Proposal::new(
                            iev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: sp_iso1,
                                new_revision: RevisionId::const_new::<2>(),
                            },
                        ))
                        .is_ok()
                );
                // s2 fires already-spliced t1 with inadmissible child_indeg2 -> splice_isolated_with_reservation Err (model.rs:258)!
                assert!(
                    st_iso
                        .apply(Proposal::new(
                            iev()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j2,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok()
                );
                assert!(
                    st_iso
                        .apply(Proposal::new(
                            iev()?,
                            Command::SubmitJob {
                                job: j2,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(st_iso.apply(Proposal::new(iev()?, Command::MarkRunning { job: j2 })).is_ok());
                let sp_iso2 = iev()?;
                assert!(
                    st_iso
                        .apply(Proposal::new(
                            sp_iso2,
                            Command::ReportSuccess {
                                job: j2,
                                outcome: g1,
                                output_context_id: c4,
                                proposed_expansion: Some(child_indeg2),
                            },
                        ))
                        .is_ok()
                );
                assert_eq!(
                    st_iso.view().pending_splice_admissibility(ROOT_SCOPE_ID, sp_iso2),
                    Some(SpliceAdmissibility::Inadmissible)
                );

                // Nested Continuation(1) emitting into Continuation(0) interior place (model.rs:192)!
                // cont_mid: cp1 --ct_fork--> [cp2, cp2]; cp2 --ct_int--> cp3; cp3 --ct_end--> cp4.
                let cont_mid = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p2],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                t2,
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                cap,
                            )
                            .ok()?,
                            Transition::try_atomic(
                                t3,
                                vec![InputPort::dependency(p3, None)],
                                vec![p4],
                                cap,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p4,
                    Vec::new(),
                )
                .ok()?;
                let mut st_nest = ExecutionState::new();
                let mut nseq = 1u64;
                let mut nev = || EventId::try_new(13, { let s = nseq; nseq += 1; s }).ok();
                let mut nj = 1u64;
                let mut njob = || JobId::try_from_u64({ let v = nj; nj += 1; v });
                let mut nc = 1u64;
                let mut nctx = || ContextId::try_from_u64({ let v = nc; nc += 1; v });
                let run_one = |st: &mut ExecutionState,
                               nev: &mut dyn FnMut() -> Option<EventId>,
                               njob: &mut dyn FnMut() -> Option<JobId>,
                               nctx: &mut dyn FnMut() -> Option<ContextId>,
                               ready: ReadyTransition,
                               exp: Option<WorkflowNet<CapabilityId, GuardTag>>|
                 -> Option<EventId> {
                    let j = njob()?;
                    let oc = nctx()?;
                    assert!(
                        st.apply(Proposal::new(
                            nev()?,
                            Command::CreateJob {
                                scope: ready.scope,
                                job: j,
                                transition: ready.transition,
                                selected_indices: ready.selected_indices,
                            },
                        ))
                        .is_ok()
                    );
                    assert!(
                        st.apply(Proposal::new(
                            nev()?,
                            Command::SubmitJob {
                                job: j,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok()
                    );
                    assert!(st.apply(Proposal::new(nev()?, Command::MarkRunning { job: j })).is_ok());
                    let se = nev()?;
                    assert!(
                        st.apply(Proposal::new(
                            se,
                            Command::ReportSuccess {
                                job: j,
                                outcome: g1,
                                output_context_id: oc,
                                proposed_expansion: exp,
                            },
                        ))
                        .is_ok()
                    );
                    Some(se)
                };
                for sid in [s1, s2] {
                    let ic = nctx()?;
                    assert!(
                        st_nest
                            .apply(Proposal::new(
                                nev()?,
                                Command::StartSession {
                                    session: sid,
                                    workflow: leaf.clone(),
                                    initial_context_id: ic,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ))
                            .is_ok()
                    );
                }
                // s1 splices t1 -> Active structural splice (rev 2).
                let r1 = st_nest.view().ready_atomic_transitions().into_iter().find(|r| r.session_id == s1)?;
                let e_n1 = run_one(&mut st_nest, &mut nev, &mut njob, &mut nctx, r1, Some(leaf.clone()))?;
                assert!(
                    st_nest
                        .apply(Proposal::new(
                            nev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: e_n1,
                                new_revision: RevisionId::const_new::<2>(),
                            },
                        ))
                        .is_ok()
                );
                // s2 splices t1 -> Continuation(0) with cont_mid (rev 3).
                let r2 = st_nest.view().ready_atomic_transitions().into_iter().find(|r| r.session_id == s2)?;
                let e_n2 = run_one(&mut st_nest, &mut nev, &mut njob, &mut nctx, r2, Some(cont_mid))?;
                assert!(
                    st_nest
                        .apply(Proposal::new(
                            nev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: e_n2,
                                new_revision: RevisionId::const_new::<3>(),
                            },
                        ))
                        .is_ok()
                );
                // Inside Continuation(0): fire ct_fork -> puts 2 tokens on cp2.
                let rf = st_nest.view().ready_atomic_transitions().into_iter().find(|r| r.session_id == s2)?;
                let _ = run_one(&mut st_nest, &mut nev, &mut njob, &mut nctx, rf, None)?;
                // Fire ct_int (outputs to INTERIOR place cp3!) twice: 1st structural splice (rev 4), 2nd isolated Continuation(1) (rev 5)!
                let ri1 = st_nest.view().ready_atomic_transitions().into_iter().find(|r| r.session_id == s2)?;
                let e_n3 = run_one(&mut st_nest, &mut nev, &mut njob, &mut nctx, ri1.clone(), Some(leaf.clone()))?;
                assert!(
                    st_nest
                        .apply(Proposal::new(
                            nev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: e_n3,
                                new_revision: RevisionId::const_new::<4>(),
                            },
                        ))
                        .is_ok()
                );
                let ri2 = st_nest
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .find(|r| r.session_id == s2 && r.transition == ri1.transition)?;
                let e_n4 = run_one(&mut st_nest, &mut nev, &mut njob, &mut nctx, ri2, Some(leaf))?;
                assert!(
                    st_nest
                        .apply(Proposal::new(
                            nev()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: e_n4,
                                new_revision: RevisionId::const_new::<5>(),
                            },
                        ))
                        .is_ok()
                );
                // Drain s2 -> Continuation(1) exits directly into Continuation(0)'s interior place cp3 (model.rs:192)!
                while let Some(r) = st_nest.view().ready_atomic_transitions().into_iter().find(|r| r.session_id == s2) {
                    let _ = run_one(&mut st_nest, &mut nev, &mut njob, &mut nctx, r, None)?;
                }
                assert!(st_nest.view().is_session_exited(s2));

                // 5) Remaining replay & replay_with_contexts error edges (state.rs:409, 411; replay.rs:18-19, 38, 57, 90, 259)!
                let base_start = st_c.event_log().accepted()[0].clone();
                let mk = |id: EventId, fact: Fact| -> Option<symbiote_event_log::Accepted<Fact>> {
                    let mut log = symbiote_event_log::EventLog::new();
                    drop(log.restore_accepted(base_start.id(), base_start.payload().clone()).ok()?);
                    log.restore_accepted(id, fact).ok()
                };
                let ef = EventId::try_new(3, 99).ok()?;
                // replay.rs:18-19 + state.rs:409: forged Fact::JobRunning with unknown JobId -> UnknownJob!
                let f_run_unk = mk(
                    ef,
                    Fact::JobRunning { job: JobId::const_new::<88>(), causes: vec![base_start.id()] },
                )?;
                assert!(matches!(
                    ExecutionState::replay_with_contexts(&[base_start.clone(), f_run_unk], &store),
                    Err(KernelError::UnknownJob(_))
                ));
                // state.rs:411: forged duplicate StartSession -> validate_command_with_mode Err in replay_with_contexts!
                let f_dup_start = mk(ef, base_start.payload().clone())?;
                assert!(matches!(
                    ExecutionState::replay_with_contexts(&[base_start.clone(), f_dup_start], &store),
                    Err(KernelError::SessionAlreadyStarted)
                ));
                // replay.rs:38 + replay.rs:259: Fact::CompositeEntered with unknown parent_scope!
                let f_ce_unk = mk(
                    ef,
                    Fact::CompositeEntered {
                        parent_scope: sc_unk,
                        parent_revision: INITIAL_REVISION_ID,
                        child_scope: ScopeInstanceId::const_new::<2>(),
                        transition: t1,
                        consumed_tokens: vec![KernelToken::new(base_start.id(), sc1, g1)],
                        entry_context_id: sc1,
                        entry_outcome: g1,
                        causes: vec![base_start.id()],
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[base_start.clone(), f_ce_unk]),
                    Err(KernelError::UnknownScope(_))
                ));
                // replay.rs:57: Fact::CompositeEntryRejected with bad consumed_tokens!
                let f_cr_bad = mk(
                    ef,
                    Fact::CompositeEntryRejected {
                        parent_scope: ROOT_SCOPE_ID,
                        parent_revision: INITIAL_REVISION_ID,
                        transition: t1,
                        consumed_tokens: Vec::new(),
                        reason: CompositeEntryRejectionReason::RecordTooLarge,
                        causes: vec![base_start.id()],
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[base_start.clone(), f_cr_bad]),
                    Err(KernelError::ReplayLogMismatch(_))
                ));
                // replay.rs:90: Fact::CancelAcknowledged with empty causes!
                let f_ack_empty = mk(
                    ef,
                    Fact::CancelAcknowledged {
                        job: j1,
                        causes: Vec::new(),
                    },
                )?;
                assert!(matches!(
                    ExecutionState::replay(&[base_start.clone(), f_ack_empty]),
                    Err(KernelError::ReplayLogMismatch(_))
                ));

                // 6) Final monomorphization parity on <u8>, <String>, and view/context_join branches:
                // (a) submittable_created_jobs on a Cancelled session (view.rs:180:21 False branch)
                assert_eq!(st_can_sub.view().submittable_created_jobs().len(), 0);

                // (b) derive_composite_entry_input::<u8> unknown scope (view.rs:608)
                let mut bad_scope_ready = ready_c[0].clone();
                bad_scope_ready.scope = sc_unk;
                assert!(matches!(
                    st_c.view().derive_composite_entry_input(&bad_scope_ready, &store),
                    Err(KernelError::UnknownScope(_))
                ));

                // (c) apply_with_persist_mode hitting CapacityExceeded on BOTH rejected (state.rs:325)
                //     and accepted (state.rs:340) in ONE unified closure instantiation!
                let mut st_cap_p = ExecutionState::with_max_events(EventCapacity::try_from_usize(1)?);
                assert!(matches!(
                    apply_with_persist_mode::<u8>(
                        &mut st_cap_p,
                        Proposal::new(
                            EventId::try_new(14, 1).ok()?,
                            Command::StartSession {
                                session: s1,
                                workflow: leaf_for_p(cap)?,
                                initial_context_id: sc1,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ),
                        Some(&store),
                        false,
                    ),
                    Ok(Ok(_))
                ));
                assert_eq!(
                    apply_with_persist_mode::<u8>(
                        &mut st_cap_p,
                        Proposal::new(EventId::try_new(14, 2).ok()?, Command::MarkRunning { job: j1 }),
                        Some(&store),
                        true,
                    ),
                    Err(())
                );
                assert!(matches!(
                    apply_with_persist_mode::<u8>(
                        &mut st_cap_p,
                        Proposal::new(EventId::try_new(14, 2).ok()?, Command::MarkRunning { job: j1 }),
                        Some(&store),
                        false,
                    ),
                    Ok(Err(Refusal::DomainRejected(_)))
                ));
                assert_eq!(
                    apply_with_persist_mode::<u8>(
                        &mut st_cap_p,
                        Proposal::new(EventId::try_new(14, 3).ok()?, Command::MarkRunning { job: j1 }),
                        Some(&store),
                        false,
                    ),
                    Ok(Err(Refusal::CapacityExceeded))
                );
                assert_eq!(
                    apply_with_persist_mode::<u8>(
                        &mut st_cap_p,
                        Proposal::new(
                            EventId::try_new(14, 4).ok()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ),
                        Some(&store),
                        false,
                    ),
                    Ok(Err(Refusal::CapacityExceeded))
                );

                // (d) replay_with_contexts_and_max_events::<u8> hitting Ok, verify_witnessed_contexts Err, and replay_step Err (state.rs:401)!
                assert!(
                    ExecutionState::replay_with_contexts_and_max_events(
                        st_c.event_log().accepted(),
                        &store,
                        EventCapacity::try_from_usize(1024)?,
                    )
                    .is_ok()
                );
                assert!(
                    ExecutionState::replay_with_contexts_and_max_events(
                        st_c.event_log().accepted(),
                        &empty_store,
                        EventCapacity::try_from_usize(1024)?,
                    )
                    .is_err()
                );
                assert!(
                    ExecutionState::replay_with_contexts_and_max_events(
                        st_c.event_log().accepted(),
                        &store,
                        EventCapacity::try_from_usize(1)?,
                    )
                    .is_err()
                );

                // (e) verify_witnessed_contexts::<u8> (apply.rs:597, 599, 635) + verify_succeed_job_contexts::<u8> (apply.rs:694):
                //     - EnterComposite with entry_context_id present in store, but consumed token context MISSING (apply.rs:597)
                //     - EnterComposite with mismatched entry_context_id on 2-port fan-in (apply.rs:599)
                //     - ExitComposite via apply_with_contexts::<u8> (apply.rs:635)
                //     - ReportSuccess with non-monotonic output_context_id via apply_with_contexts::<u8> (apply.rs:694)
                //     - 0-dependency (control-only) transition via apply_with_contexts::<u8> (context_join.rs:90)
                let wf_ctrl_comp = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2],
                        vec![
                            Transition::try_composite(
                                t1,
                                vec![InputPort::control(p1, None)],
                                vec![p2],
                                leaf_for_p(cap)?,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let mut st_u8 = ExecutionState::new();
                let mut su = 1u64;
                let mut evu = || EventId::try_new(15, { let s = su; su += 1; s }).ok();
                assert!(
                    st_u8
                        .apply_with_contexts(
                            Proposal::new(
                                evu()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: wf_ctrl_comp,
                                    initial_context_id: sc1,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                let c_empty_u8 = store.intern(Context::try_new(Vec::new()).ok()?).ok()?;
                // Control-only EnterComposite hits collect_dependency_slices::<u8> empty branch (context_join.rs:90)!
                assert!(matches!(
                    st_u8.apply_with_contexts(
                        Proposal::new(
                            evu()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: t1,
                                selected_indices: vec![0],
                                entry_context_id: sc1, // mismatch vs empty join -> apply.rs:599!
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch { .. }))
                ));
                assert!(
                    st_u8
                        .apply_with_contexts(
                            Proposal::new(
                                evu()?,
                                Command::EnterComposite {
                                    parent_scope: ROOT_SCOPE_ID,
                                    child_scope: ScopeInstanceId::const_new::<2>(),
                                    transition: t1,
                                    selected_indices: vec![0],
                                    entry_context_id: c_empty_u8,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                // Run child job in scope 2: test non-monotonic output (apply.rs:694) then valid output + ExitComposite::<u8> (apply.rs:635)!
                assert!(
                    st_u8
                        .apply_with_contexts(
                            Proposal::new(
                                evu()?,
                                Command::CreateJob {
                                    scope: ScopeInstanceId::const_new::<2>(),
                                    job: j1,
                                    transition: t1,
                                    selected_indices: vec![0],
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    st_u8
                        .apply_with_contexts(
                            Proposal::new(
                                evu()?,
                                Command::SubmitJob {
                                    job: j1,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    st_u8
                        .apply_with_contexts(
                            Proposal::new(evu()?, Command::MarkRunning { job: j1 }),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    st_u8
                        .apply_with_contexts(
                            Proposal::new(
                                evu()?,
                                Command::ReportSuccess {
                                    job: j1,
                                    outcome: g1,
                                    output_context_id: sc3,
                                    proposed_expansion: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    st_u8
                        .apply_with_contexts(
                            Proposal::new(
                                evu()?,
                                Command::ExitComposite {
                                    child_scope: ScopeInstanceId::const_new::<2>(),
                                    exit_token_index: 0,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );

                // Non-monotonic ReportSuccess via apply_with_contexts::<u8> (apply.rs:694):
                // Start session with sc3 ([1, 2]), attempt ReportSuccess with sc2 ([2])!
                let mut st_nm = ExecutionState::new();
                let mut sn = 1u64;
                let mut evn = || EventId::try_new(16, { let s = sn; sn += 1; s }).ok();
                assert!(
                    st_nm
                        .apply_with_contexts(
                            Proposal::new(
                                evn()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: leaf_for_p(cap)?,
                                    initial_context_id: sc3,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    st_nm
                        .apply_with_contexts(
                            Proposal::new(
                                evn()?,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: j1,
                                    transition: t1,
                                    selected_indices: vec![0],
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    st_nm
                        .apply_with_contexts(
                            Proposal::new(
                                evn()?,
                                Command::SubmitJob {
                                    job: j1,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    st_nm
                        .apply_with_contexts(
                            Proposal::new(evn()?, Command::MarkRunning { job: j1 }),
                            &store,
                        )
                        .is_ok()
                );
                assert!(matches!(
                    st_nm.apply_with_contexts(
                        Proposal::new(
                            evn()?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: sc2,
                                proposed_expansion: None,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::JobOutputNotMonotonic { .. }))
                ));

                // EnterComposite::<u8> where entry_context_id IS in `store` (sc1) while consumed token context (c4) is MISSING (apply.rs:597)!
                let wf_c_miss = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2],
                        vec![
                            Transition::try_composite(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                leaf_for_p(cap)?,
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let mut st_cm2 = ExecutionState::new();
                assert!(
                    st_cm2
                        .apply(Proposal::new(
                            EventId::try_new(17, 1).ok()?,
                            Command::StartSession {
                                session: s1,
                                workflow: wf_c_miss,
                                initial_context_id: ContextId::const_new::<888>(),
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );
                assert!(matches!(
                    st_cm2.apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(17, 2).ok()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: t1,
                                selected_indices: vec![0],
                                entry_context_id: ContextId::const_new::<888>(),
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));
                // EnterComposite::<u8> where entry_context_id (sc1) IS in `partial_store` while 2-port consumed tokens (ov_l/ov_ri) are MISSING -> apply.rs:597!
                let mut st_ov_miss = st_ov.clone();
                assert!(matches!(
                    st_ov_miss.apply_with_contexts(
                        Proposal::new(
                            ov_ev()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: t4,
                                selected_indices: vec![0, 0],
                                entry_context_id: ov_r, // IS in partial_store (id 1), while ov_l/ov_ri (ids 2,3) are MISSING!
                            },
                        ),
                        &partial_store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(_)))
                ));

                drop(base_start);
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }

    }
}
