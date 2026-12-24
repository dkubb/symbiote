use proptest::prelude::*;
use symbiote_context::ContextId;
use symbiote_event_log::{EventId, Proposal, Refusal};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

use super::ExecutionState;
use crate::domain::{CapabilityId, JobId, ROOT_SCOPE_ID, SessionId};
use crate::protocol::{Command, KernelError};

fn check_replay_round_trip(session_raw: u64, job_raw: u64, ctx_raw: u64, tag_raw: u16) {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let cap = CapabilityId::const_new::<1>();
    let wf = Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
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
        use crate::domain::ScopeInstanceId;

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
        use crate::domain::ScopeInstanceId;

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
                    crate::state::tests::execution_state::apply_with_contexts::build_two_branch_join_state(
                        &orig_store, c1, c2,
                    )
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
                let Some(state) =
                    crate::state::tests::execution_state::apply_with_contexts::build_two_branch_join_state(
                        &store, c1, c2,
                    )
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
}

mod execution_view {
    use super::*;
    use crate::domain::ScopeInstanceId;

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
                            Some(crate::domain::ScopeOutputState::Pending)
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
        let (state, second_res) =
            crate::state::tests::execution_view::seed_sibling_continuation_state(
                first_cap, second_cap, ctx_b, tag_b,
            )?;
        Some((state, second_res, second_cap, ctx_b, tag_b))
    }

    mod scope_continuations {
        use symbiote_petri::TransitionBody;

        use super::*;
        use crate::domain::RevisionId;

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
        use crate::domain::{KernelToken, RevisionId};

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
        use crate::domain::SpliceAdmissibility;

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
        use crate::domain::FailureKind;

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

    mod find_matching_indices_oracle {
        use std::collections::BTreeSet;

        use symbiote_petri::Marking;

        use super::super::super::find_matching_indices;
        use super::*;
        use crate::domain::KernelToken;

        fn brute_force_matching_indices(
            inputs: &[InputPort<GuardTag>],
            marking: &Marking<KernelToken>,
        ) -> Option<Vec<usize>> {
            fn dfs(
                inputs: &[InputPort<GuardTag>],
                marking: &Marking<KernelToken>,
                port_idx: usize,
                used: &mut BTreeSet<(PlaceId, usize)>,
                chosen: &mut Vec<usize>,
            ) -> bool {
                let Some(port) = inputs.get(port_idx) else {
                    return true;
                };
                let place = port.place();
                for (token_idx, token) in marking.tokens_at(place).iter().enumerate() {
                    if used.contains(&(place, token_idx)) {
                        continue;
                    }
                    if let Some(guard) = port.guard()
                        && !token.matches_guard(guard)
                    {
                        continue;
                    }
                    let _ = used.insert((place, token_idx));
                    chosen.push(token_idx);
                    if dfs(inputs, marking, port_idx + 1, used, chosen) {
                        return true;
                    }
                    let _ = chosen.pop();
                    let _ = used.remove(&(place, token_idx));
                }
                false
            }

            let mut chosen = Vec::with_capacity(inputs.len());
            let mut used = BTreeSet::new();
            if dfs(inputs, marking, 0, &mut used, &mut chosen) { Some(chosen) } else { None }
        }

        proptest! {
            #[test]
            fn matches_brute_force_lexicographically_smallest_selection(
                raw_tokens in prop::collection::vec((1u16..=3, 1u16..=3), 0..=8),
                raw_ports in prop::collection::vec((1u16..=3, prop::option::of(1u16..=3), any::<bool>()), 1..=5),
            ) {
                let ctx = ContextId::const_new::<1>();
                let mut marking = Marking::empty();
                for (idx, (raw_place, raw_tag)) in raw_tokens.into_iter().enumerate() {
                    if let (Some(place), Some(tag), Ok(eid)) = (
                        PlaceId::try_from_u16(raw_place),
                        GuardTag::try_from_u16(raw_tag),
                        EventId::try_new(1, (idx + 1) as u64),
                    ) {
                        marking.push(place, KernelToken::new(eid, ctx, tag));
                    }
                }

                let mut inputs = Vec::with_capacity(raw_ports.len());
                for (raw_place, raw_guard, is_dep) in raw_ports {
                    if let Some(place) = PlaceId::try_from_u16(raw_place) {
                        let guard = raw_guard.and_then(GuardTag::try_from_u16);
                        let port = if is_dep {
                            InputPort::dependency(place, guard)
                        } else {
                            InputPort::control(place, guard)
                        };
                        inputs.push(port);
                    }
                }

                prop_assert_eq!(
                    find_matching_indices(&inputs, &marking),
                    brute_force_matching_indices(&inputs, &marking)
                );
            }
        }
    }
}

mod replay_depth {
    use symbiote_event_log::EventLog;

    use super::*;
    use crate::protocol::{Fact, KernelError};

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
                .and_then(|raw| crate::domain::ArtifactDigest::try_new(raw).ok());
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
