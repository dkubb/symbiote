#[path = "../common/state_test_support.rs"]
mod common_support;

use symbiote_context::ContextId;
use symbiote_event_log::{EventId, Proposal, Refusal};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, INITIAL_REVISION_ID, JobId, KernelToken, ROOT_SCOPE_ID,
    SessionId,
};

fn apply_seq(state: &mut ExecutionState, seq: &mut u64, cmd: Command) -> Option<EventId> {
    let eid = EventId::try_new(2, *seq).ok()?;
    *seq += 1;
    state.apply(Proposal::new(eid, cmd)).ok().map(|acc| acc.id())
}

fn linear_steps_wf(steps: u16, cap: CapabilityId) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let mut places = Vec::with_capacity(usize::from(steps) + 1);
    for idx in 1..=(steps + 1) {
        places.push(PlaceId::try_from_u16(idx)?);
    }
    let mut transitions = Vec::with_capacity(usize::from(steps));
    for idx in 0..usize::from(steps) {
        let tid = TransitionId::try_from_u16(u16::try_from(idx + 1).ok()?)?;
        transitions.push(
            Transition::try_atomic(
                tid,
                vec![InputPort::dependency(places[idx], None)],
                vec![places[idx + 1]],
                cap,
            )
            .ok()?,
        );
    }
    let net = PetriNet::try_new(places.clone(), transitions).ok()?;
    WorkflowNet::try_new(net, places[0], places[usize::from(steps)], Vec::new()).ok()
}

pub(super) mod execution_state {
    use super::*;
    use symbiote_kernel::KernelError;

    mod apply_with_persist {
        use symbiote_event_log::Accepted;

        use super::*;
        use symbiote_kernel::Fact;

        fn single_atomic_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        }

        #[test]
        fn submit_job_records_and_replays_durable_deadline_epoch_ms() {
            let checked = single_atomic_workflow().map(|net| {
                let mut state = ExecutionState::new();
                let session = SessionId::const_new::<1>();
                let job = JobId::const_new::<1>();
                let deadline = symbiote_kernel::EpochMillis::from_millis(1_700_000_010_000);
                let e1 = EventId::try_new(1, 1).ok()?;
                let e2 = EventId::try_new(1, 2).ok()?;
                let e3 = EventId::try_new(1, 3).ok()?;

                drop(
                    state
                        .apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session,
                                workflow: net,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ))
                        .ok()?,
                );
                drop(
                    state
                        .apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ))
                        .ok()?,
                );
                assert_eq!(state.view().job(job).and_then(|rec| rec.deadline_epoch_ms), None);

                let submitted = state
                    .apply(Proposal::new(
                        e3,
                        Command::SubmitJob {
                            job,
                            deadline_epoch_ms: Some(deadline),
                            producer_descriptor_id: None,
                        },
                    ))
                    .ok()?;
                assert!(matches!(
                    submitted.payload(),
                    Fact::JobSubmitted { deadline_epoch_ms: Some(d), .. } if *d == deadline
                ));
                assert_eq!(
                    state.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                    Some(deadline)
                );

                let replayed = ExecutionState::replay(state.event_log().accepted()).ok()?;
                assert_eq!(
                    replayed.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                    Some(deadline)
                );
                Some(())
            });
            assert_eq!(checked.flatten(), Some(()));
        }

        #[derive(Default)]
        struct StubPersist {
            accept_err: Option<&'static str>,
            reject_err: Option<&'static str>,
            accepted: Vec<EventId>,
            rejected: Vec<(EventId, Refusal<KernelError>)>,
        }

        impl StubPersist {
            fn apply_cmd(
                &mut self,
                state: &mut ExecutionState,
                id: EventId,
                cmd: Command,
            ) -> Result<Result<Accepted<Fact>, Refusal<KernelError>>, &'static str> {
                state.apply_with_persist(Proposal::new(id, cmd), |decision| match decision {
                    Ok(acc) => {
                        if let Some(err) = self.accept_err {
                            return Err(err);
                        }
                        self.accepted.push(acc.id());
                        Ok(())
                    }
                    Err((rej_id, refusal)) => {
                        if let Some(err) = self.reject_err {
                            return Err(err);
                        }
                        self.rejected.push((rej_id, refusal.clone()));
                        Ok(())
                    }
                })
            }
        }

        #[test]
        fn leaves_state_unchanged_when_accept_persistence_fails() {
            let checked = single_atomic_workflow()
                .zip(EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok()))
                .map(|(wf, (e1, e2))| {
                    let mut state = ExecutionState::new();
                    let mut persist =
                        StubPersist { accept_err: Some("store down"), ..StubPersist::default() };
                    let start_cmd = Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    };
                    let before_start = state.clone();
                    assert_eq!(
                        persist.apply_cmd(&mut state, e1, start_cmd.clone()),
                        Err("store down")
                    );
                    assert_eq!(state, before_start);
                    assert_eq!(state.view().session_id(), None);

                    persist.accept_err = None;
                    assert!(matches!(persist.apply_cmd(&mut state, e1, start_cmd), Ok(Ok(_))));
                    assert_eq!(persist.accepted, vec![e1]);
                    assert_eq!(state.view().session_id(), Some(SessionId::const_new::<1>()));

                    // Mid-session failure leaves marking and job table unchanged.
                    persist.accept_err = Some("mid-session store down");
                    let before_create = state.clone();
                    assert_eq!(
                        persist.apply_cmd(
                            &mut state,
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: JobId::const_new::<1>(),
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ),
                        Err("mid-session store down")
                    );
                    assert_eq!(state, before_create);
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn leaves_state_unchanged_on_domain_and_duplicate_reject_errors() {
            let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
            let checked = single_atomic_workflow().zip(events).map(|(wf, (e1, e2))| {
                let mut state = ExecutionState::new();
                let mut persist =
                    StubPersist { reject_err: Some("reject down"), ..StubPersist::default() };
                let before_domain = state.clone();
                assert_eq!(
                    persist.apply_cmd(
                        &mut state,
                        e1,
                        Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    Err("reject down")
                );
                assert_eq!(state, before_domain);

                assert!(
                    persist
                        .apply_cmd(
                            &mut state,
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        )
                        .is_ok()
                );

                // RepeatedAcceptedId must not invoke persist even when persist would fail.
                let before_dup = state.clone();
                assert_eq!(
                    persist.apply_cmd(
                        &mut state,
                        e1,
                        Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    Ok(Err(Refusal::RepeatedAcceptedId(e1)))
                );
                assert_eq!(state, before_dup);
                assert_eq!(persist.rejected.len(), 0);

                // Domain refusal with Ok hook records e2; RepeatedRejectedId must not invoke persist.
                persist.reject_err = None;
                assert_eq!(
                    persist.apply_cmd(
                        &mut state,
                        e2,
                        Command::SubmitJob {
                            job: JobId::const_new::<99>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    Ok(Err(Refusal::DomainRejected(KernelError::UnknownJob(
                        JobId::const_new::<99>()
                    ))))
                );
                assert_eq!(persist.rejected.len(), 1);
                persist.reject_err = Some("dup rej down");
                let before_dup_rej = state.clone();
                assert_eq!(
                    persist.apply_cmd(
                        &mut state,
                        e2,
                        Command::SubmitJob {
                            job: JobId::const_new::<99>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    Ok(Err(Refusal::RepeatedRejectedId(e2)))
                );
                assert_eq!(state, before_dup_rej);
                assert_eq!(persist.rejected.len(), 1);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn refuses_capacity_exceeded_before_persisting_domain_rejection_at_rejected_cap() {
            let checked = (|| -> Option<()> {
                let mut state = ExecutionState::with_max_events(
                    symbiote_event_log::EventCapacity::const_new::<1>(),
                );
                let mut persist = StubPersist::default();
                let e1 = EventId::try_new(1, 1).ok()?;
                let e2 = EventId::try_new(1, 2).ok()?;
                // First domain rejection fills max_rejected (= 1).
                assert_eq!(
                    persist.apply_cmd(
                        &mut state,
                        e1,
                        Command::SubmitJob {
                            job: JobId::const_new::<99>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    Ok(Err(Refusal::DomainRejected(KernelError::SessionNotStarted)))
                );
                assert_eq!(persist.rejected.len(), 1);
                assert_eq!(state.event_log().rejected().len(), 1);

                // Second domain rejection at cap fails closed with CapacityExceeded
                // without invoking persist or diverging from EventLog.
                persist.reject_err = Some("must not invoke persist at rejected cap");
                let before = state.clone();
                assert_eq!(
                    persist.apply_cmd(
                        &mut state,
                        e2,
                        Command::SubmitJob {
                            job: JobId::const_new::<99>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    Ok(Err(Refusal::CapacityExceeded))
                );
                assert_eq!(state, before);
                assert_eq!(persist.rejected.len(), 1);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn leaves_state_unchanged_on_causal_reject_errors() {
            let events = EventId::try_new(1, 1)
                .ok()
                .zip(EventId::try_new(1, 2).ok())
                .zip(EventId::try_new(1, 3).ok());
            let checked = single_atomic_workflow().zip(events).map(|(wf, ((e1, e2), e3))| {
                let mut state = ExecutionState::with_max_events(
                    symbiote_event_log::EventCapacity::const_new::<1>(),
                );
                let mut persist = StubPersist::default();
                assert!(
                    persist
                        .apply_cmd(
                            &mut state,
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        )
                        .is_ok()
                );

                let create_cmd = Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                };
                persist.reject_err = Some("cap down");
                let before_cap = state.clone();
                assert_eq!(persist.apply_cmd(&mut state, e2, create_cmd.clone()), Err("cap down"));
                assert_eq!(state, before_cap);

                persist.reject_err = None;
                assert_eq!(
                    persist.apply_cmd(&mut state, e3, create_cmd),
                    Ok(Err(Refusal::CapacityExceeded))
                );
                assert!(state.event_log().contains_rejected(e3));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod apply_with_contexts {
        use std::hash::Hash;

        use symbiote_context::{
            Context, ContextError, ContextItemBytes, ContextStore, MAX_CONTEXT_ITEMS,
        };
        use symbiote_petri::PortKind;

        use super::*;
        use symbiote_kernel::{CompositeEntryRejectionReason, Fact, ScopeInstanceId};

        fn child_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<10>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        }

        fn control_only_composite_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let child = child_atomic_wf()?;
            Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::control(p1, None)],
                vec![p2],
                child,
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        }

        fn two_branch_composite_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            two_branch_composite_wf_with(InputPort::dependency)
        }

        /// Two branches into one composite; `second_port` makes the input of the second.
        fn two_branch_composite_wf_with(
            second_port: fn(PlaceId, Option<GuardTag>) -> InputPort<GuardTag>,
        ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let p6 = PlaceId::const_new::<6>();
            let child = child_atomic_wf()?;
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
                vec![InputPort::dependency(p4, None), second_port(p5, None)],
                vec![p6],
                child,
            )
            .ok()?;
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4])
                .ok()
                .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
        }

        fn run_atomic_with_contexts<Item: Clone + Eq + Hash + ContextItemBytes>(
            state: &mut ExecutionState,
            contexts: &ContextStore<Item>,
            seq: &mut u64,
            job: JobId,
            transition: TransitionId,
            output_context_id: ContextId,
        ) -> Option<()> {
            let tag = GuardTag::const_new::<1>();
            let cmds = [
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job,
                    transition,
                    selected_indices: vec![0],
                },
                Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
                Command::MarkRunning { job },
                Command::ReportSuccess {
                    job,
                    outcome: tag,
                    output_context_id,
                    proposed_expansion: None,
                },
            ];
            for cmd in cmds {
                *seq += 1;
                let eid = EventId::try_new(1, *seq).ok()?;
                drop(state.apply_with_contexts(Proposal::new(eid, cmd), contexts).ok()?);
            }
            Some(())
        }

        fn setup_two_branch_ready<Item: Clone + Eq + Hash + ContextItemBytes>(
            wf: WorkflowNet<CapabilityId, GuardTag>,
            store: &ContextStore<Item>,
            seed: ContextId,
            left: ContextId,
            right: ContextId,
        ) -> Option<(ExecutionState, u64)> {
            let mut state = ExecutionState::new();
            let mut seq = 1u64;
            drop(
                state
                    .apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, seq).ok()?,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: seed,
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ),
                        store,
                    )
                    .ok()?,
            );
            run_atomic_with_contexts(
                &mut state,
                store,
                &mut seq,
                JobId::const_new::<1>(),
                TransitionId::const_new::<1>(),
                seed,
            )?;
            run_atomic_with_contexts(
                &mut state,
                store,
                &mut seq,
                JobId::const_new::<2>(),
                TransitionId::const_new::<2>(),
                left,
            )?;
            run_atomic_with_contexts(
                &mut state,
                store,
                &mut seq,
                JobId::const_new::<3>(),
                TransitionId::const_new::<3>(),
                right,
            )?;
            Some((state, seq))
        }

        #[test]
        fn validates_zero_port_composite_and_start_contexts() {
            let tag = GuardTag::const_new::<1>();
            let mut store = ContextStore::<u32>::new();
            let seed_ctx = Context::try_new(vec![7]).ok().and_then(|c| store.intern(c).ok());
            let checked = control_only_composite_wf().zip(seed_ctx).and_then(|(wf, seed_id)| {
                let mut state = ExecutionState::new();
                let missing = ContextId::const_new::<99>();
                let enter_cmd = |ctx| Command::EnterComposite {
                    parent_scope: ROOT_SCOPE_ID,
                    child_scope: ScopeInstanceId::const_new::<2>(),
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                    entry_context_id: ctx,
                };
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, 1).ok()?,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf.clone(),
                                initial_context_id: missing,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                );
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, 2).ok()?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: seed_id,
                                    entry_outcome: tag,
                                    run_salt: None,
                                },
                            ),
                            &store,
                        )
                        .ok()?,
                );
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, 3).ok()?, enter_cmd(missing)),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                );
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, 4).ok()?, enter_cmd(seed_id)),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch {
                        expected: None,
                        supplied: seed_id,
                    }))
                );
                let empty_id = store.intern(Context::empty()).ok()?;
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, 5).ok()?, enter_cmd(seed_id)),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch {
                        expected: Some(empty_id),
                        supplied: seed_id,
                    }))
                );
                let entered = state
                    .apply_with_contexts(
                        Proposal::new(EventId::try_new(1, 6).ok()?, enter_cmd(empty_id)),
                        &store,
                    )
                    .ok()?;
                assert!(matches!(
                    entered.payload(),
                    Fact::CompositeEntered { entry_context_id, .. } if *entry_context_id == empty_id
                ));
                Some(())
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn validates_report_success_output_context() {
            let tag = GuardTag::const_new::<1>();
            let mut store = ContextStore::<u32>::new();
            let seed_ctx = Context::try_new(vec![7]).ok().and_then(|c| store.intern(c).ok());
            let checked = child_atomic_wf().zip(seed_ctx).and_then(|(wf, seed_id)| {
                let mut state = ExecutionState::new();
                let missing = ContextId::const_new::<99>();
                let job = JobId::const_new::<1>();
                for (seq, cmd) in [
                    (
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: seed_id,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        3,
                        Command::SubmitJob {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (4, Command::MarkRunning { job }),
                ] {
                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(EventId::try_new(1, seq).ok()?, cmd),
                                &store,
                            )
                            .ok()?,
                    );
                }
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, 5).ok()?,
                            Command::ReportSuccess {
                                job,
                                outcome: tag,
                                output_context_id: missing,
                                proposed_expansion: None,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                );
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, 6).ok()?,
                                Command::ReportSuccess {
                                    job,
                                    outcome: tag,
                                    output_context_id: seed_id,
                                    proposed_expansion: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                Some(())
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn refuses_to_reject_an_entry_whose_second_input_is_a_control() {
            let checked = (|| -> Option<()> {
                let mut store = ContextStore::<usize>::new();
                let seed = store.intern(Context::try_singleton(1).ok()?).ok()?;
                let left = store.intern(Context::try_new(vec![1, 2]).ok()?).ok()?;
                let right = store.intern(Context::try_new(vec![1, 3]).ok()?).ok()?;
                let reject = |second_port| {
                    let wf = two_branch_composite_wf_with(second_port)?;
                    let (mut state, seq) = setup_two_branch_ready(wf, &store, seed, left, right)?;
                    let command = Command::RejectCompositeEntry {
                        parent_scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<4>(),
                        selected_indices: vec![0, 0],
                        reason:
                            symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
                    };
                    // Without contexts, only the number of sources decides.
                    let id = EventId::try_new(1, seq + 1).ok()?;
                    Some(state.apply(Proposal::new(id, command)).map(drop))
                };
                assert_eq!(reject(InputPort::dependency), Some(Ok(())));
                assert_eq!(
                    reject(InputPort::control),
                    Some(Err(Refusal::DomainRejected(
                        KernelError::CompositeEntryStillAdmissible {
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<4>(),
                        }
                    )))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn validates_multi_port_enter_and_reject_admissible_composite() {
            let mut store = ContextStore::<usize>::new();
            let seed_id = Context::try_singleton(1).ok().and_then(|c| store.intern(c).ok());
            let left_id = Context::try_new(vec![1, 2]).ok().and_then(|c| store.intern(c).ok());
            let right_id = Context::try_new(vec![1, 3]).ok().and_then(|c| store.intern(c).ok());
            let joined_id = Context::try_new(vec![1, 2, 3]).ok().and_then(|c| store.intern(c).ok());
            let unrelated_id = Context::try_singleton(99).ok().and_then(|c| store.intern(c).ok());
            let checked = two_branch_composite_wf()
                .zip(seed_id.zip(left_id).zip(right_id.zip(joined_id)).zip(unrelated_id))
                .and_then(|(wf, (((seed, left), (right, joined)), unrelated))| {
                    let (mut state, mut seq) =
                        setup_two_branch_ready(wf, &store, seed, left, right)?;
                    let reject_cmd = Command::RejectCompositeEntry {
                        parent_scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<4>(),
                        selected_indices: vec![0, 0],
                        reason:
                            symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
                    };
                    seq += 1;
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(EventId::try_new(1, seq).ok()?, reject_cmd.clone()),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::CompositeEntryStillAdmissible {
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<4>(),
                        }))
                    );
                    seq += 1;
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(EventId::try_new(1, seq).ok()?, reject_cmd),
                            &ContextStore::<usize>::new(),
                        ),
                        Err(Refusal::DomainRejected(KernelError::MissingContext(left)))
                    );
                    seq += 1;
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                Command::EnterComposite {
                                    parent_scope: ROOT_SCOPE_ID,
                                    child_scope: ScopeInstanceId::const_new::<2>(),
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    entry_context_id: unrelated,
                                },
                            ),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch {
                            expected: Some(joined),
                            supplied: unrelated,
                        }))
                    );
                    seq += 1;
                    assert!(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    EventId::try_new(1, seq).ok()?,
                                    Command::EnterComposite {
                                        parent_scope: ROOT_SCOPE_ID,
                                        child_scope: ScopeInstanceId::const_new::<2>(),
                                        transition: TransitionId::const_new::<4>(),
                                        selected_indices: vec![0, 0],
                                        entry_context_id: joined,
                                    },
                                ),
                                &store,
                            )
                            .is_ok()
                    );
                    assert_ne!(PortKind::Dependency, PortKind::Control);
                    Some(())
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_overflowing_enter_and_accepts_reject_composite_entry() {
            let mut ov_store = ContextStore::<usize>::new();
            let ov_seed = ov_store.intern(Context::empty()).ok();
            let big_left =
                Context::try_new((0..200).collect()).ok().and_then(|c| ov_store.intern(c).ok());
            let big_right = Context::try_new((200..(200 + MAX_CONTEXT_ITEMS - 100)).collect())
                .ok()
                .and_then(|c| ov_store.intern(c).ok());
            let checked = two_branch_composite_wf()
                    .zip(ov_seed.zip(big_left).zip(big_right))
                    .and_then(|(wf, ((seed, left), right))| {
                        let (mut ov_state, mut ov_seq) =
                            setup_two_branch_ready(wf, &ov_store, seed, left, right)?;
                        ov_seq += 1;
                        assert_eq!(
                            ov_state.apply_with_contexts(
                                Proposal::new(
                                    EventId::try_new(1, ov_seq).ok()?,
                                    Command::EnterComposite {
                                        parent_scope: ROOT_SCOPE_ID,
                                        child_scope: ScopeInstanceId::const_new::<2>(),
                                        transition: TransitionId::const_new::<4>(),
                                        selected_indices: vec![0, 0],
                                        entry_context_id: seed,
                                    },
                                ),
                                &ov_store,
                            ),
                            Err(Refusal::DomainRejected(KernelError::Context(
                                ContextError::LimitExceeded
                            )))
                        );
                        ov_seq += 1;
                        assert!(
                            ov_state
                                .apply_with_contexts(
                                    Proposal::new(
                                        EventId::try_new(1, ov_seq).ok()?,
                                        Command::RejectCompositeEntry {
                                            parent_scope: ROOT_SCOPE_ID,
                                            transition: TransitionId::const_new::<4>(),
                                            selected_indices: vec![0, 0],
                                            reason: symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
                                        },
                                    ),
                                    &ov_store,
                                )
                                .is_ok()
                        );
                        Some(())
                    });
            assert_eq!(checked, Some(()));
        }

        fn single_dep_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        }

        #[test]
        fn rejects_non_monotonic_job_output_and_accepts_prefix_extensions() {
            let tag = GuardTag::const_new::<1>();
            let job = JobId::const_new::<1>();
            let mut store = ContextStore::<u32>::new();
            let seed = Context::try_new(vec![10, 20]).ok().and_then(|c| store.intern(c).ok());
            let empty = store.intern(Context::empty()).ok();
            let truncated = Context::try_new(vec![10]).ok().and_then(|c| store.intern(c).ok());
            let unrelated = Context::try_new(vec![99]).ok().and_then(|c| store.intern(c).ok());
            let extended =
                Context::try_new(vec![10, 20, 30]).ok().and_then(|c| store.intern(c).ok());
            let checked = single_dep_atomic_wf()
                .zip(seed.zip(empty).zip(truncated).zip(unrelated).zip(extended))
                .and_then(|(wf, ((((seed, empty), truncated), unrelated), extended))| {
                    let mut state = ExecutionState::new();
                    let mut seq = 1u64;
                    for cmd in [
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: seed,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                        Command::MarkRunning { job },
                    ] {
                        let eid = EventId::try_new(1, seq).ok()?;
                        drop(state.apply_with_contexts(Proposal::new(eid, cmd), &store).ok()?);
                        seq += 1;
                    }
                    let report = |ctx| Command::ReportSuccess {
                        job,
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    };
                    for bad_ctx in [empty, truncated, unrelated] {
                        let eid = EventId::try_new(1, seq).ok()?;
                        assert_eq!(
                            state.apply_with_contexts(Proposal::new(eid, report(bad_ctx)), &store),
                            Err(Refusal::DomainRejected(KernelError::JobOutputNotMonotonic {
                                job,
                                output_context_id: bad_ctx,
                            }))
                        );
                        seq += 1;
                    }
                    let eid = EventId::try_new(1, seq).ok()?;
                    let mut same_delta = state.clone();
                    assert!(
                        same_delta
                            .apply_with_contexts(Proposal::new(eid, report(seed)), &store)
                            .is_ok()
                    );
                    assert!(
                        state
                            .apply_with_contexts(Proposal::new(eid, report(extended)), &store)
                            .is_ok()
                    );
                    Some(())
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_job_success_when_input_join_exceeds_limit() {
            let tag = GuardTag::const_new::<1>();
            let wf = build_two_branch_join_workflow();
            let mut store = ContextStore::<usize>::new();
            let seed = store.intern(Context::empty()).ok();
            let left = Context::try_new((0..200).collect()).ok().and_then(|c| store.intern(c).ok());
            let right = Context::try_new((200..(200 + MAX_CONTEXT_ITEMS - 100)).collect())
                .ok()
                .and_then(|c| store.intern(c).ok());
            let checked =
                wf.zip(seed.zip(left).zip(right)).and_then(|(wf, ((seed, left), right))| {
                    let (mut state, mut seq) =
                        setup_two_branch_ready(wf, &store, seed, left, right)?;
                    let join_job = JobId::const_new::<4>();
                    for cmd in [
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: join_job,
                            transition: TransitionId::const_new::<4>(),
                            selected_indices: vec![0, 0],
                        },
                        Command::SubmitJob {
                            job: join_job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                        Command::MarkRunning { job: join_job },
                    ] {
                        seq += 1;
                        drop(
                            state
                                .apply_with_contexts(
                                    Proposal::new(EventId::try_new(1, seq).ok()?, cmd),
                                    &store,
                                )
                                .ok()?,
                        );
                    }
                    seq += 1;
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                Command::ReportSuccess {
                                    job: join_job,
                                    outcome: tag,
                                    output_context_id: left,
                                    proposed_expansion: None,
                                },
                            ),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::Context(
                            ContextError::LimitExceeded
                        )))
                    );
                    Some(())
                });
            assert_eq!(checked, Some(()));
        }

        fn build_two_branch_join_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p_entry = PlaceId::const_new::<1>();
            let p_left = PlaceId::const_new::<2>();
            let p_right = PlaceId::const_new::<3>();
            let p_left_done = PlaceId::const_new::<4>();
            let p_right_done = PlaceId::const_new::<5>();
            let p_exit = PlaceId::const_new::<6>();
            WorkflowNet::try_new(
                PetriNet::try_new(
                    vec![p_entry, p_left, p_right, p_left_done, p_right_done, p_exit],
                    vec![
                        Transition::try_atomic(
                            TransitionId::const_new::<1>(),
                            vec![InputPort::dependency(p_entry, None)],
                            vec![p_left, p_right],
                            CapabilityId::const_new::<1>(),
                        )
                        .ok()?,
                        Transition::try_atomic(
                            TransitionId::const_new::<2>(),
                            vec![InputPort::dependency(p_left, None)],
                            vec![p_left_done],
                            CapabilityId::const_new::<2>(),
                        )
                        .ok()?,
                        Transition::try_atomic(
                            TransitionId::const_new::<3>(),
                            vec![InputPort::dependency(p_right, None)],
                            vec![p_right_done],
                            CapabilityId::const_new::<3>(),
                        )
                        .ok()?,
                        Transition::try_atomic(
                            TransitionId::const_new::<4>(),
                            vec![
                                InputPort::dependency(p_left_done, None),
                                InputPort::dependency(p_right_done, None),
                            ],
                            vec![p_exit],
                            CapabilityId::const_new::<4>(),
                        )
                        .ok()?,
                    ],
                )
                .ok()?,
                p_entry,
                p_exit,
                Vec::new(),
            )
            .ok()
        }

        #[test]
        fn rejects_swapped_and_partial_stores_confluently_with_checked_replay() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let c1 = ContextId::const_new::<1>();
                let c2 = ContextId::const_new::<2>();
                let c3 = ContextId::const_new::<3>();

                let run_to_join = |store: &ContextStore<&'static str>| {
                    common_support::build_two_branch_join_state(store, c1, c2)
                };

                // 1. Swapped replacement store counterexample:
                //    orig: {1: [r], 2: [r, x]}
                //    repl: {1: [r], 2: [r, x, y], 3: [r, x, x]}
                let orig_store = ContextStore::from_entries([
                    (c1, Context::try_new(vec!["r"]).ok()?),
                    (c2, Context::try_new(vec!["r", "x"]).ok()?),
                ])
                .ok()?;
                let repl_store = ContextStore::from_entries([
                    (c1, Context::try_new(vec!["r"]).ok()?),
                    (c2, Context::try_new(vec!["r", "x", "y"]).ok()?),
                    (c3, Context::try_new(vec!["r", "x", "x"]).ok()?),
                ])
                .ok()?;

                let mut orig_state = run_to_join(&orig_store)?;
                let mut repl_replayed = ExecutionState::replay_with_contexts(
                    orig_state.event_log().accepted(),
                    &repl_store,
                )
                .ok()?;
                let success_cmd = Command::ReportSuccess {
                    job: JobId::const_new::<4>(),
                    outcome: tag,
                    output_context_id: c3,
                    proposed_expansion: None,
                };
                let res_orig = orig_state.apply_with_contexts(
                    Proposal::new(EventId::try_new(1, 17).ok()?, success_cmd.clone()),
                    &repl_store,
                );
                let res_repl = repl_replayed.apply_with_contexts(
                    Proposal::new(EventId::try_new(1, 17).ok()?, success_cmd),
                    &repl_store,
                );
                assert_eq!(
                    res_orig,
                    Err(Refusal::DomainRejected(KernelError::JobOutputNotMonotonic {
                        job: JobId::const_new::<4>(),
                        output_context_id: c3,
                    }))
                );
                assert_eq!(res_orig, res_repl);

                // 2. Empty-seed missing-ancestor counterexample:
                //    empty_seed_store: {1: [], 2: ["same"]}
                //    partial_store:    {2: ["same"]} (missing ancestor 1)
                let empty_seed_store = ContextStore::from_entries([
                    (c1, Context::empty()),
                    (c2, Context::try_new(vec!["same"]).ok()?),
                ])
                .ok()?;
                let partial_store =
                    ContextStore::from_entries([(c2, Context::try_new(vec!["same"]).ok()?)])
                        .ok()?;
                let empty_seed_state = run_to_join(&empty_seed_store)?;
                let unchecked_state =
                    ExecutionState::replay(empty_seed_state.event_log().accepted()).ok()?;
                assert_eq!(
                    empty_seed_state
                        .derive_effective_input(JobId::const_new::<4>(), &partial_store),
                    Err(KernelError::MissingContext(c1))
                );
                assert_eq!(
                    empty_seed_state
                        .derive_effective_input(JobId::const_new::<4>(), &partial_store),
                    unchecked_state.derive_effective_input(JobId::const_new::<4>(), &partial_store)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
        fn fork_join_composite_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let p6 = PlaceId::const_new::<6>();
            let cap = CapabilityId::const_new::<1>();
            let inner_tr = Transition::try_atomic(
                TransitionId::const_new::<10>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                cap,
            )
            .ok()?;
            let inner_net = PetriNet::try_new(vec![p1, p2], vec![inner_tr]).ok()?;
            let inner_wf = WorkflowNet::try_new(inner_net, p1, p2, Vec::new()).ok()?;
            let tr_fork = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                cap,
            )
            .ok()?;
            let tr_left = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                cap,
            )
            .ok()?;
            let tr_right = Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p5],
                cap,
            )
            .ok()?;
            let tr_comp = Transition::try_composite(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                vec![p6],
                inner_wf,
            )
            .ok()?;
            let net = PetriNet::try_new(
                vec![p1, p2, p3, p4, p5, p6],
                vec![tr_fork, tr_left, tr_right, tr_comp],
            )
            .ok()?;
            WorkflowNet::try_new(net, p1, p6, Vec::new()).ok()
        }

        fn run_atomic_with_ctx(
            state: &mut ExecutionState,
            store: &ContextStore<String>,
            seq: &mut u64,
            scope: ScopeInstanceId,
            job: JobId,
            tr: TransitionId,
            out_ctx: ContextId,
        ) -> Option<EventId> {
            let g1 = GuardTag::const_new::<1>();
            *seq += 1;
            drop(
                state
                    .apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, *seq).ok()?,
                            Command::CreateJob {
                                scope,
                                job,
                                transition: tr,
                                selected_indices: vec![0],
                            },
                        ),
                        store,
                    )
                    .ok()?,
            );
            *seq += 1;
            drop(
                state
                    .apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, *seq).ok()?,
                            Command::SubmitJob {
                                job,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ),
                        store,
                    )
                    .ok()?,
            );
            *seq += 1;
            drop(
                state
                    .apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, *seq).ok()?,
                            Command::MarkRunning { job },
                        ),
                        store,
                    )
                    .ok()?,
            );
            *seq += 1;
            let succ_ev = EventId::try_new(1, *seq).ok()?;
            drop(
                state
                    .apply_with_contexts(
                        Proposal::new(
                            succ_ev,
                            Command::ReportSuccess {
                                job,
                                outcome: g1,
                                output_context_id: out_ctx,
                                proposed_expansion: None,
                            },
                        ),
                        store,
                    )
                    .ok()?,
            );
            Some(succ_ev)
        }

        fn ready_fork_join_state(
            wf: WorkflowNet<CapabilityId, GuardTag>,
            store: &ContextStore<String>,
            c_root: ContextId,
            c_left: ContextId,
            c_right: ContextId,
        ) -> Option<(ExecutionState, u64)> {
            let mut s = ExecutionState::new();
            let mut seq = 1u64;
            drop(
                s.apply_with_contexts(
                    Proposal::new(
                        EventId::try_new(1, seq).ok()?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: c_root,
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ),
                    store,
                )
                .ok()?,
            );
            let _ = run_atomic_with_ctx(
                &mut s,
                store,
                &mut seq,
                ROOT_SCOPE_ID,
                JobId::const_new::<1>(),
                TransitionId::const_new::<1>(),
                c_root,
            )?;
            let _ = run_atomic_with_ctx(
                &mut s,
                store,
                &mut seq,
                ROOT_SCOPE_ID,
                JobId::const_new::<2>(),
                TransitionId::const_new::<2>(),
                c_left,
            )?;
            let _ = run_atomic_with_ctx(
                &mut s,
                store,
                &mut seq,
                ROOT_SCOPE_ID,
                JobId::const_new::<3>(),
                TransitionId::const_new::<3>(),
                c_right,
            )?;
            Some((s, seq))
        }

        #[test]
        fn covers_string_start_session_missing_and_empty_context_paths() {
            let checked = (|| -> Option<()> {
                let wf = fork_join_composite_wf()?;
                let mut store = ContextStore::<String>::new();
                let c_empty = store.intern(Context::empty()).ok()?;
                let missing = ContextId::const_new::<999>();
                let g1 = GuardTag::const_new::<1>();

                let mut s_miss = ExecutionState::new();
                assert_eq!(
                    s_miss.apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, 1).ok()?,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf.clone(),
                                initial_context_id: missing,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                );
                assert!(
                    s_miss
                        .apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, 2).ok()?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: c_empty,
                                    entry_outcome: g1,
                                    run_salt: None,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_string_enter_and_exit_composite_verification_paths() {
            let checked = (|| -> Option<()> {
                let wf = fork_join_composite_wf()?;
                let mut store = ContextStore::<String>::new();
                let c_root = store.intern(Context::try_new(vec![String::from("r")]).ok()?).ok()?;
                let c_l = store
                    .intern(Context::try_new(vec![String::from("r"), String::from("l")]).ok()?)
                    .ok()?;
                let c_r = store
                    .intern(Context::try_new(vec![String::from("r"), String::from("x")]).ok()?)
                    .ok()?;
                let c_joined = store
                    .intern(
                        Context::try_new(vec![
                            String::from("r"),
                            String::from("l"),
                            String::from("x"),
                        ])
                        .ok()?,
                    )
                    .ok()?;
                let missing = ContextId::const_new::<999>();

                let (mut s, mut seq) = ready_fork_join_state(wf, &store, c_root, c_l, c_r)?;
                let child_scope = ScopeInstanceId::const_new::<2>();
                let enter_cmd = |entry_context_id| Command::EnterComposite {
                    parent_scope: ROOT_SCOPE_ID,
                    child_scope,
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0, 0],
                    entry_context_id,
                };
                seq += 1;
                assert_eq!(
                    s.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, seq).ok()?, enter_cmd(missing)),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                );
                seq += 1;
                assert!(matches!(
                    s.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, seq).ok()?, enter_cmd(c_root)),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::CompositeEntryContextMismatch { .. }))
                ));
                let mut only_root_store = ContextStore::<String>::new();
                let _ =
                    only_root_store.intern(Context::try_new(vec![String::from("r")]).ok()?).ok()?;
                seq += 1;
                assert_eq!(
                    s.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, seq).ok()?, enter_cmd(c_root)),
                        &only_root_store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(c_l)))
                );
                seq += 1;
                drop(
                    s.apply_with_contexts(
                        Proposal::new(EventId::try_new(1, seq).ok()?, enter_cmd(c_joined)),
                        &store,
                    )
                    .ok()?,
                );
                let _ = run_atomic_with_ctx(
                    &mut s,
                    &store,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<4>(),
                    TransitionId::const_new::<10>(),
                    c_joined,
                )?;
                seq += 1;
                assert!(
                    s.apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, seq).ok()?,
                            Command::ExitComposite { child_scope, exit_token_index: 0 },
                        ),
                        &store,
                    )
                    .is_ok()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_string_composite_rejection_verification_paths() {
            let checked = (|| -> Option<()> {
                let wf = fork_join_composite_wf()?;
                let mut store = ContextStore::<String>::new();
                let c_root = store.intern(Context::try_new(vec![String::from("r")]).ok()?).ok()?;
                let c_l = store
                    .intern(Context::try_new(vec![String::from("r"), String::from("l")]).ok()?)
                    .ok()?;
                let c_r = store
                    .intern(Context::try_new(vec![String::from("r"), String::from("x")]).ok()?)
                    .ok()?;

                let (mut s, mut seq) = ready_fork_join_state(wf, &store, c_root, c_l, c_r)?;
                let mut s_rec_ok = s.clone();
                let mut s_inv_ok = s.clone();
                let empty_store = ContextStore::<String>::new();
                for reason in [
                    CompositeEntryRejectionReason::RecordTooLarge,
                    CompositeEntryRejectionReason::InvalidRecord,
                ] {
                    seq += 1;
                    assert_eq!(
                        s.apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                Command::RejectCompositeEntry {
                                    parent_scope: ROOT_SCOPE_ID,
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    reason,
                                },
                            ),
                            &empty_store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::MissingContext(c_l)))
                    );
                }
                seq += 1;
                assert_eq!(
                    s.apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, seq).ok()?,
                            Command::RejectCompositeEntry {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: TransitionId::const_new::<4>(),
                                selected_indices: vec![0, 0],
                                reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::CompositeEntryStillAdmissible {
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<4>(),
                    }))
                );
                seq += 1;
                assert!(
                    s_rec_ok
                        .apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                Command::RejectCompositeEntry {
                                    parent_scope: ROOT_SCOPE_ID,
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    reason: CompositeEntryRejectionReason::RecordTooLarge,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                assert!(
                    s_inv_ok
                        .apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                Command::RejectCompositeEntry {
                                    parent_scope: ROOT_SCOPE_ID,
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    reason: symbiote_kernel::CompositeEntryRejectionReason::InvalidRecord,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_string_verified_byte_limit_and_item_limit_composite_rejections() {
            let checked = (|| -> Option<()> {
                let wf = fork_join_composite_wf()?;
                let mut store = ContextStore::<String>::new();
                let c_root = store.intern(Context::try_new(vec![String::from("r")]).ok()?).ok()?;
                let c_big_l = store
                    .intern(Context::try_new(vec![String::from("r"), "a".repeat(1_500_000)]).ok()?)
                    .ok()?;
                let c_big_r = store
                    .intern(Context::try_new(vec![String::from("r"), "b".repeat(1_500_000)]).ok()?)
                    .ok()?;
                let mut many_l = vec![String::from("r")];
                many_l.extend((0..150).map(|i| format!("l{i}")));
                let mut many_r = vec![String::from("r")];
                many_r.extend((0..150).map(|i| format!("x{i}")));
                let c_many_l = store.intern(Context::try_new(many_l).ok()?).ok()?;
                let c_many_r = store.intern(Context::try_new(many_r).ok()?).ok()?;

                let (mut s_big, mut bseq) =
                    ready_fork_join_state(wf.clone(), &store, c_root, c_big_l, c_big_r)?;
                bseq += 1;
                assert_eq!(
                    s_big.apply_with_contexts(
                        Proposal::new(
                            EventId::try_new(1, bseq).ok()?,
                            Command::RejectCompositeEntry {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: TransitionId::const_new::<4>(),
                                selected_indices: vec![0, 0],
                                reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::Context(
                        ContextError::ByteLimitExceeded
                    )))
                );
                bseq += 1;
                assert!(
                    s_big
                        .apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, bseq).ok()?,
                                Command::RejectCompositeEntry {
                                    parent_scope: ROOT_SCOPE_ID,
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    reason: CompositeEntryRejectionReason::RecordTooLarge,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );

                let (mut s_many, mut mseq) =
                    ready_fork_join_state(wf, &store, c_root, c_many_l, c_many_r)?;
                mseq += 1;
                assert!(
                    s_many
                        .apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, mseq).ok()?,
                                Command::RejectCompositeEntry {
                                    parent_scope: ROOT_SCOPE_ID,
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn running_single_job_state(
            wf: WorkflowNet<CapabilityId, GuardTag>,
            initial_ctx: ContextId,
            store: Option<&ContextStore<String>>,
        ) -> Option<ExecutionState> {
            let ev = |n| EventId::try_new(1, n).ok();
            let j1 = JobId::const_new::<1>();
            let cmds = [
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: initial_ctx,
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                },
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: j1,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                },
                Command::SubmitJob {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                },
                Command::MarkRunning { job: j1 },
            ];
            let mut s = ExecutionState::new();
            for (i, cmd) in cmds.into_iter().enumerate() {
                let proposal = Proposal::new(ev(u64::try_from(i + 1).ok()?)?, cmd);
                if let Some(st) = store {
                    drop(s.apply_with_contexts(proposal, st).ok()?);
                } else {
                    drop(s.apply(proposal).ok()?);
                }
            }
            Some(s)
        }

        #[test]
        fn covers_string_succeed_job_missing_input_context_and_monotonicity() {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let tr = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;

                let mut store = ContextStore::<String>::new();
                let c_root = store.intern(Context::try_new(vec![String::from("r")]).ok()?).ok()?;
                let c_bad = store.intern(Context::try_new(vec![String::from("bad")]).ok()?).ok()?;
                let c_ext = store
                    .intern(Context::try_new(vec![String::from("r"), String::from("ok")]).ok()?)
                    .ok()?;
                let mut miss_store = ContextStore::<String>::new();
                let _ = miss_store.intern(Context::empty()).ok()?;

                let ev = |n| EventId::try_new(1, n).ok();
                let g1 = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut s = running_single_job_state(wf.clone(), c_root, Some(&store))?;
                let missing = ContextId::const_new::<999>();
                assert_eq!(
                    s.apply_with_contexts(
                        Proposal::new(
                            ev(5)?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: missing,
                                proposed_expansion: None,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(missing)))
                );
                assert_eq!(
                    s.apply_with_contexts(
                        Proposal::new(
                            ev(6)?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: c_bad,
                                proposed_expansion: None,
                            },
                        ),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::JobOutputNotMonotonic {
                        job: j1,
                        output_context_id: c_bad,
                    }))
                );
                assert!(
                    s.apply_with_contexts(
                        Proposal::new(
                            ev(7)?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: c_ext,
                                proposed_expansion: None,
                            },
                        ),
                        &store,
                    )
                    .is_ok()
                );

                let mut s2 = running_single_job_state(wf, c_bad, None)?;
                assert_eq!(
                    s2.apply_with_contexts(
                        Proposal::new(
                            ev(5)?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: ContextId::const_new::<1>(),
                                proposed_expansion: None,
                            },
                        ),
                        &miss_store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::MissingContext(c_bad)))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod apply_with_contexts_and_persist {
        use symbiote_context::{Context, ContextStore};

        use super::*;

        fn single_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        }

        fn apply_once(
            state: &mut ExecutionState,
            proposal: Proposal<Command>,
            store: &ContextStore<u32>,
            fail: Option<&'static str>,
        ) -> Result<
            Result<symbiote_event_log::Accepted<symbiote_kernel::Fact>, Refusal<KernelError>>,
            &'static str,
        > {
            state
                .apply_with_contexts_and_persist(proposal, store, move |_| fail.map_or(Ok(()), Err))
        }

        #[test]
        fn rolls_back_on_persist_error_and_skips_persist_on_repeat_ids() {
            let mut store = ContextStore::<u32>::new();
            let ctx = store.intern(Context::empty()).ok();
            let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
            let checked =
                single_atomic_wf().zip(ctx).zip(events).map(|((wf, ctx), (e1, e2))| {
                    let mut state = ExecutionState::new();
                    let missing = ContextId::const_new::<99>();
                    let bad_start = Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf.clone(),
                        initial_context_id: missing,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    };
                    let before = state.clone();
                    assert_eq!(
                        apply_once(
                            &mut state,
                            Proposal::new(e1, bad_start.clone()),
                            &store,
                            Some("store down"),
                        ),
                        Err("store down")
                    );
                    assert_eq!(state, before);
                    assert_eq!(
                        apply_once(&mut state, Proposal::new(e1, bad_start.clone()), &store, None),
                        Ok(Err(Refusal::DomainRejected(KernelError::MissingContext(missing))))
                    );
                    assert_eq!(
                        apply_once(
                            &mut state,
                            Proposal::new(e1, bad_start),
                            &store,
                            Some("must skip"),
                        ),
                        Ok(Err(Refusal::RepeatedRejectedId(e1)))
                    );

                    let good_start = Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    };
                    let before_good = state.clone();
                    assert_eq!(
                        apply_once(
                            &mut state,
                            Proposal::new(e2, good_start.clone()),
                            &store,
                            Some("accept down"),
                        ),
                        Err("accept down")
                    );
                    assert_eq!(state, before_good);
                    assert!(matches!(
                        apply_once(&mut state, Proposal::new(e2, good_start.clone()), &store, None),
                        Ok(Ok(_))
                    ));
                    assert_eq!(
                        apply_once(
                            &mut state,
                            Proposal::new(e2, good_start),
                            &store,
                            Some("must skip"),
                        ),
                        Ok(Err(Refusal::RepeatedAcceptedId(e2)))
                    );
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod replay_with_contexts {
        use symbiote_context::{Context, ContextStore};

        use super::*;
        use symbiote_kernel::ScopeInstanceId;

        fn control_only_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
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
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
            Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::control(p1, None)],
                vec![p2],
                child,
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        }

        #[test]
        fn reproduces_valid_zero_port_history_and_rejects_forged_entry() {
            let tag = GuardTag::const_new::<1>();
            let mut store = ContextStore::<u32>::new();
            let seed = Context::try_new(vec![5]).ok().and_then(|c| store.intern(c).ok());
            let empty = store.intern(Context::empty()).ok();
            let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
            let checked = control_only_wf().zip(seed.zip(empty)).zip(events).map(
                |((wf, (seed, empty)), (e1, e2))| {
                    let start = Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: seed,
                        entry_outcome: tag,
                        run_salt: None,
                    };
                    let enter = |ctx| Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope: ScopeInstanceId::const_new::<2>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                        entry_context_id: ctx,
                    };
                    let mut valid = ExecutionState::new();
                    assert!(
                        valid.apply_with_contexts(Proposal::new(e1, start.clone()), &store).is_ok()
                    );
                    assert!(
                        valid.apply_with_contexts(Proposal::new(e2, enter(empty)), &store).is_ok()
                    );
                    assert_eq!(
                        ExecutionState::replay_with_contexts(valid.event_log().accepted(), &store),
                        Ok(valid)
                    );

                    let mut forged = ExecutionState::new();
                    assert!(forged.apply(Proposal::new(e1, start)).is_ok());
                    assert!(forged.apply(Proposal::new(e2, enter(seed))).is_ok());
                    assert_eq!(
                        ExecutionState::replay_with_contexts(forged.event_log().accepted(), &store),
                        Err(KernelError::CompositeEntryContextMismatch {
                            expected: Some(empty),
                            supplied: seed,
                        })
                    );
                },
            );
            assert_eq!(checked, Some(()));
        }

        fn two_branch_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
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
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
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
                child,
            )
            .ok()?;
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4])
                .ok()
                .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
        }

        #[test]
        fn rejects_admissible_composite_entry_rejected_fact() {
            let tag = GuardTag::const_new::<1>();
            let mut store = ContextStore::<u32>::new();
            let seed = Context::try_new(vec![1]).ok().and_then(|c| store.intern(c).ok());
            let left = Context::try_new(vec![1, 2]).ok().and_then(|c| store.intern(c).ok());
            let right = Context::try_new(vec![1, 3]).ok().and_then(|c| store.intern(c).ok());
            let checked = two_branch_wf().zip(seed.zip(left).zip(right)).and_then(
                |(wf, ((seed, left), right))| {
                    let mut bogus = ExecutionState::new();
                    let mut seq = 1u64;
                    drop(
                        bogus
                            .apply(Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: seed,
                                    entry_outcome: tag,
                                    run_salt: None,
                                },
                            ))
                            .ok()?,
                    );
                    for (job_raw, tid_raw, out_ctx) in [(1, 1, seed), (2, 2, left), (3, 3, right)] {
                        let job = JobId::try_from_u64(job_raw)?;
                        let tid = TransitionId::try_from_u16(tid_raw)?;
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
                                output_context_id: out_ctx,
                                proposed_expansion: None,
                            },
                        ] {
                            seq += 1;
                            drop(
                                bogus
                                    .apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd))
                                    .ok()?,
                            );
                        }
                    }
                    seq += 1;
                    drop(
                        bogus
                            .apply(Proposal::new(
                                EventId::try_new(1, seq).ok()?,
                                Command::RejectCompositeEntry {
                                    parent_scope: ROOT_SCOPE_ID,
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    reason:
                                        symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
                                },
                            ))
                            .ok()?,
                    );
                    assert_eq!(
                        ExecutionState::replay_with_contexts(bogus.event_log().accepted(), &store),
                        Err(KernelError::CompositeEntryStillAdmissible {
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<4>(),
                        })
                    );
                    Some(())
                },
            );
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_tampered_non_monotonic_job_succeeded_fact() {
            let tag = GuardTag::const_new::<1>();
            let job = JobId::const_new::<1>();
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
            let mut store = ContextStore::<u32>::new();
            let seed = Context::try_new(vec![10, 20]).ok().and_then(|c| store.intern(c).ok());
            let forged = Context::try_new(vec![99]).ok().and_then(|c| store.intern(c).ok());
            let checked = wf.zip(seed.zip(forged)).and_then(|(wf, (seed, forged))| {
                let mut state = ExecutionState::new();
                for (seq, cmd) in [
                    (
                        1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: seed,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        3,
                        Command::SubmitJob {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (4, Command::MarkRunning { job }),
                    (
                        5,
                        Command::ReportSuccess {
                            job,
                            outcome: tag,
                            output_context_id: forged,
                            proposed_expansion: None,
                        },
                    ),
                ] {
                    drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                }
                assert_eq!(
                    ExecutionState::replay_with_contexts(state.event_log().accepted(), &store),
                    Err(KernelError::JobOutputNotMonotonic { job, output_context_id: forged })
                );
                Some(())
            });
            assert_eq!(checked, Some(()));
        }

        fn build_single_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        }

        fn copy_to_raw_log(
            state: &ExecutionState,
        ) -> Option<symbiote_event_log::EventLog<symbiote_kernel::Fact>> {
            let mut raw_log = symbiote_event_log::EventLog::new();
            for ev in state.event_log().accepted() {
                drop(raw_log.restore_accepted(ev.id(), ev.payload().clone()).ok()?);
            }
            Some(raw_log)
        }

        #[test]
        fn replays_historical_post_cancel_retry_evidence_while_rejecting_live_and_retried() {
            use symbiote_kernel::{
                Fact, JobPhase, RetryEvidenceCount, RetrySafetyEvidence, RetryWitnessId,
            };

            let checked = (|| -> Option<()> {
                let wf = build_single_atomic_wf()?;
                let mut store = ContextStore::<u32>::new();
                let ctx = store.intern(Context::empty()).ok()?;
                let job = JobId::const_new::<1>();
                let mut state = ExecutionState::new();
                for (seq, cmd) in (1u64..).zip([
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob {
                        job,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                    Command::RequestCancel { job },
                    Command::MarkInDoubt { job },
                ]) {
                    let ev = EventId::try_new(1, seq).ok()?;
                    drop(state.apply_with_contexts(Proposal::new(ev, cmd), &store).ok()?);
                }
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                let e6 = EventId::try_new(1, 6).ok()?;
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(e6, Command::RecordRetryEvidence { job, evidence }),
                        &store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(job)))
                );

                let mut raw_log = copy_to_raw_log(&state)?;
                let in_doubt_id = EventId::try_new(1, 5).ok()?;
                let hist_ev =
                    Fact::RetryEvidenceRecorded { job, evidence, causes: vec![in_doubt_id] };
                drop(raw_log.admit(Proposal::new(e6, hist_ev), |_, _| Ok::<(), ()>(())).ok()?);

                let mut replayed = ExecutionState::replay(raw_log.accepted()).ok()?;
                let replayed_ctx =
                    ExecutionState::replay_with_contexts(raw_log.accepted(), &store).ok()?;
                assert_eq!(
                    replayed.view().job(job).map(symbiote_kernel::JobRecord::phase),
                    Some(JobPhase::InDoubt)
                );
                assert_eq!(
                    replayed.view().job(job).map(symbiote_kernel::JobRecord::is_cancel_requested),
                    Some(true)
                );
                assert_eq!(
                    replayed.view().retry_evidence_count(job),
                    Some(RetryEvidenceCount::const_new::<1>())
                );
                assert_eq!(
                    replayed_ctx.view().retry_evidence_count(job),
                    Some(RetryEvidenceCount::const_new::<1>())
                );

                let e7 = EventId::try_new(1, 7).ok()?;
                let retry_cmd = Command::RetryJob {
                    superseded: job,
                    replacement: JobId::const_new::<2>(),
                    evidence_event: e6,
                };
                assert_eq!(
                    replayed.apply(Proposal::new(e7, retry_cmd)),
                    Err(Refusal::DomainRejected(KernelError::CancelRequestedForbidsRetry(job)))
                );
                let forged_retry = Fact::JobRetried {
                    superseded: job,
                    replacement: JobId::const_new::<2>(),
                    evidence_event: e6,
                    causes: vec![e6, in_doubt_id],
                };
                drop(raw_log.admit(Proposal::new(e7, forged_retry), |_, _| Ok::<(), ()>(())).ok()?);
                assert_eq!(
                    ExecutionState::replay(raw_log.accepted()),
                    Err(KernelError::CancelRequestedForbidsRetry(job))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn replays_historical_retry_evidence_above_per_job_cap_while_blocking_live() {
            use symbiote_kernel::{
                Fact, MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount, RetrySafetyEvidence,
                RetryWitnessId,
            };

            let checked = (|| -> Option<()> {
                let wf = build_single_atomic_wf()?;
                let mut store = ContextStore::<u32>::new();
                let ctx = store.intern(Context::empty()).ok()?;
                let j1 = JobId::const_new::<1>();
                let mut state = ExecutionState::new();
                let mut seq = 1u64;
                for cmd in [
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob {
                        job: j1,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                    Command::MarkInDoubt { job: j1 },
                ] {
                    let ev = EventId::try_new(1, seq).ok()?;
                    drop(state.apply_with_contexts(Proposal::new(ev, cmd), &store).ok()?);
                    seq += 1;
                }
                let in_doubt_ev = EventId::try_new(1, 4).ok()?;
                for idx in 1u64..=16 {
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(idx)?);
                    let ev = EventId::try_new(1, seq).ok()?;
                    let cmd = Command::RecordRetryEvidence { job: j1, evidence };
                    drop(state.apply_with_contexts(Proposal::new(ev, cmd), &store).ok()?);
                    seq += 1;
                }
                let mut raw_log = copy_to_raw_log(&state)?;
                let ev17 = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<17>());
                let fact17 = Fact::RetryEvidenceRecorded {
                    job: j1,
                    evidence: ev17,
                    causes: vec![in_doubt_ev, EventId::try_new(1, seq - 1).ok()?],
                };
                drop(
                    raw_log
                        .admit(Proposal::new(EventId::try_new(1, seq).ok()?, fact17), |_, _| {
                            Ok::<(), ()>(())
                        })
                        .ok()?,
                );
                let mut replayed =
                    ExecutionState::replay_with_contexts(raw_log.accepted(), &store).ok()?;
                assert_eq!(replayed.view().retry_evidence_count(j1), Some(RetryEvidenceCount::MAX));
                let ev18 = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<18>());
                assert_eq!(
                    replayed.apply(Proposal::new(
                        EventId::try_new(1, seq + 1).ok()?,
                        Command::RecordRetryEvidence { job: j1, evidence: ev18 },
                    )),
                    Err(Refusal::DomainRejected(KernelError::RetryEvidenceLimitExceeded {
                        job: j1,
                        max: MAX_RETRY_EVIDENCE_PER_JOB,
                    }))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn replays_historical_late_notifications_above_session_cap_while_blocking_live() {
            use symbiote_kernel::{
                Fact, LateNotificationCount, MAX_LATE_NOTIFICATIONS_PER_JOB,
                MAX_LATE_NOTIFICATIONS_PER_SESSION, RetrySafetyEvidence, RetryWitnessId,
                SessionLateNotificationCount,
            };

            let checked = (|| -> Option<()> {
                let wf = build_single_atomic_wf()?;
                let mut store = ContextStore::<u32>::new();
                let ctx = store.intern(Context::empty()).ok()?;
                let mut state = ExecutionState::new();
                let mut seq = 1u64;
                let mut push = |cmd: Command| -> Option<EventId> {
                    let ev = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    drop(state.apply_with_contexts(Proposal::new(ev, cmd), &store).ok()?);
                    Some(ev)
                };
                push(Command::StartSession {
                    session: SessionId::const_new::<2>(),
                    workflow: wf,
                    initial_context_id: ctx,
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                })?;
                push(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                })?;
                let mut retired = Vec::new();
                let mut retired_latest = Vec::new();
                for step in 1u64..=9 {
                    let cur = JobId::try_from_u64(step)?;
                    let next = JobId::try_from_u64(step + 1)?;
                    push(Command::SubmitJob {
                        job: cur,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    })?;
                    push(Command::MarkInDoubt { job: cur })?;
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(step)?);
                    let ev_id = push(Command::RecordRetryEvidence { job: cur, evidence })?;
                    let retry_ev_id = push(Command::RetryJob {
                        superseded: cur,
                        replacement: next,
                        evidence_event: ev_id,
                    })?;
                    retired.push(cur);
                    retired_latest.push(retry_ev_id);
                }
                for &job in &retired[..8] {
                    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        push(Command::RecordLateNotification { job, detail: format!("h-{idx}") })?;
                    }
                }
                let mut raw_log = copy_to_raw_log(&state)?;
                let fact513 = Fact::LateNotificationRecorded {
                    job: retired[8],
                    detail: "hist-513".to_owned(),
                    causes: vec![retired_latest[8]],
                };
                let ev513 = EventId::try_new(1, seq).ok()?;
                drop(raw_log.admit(Proposal::new(ev513, fact513), |_, _| Ok::<(), ()>(())).ok()?);
                let mut replayed =
                    ExecutionState::replay_with_contexts(raw_log.accepted(), &store).ok()?;
                assert_eq!(
                    replayed.view().session_late_notification_count(),
                    SessionLateNotificationCount::MAX
                );
                assert_eq!(
                    replayed.view().late_notification_count(retired[8]),
                    Some(LateNotificationCount::const_new::<1>())
                );
                assert_eq!(
                    replayed.apply(Proposal::new(
                        EventId::try_new(1, seq + 1).ok()?,
                        Command::RecordLateNotification {
                            job: retired[8],
                            detail: "live-514".to_owned(),
                        },
                    )),
                    Err(Refusal::DomainRejected(
                        KernelError::SessionLateNotificationLimitExceeded {
                            max: MAX_LATE_NOTIFICATIONS_PER_SESSION,
                        }
                    ))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod replay_with_contexts_and_max_events {
        use symbiote_context::{Context, ContextStore};

        use super::*;

        #[test]
        fn enforces_max_events_and_verifies_contexts() {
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
            let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
            let checked = wf.zip(ctx).zip(events).map(|((wf, ctx), (e1, e2))| {
                let mut state = ExecutionState::with_max_events(
                    symbiote_event_log::EventCapacity::const_new::<2>(),
                );
                assert!(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ctx,
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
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
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: JobId::const_new::<1>(),
                                    transition: t1,
                                    selected_indices: vec![0],
                                },
                            ),
                            &store,
                        )
                        .is_ok()
                );
                let cap1 = symbiote_event_log::EventCapacity::const_new::<1>();
                let cap2 = symbiote_event_log::EventCapacity::const_new::<2>();
                assert_eq!(
                    ExecutionState::replay_with_contexts_and_max_events(
                        state.event_log().accepted(),
                        &store,
                        cap1,
                    ),
                    Err(KernelError::ReplayLogMismatch(e2))
                );
                assert_eq!(
                    ExecutionState::replay_with_contexts_and_max_events(
                        state.event_log().accepted(),
                        &ContextStore::<u32>::new(),
                        cap2,
                    ),
                    Err(KernelError::MissingContext(ctx))
                );
                assert_eq!(
                    ExecutionState::replay_with_contexts_and_max_events(
                        state.event_log().accepted(),
                        &store,
                        cap2,
                    ),
                    Ok(state)
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn propagates_command_extraction_and_validation_errors() {
            let checked = (|| -> Option<()> {
                let store = ContextStore::<u32>::new();
                let e1 = EventId::try_new(1, 1).ok()?;
                let mut log_bad_cmd = symbiote_event_log::EventLog::new();
                let bad_cmd = log_bad_cmd
                    .admit(
                        Proposal::new(
                            e1,
                            symbiote_kernel::Fact::JobCreated {
                                scope: ROOT_SCOPE_ID,
                                revision: INITIAL_REVISION_ID,
                                job: JobId::const_new::<1>(),
                                transition: TransitionId::const_new::<1>(),
                                input_tokens: Vec::new(),
                                causes: Vec::new(),
                            },
                        ),
                        |_, _| Ok::<(), ()>(()),
                    )
                    .ok()?;
                assert_eq!(
                    ExecutionState::replay_with_contexts_and_max_events(
                        &[bad_cmd],
                        &store,
                        symbiote_event_log::EventCapacity::const_new::<2>(),
                    ),
                    Err(KernelError::UnknownScope(ROOT_SCOPE_ID))
                );
                let mut log_bad_val = symbiote_event_log::EventLog::new();
                let forged_submitted = log_bad_val
                    .admit(
                        Proposal::new(
                            e1,
                            symbiote_kernel::Fact::JobSubmitted {
                                job: JobId::const_new::<99>(),
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                                consumed_guidance_count: None,
                                causes: Vec::new(),
                            },
                        ),
                        |_, _| Ok::<(), ()>(()),
                    )
                    .ok()?;
                assert_eq!(
                    ExecutionState::replay_with_contexts_and_max_events(
                        &[forged_submitted],
                        &store,
                        symbiote_event_log::EventCapacity::const_new::<2>(),
                    ),
                    Err(KernelError::SessionNotStarted)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod restore_rejected {
        use super::*;

        #[test]
        fn records_fresh_idempotently_and_rejects_accepted_conflict() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let cap = CapabilityId::const_new::<1>();
            let wf =
                Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
            let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
            let checked = wf.zip(events).map(|(wf, (accepted_id, rejected_id))| {
                let mut state = ExecutionState::new();
                assert!(
                    state
                        .apply(Proposal::new(
                            accepted_id,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ))
                        .is_ok()
                );

                assert_eq!(state.restore_rejected(rejected_id), Ok(()));
                assert_eq!(state.restore_rejected(rejected_id), Ok(()));
                assert!(state.event_log().contains_rejected(rejected_id));
                assert_eq!(
                    state.apply(Proposal::new(
                        rejected_id,
                        Command::SubmitJob {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )),
                    Err(Refusal::RepeatedRejectedId(rejected_id))
                );

                assert_eq!(
                    state.restore_rejected(accepted_id),
                    Err(KernelError::EventIdConflict(accepted_id))
                );
                assert!(!state.event_log().contains_rejected(accepted_id));

                let mut capped = ExecutionState::with_max_events(
                    symbiote_event_log::EventCapacity::const_new::<1>(),
                );
                assert_eq!(capped.restore_rejected(rejected_id), Ok(()));
                assert_eq!(capped.restore_rejected(rejected_id), Ok(()));
                if let Ok(extra_id) = EventId::try_new(1, 3) {
                    assert_eq!(
                        capped.restore_rejected(extra_id),
                        Err(KernelError::EventLogCapacityExceeded)
                    );
                    assert!(!capped.event_log().contains_rejected(extra_id));
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod apply {
        use super::*;
        use symbiote_kernel::{JobPhase, RevisionId};

        use symbiote_kernel::FailureKind;

        fn single_atomic_workflow_apply() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        }
        #[test]
        fn event_capacity_enforcement_rejects_overflow_on_live_state() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let cap = CapabilityId::const_new::<1>();
            let wf =
                Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
            let e1 = EventId::try_new(1, 1).ok();
            let e2 = EventId::try_new(1, 2).ok();
            let checked = wf.zip(e1.zip(e2)).map(|(wf, (e1, e2))| {
                let mut state = ExecutionState::with_max_events(
                    symbiote_event_log::EventCapacity::const_new::<1>(),
                );
                let cmd = Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                };
                assert!(state.apply(Proposal::new(e1, cmd)).is_ok());
                // Second event exceeds max_events = 1 and is refused without mutating state.
                let create = Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<1>(),
                    transition: t1,
                    selected_indices: vec![0],
                };
                assert_eq!(state.apply(Proposal::new(e2, create)), Err(Refusal::CapacityExceeded));
                assert_eq!(state.view().job(JobId::const_new::<1>()), None);
                assert_eq!(state.view().scope_revision(ROOT_SCOPE_ID), Some(INITIAL_REVISION_ID));
                assert!(state.view().scope_marking(ROOT_SCOPE_ID).is_some());
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_duplicate_event_id_on_live_apply() {
            let checked = (|| -> Option<()> {
                let wf = single_atomic_workflow_apply()?;
                let job = JobId::const_new::<1>();
                let [e1, e2, e3, e4, late] = [
                    EventId::try_new(1, 1).ok()?,
                    EventId::try_new(1, 2).ok()?,
                    EventId::try_new(1, 3).ok()?,
                    EventId::try_new(1, 4).ok()?,
                    EventId::try_new(2, 1).ok()?,
                ];
                let mut state = ExecutionState::new();
                for (eid, cmd) in [
                    (
                        e1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ),
                    (
                        e2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        e3,
                        Command::SubmitJob {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (e4, Command::ReportFailure { job, reason: FailureKind::TimedOut }),
                    (late, Command::RecordLateNotification { job, detail: "first".to_owned() }),
                ] {
                    drop(state.apply(Proposal::new(eid, cmd)).ok()?);
                }
                assert_eq!(state.view().late_notifications(job), &[late]);

                // Live apply rejects duplicate EventId without duplicating late_notifications.
                assert_eq!(
                    state.apply(Proposal::new(
                        late,
                        Command::RecordLateNotification { job, detail: "dup".to_owned() },
                    )),
                    Err(Refusal::RepeatedAcceptedId(late))
                );
                assert_eq!(state.view().late_notifications(job), &[late]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn run_root_atomic(
            state: &mut ExecutionState,
            producer: u16,
            start_seq: u64,
            job: JobId,
            transition: TransitionId,
            proposed_expansion: Option<WorkflowNet<CapabilityId, GuardTag>>,
        ) -> Option<(EventId, EventId)> {
            let create_ev = EventId::try_new(producer, start_seq).ok()?;
            let succ_ev = EventId::try_new(producer, start_seq + 3).ok()?;
            for (eid, cmd) in [
                (
                    create_ev,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition,
                        selected_indices: vec![0],
                    },
                ),
                (
                    EventId::try_new(producer, start_seq + 1).ok()?,
                    Command::SubmitJob {
                        job,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (EventId::try_new(producer, start_seq + 2).ok()?, Command::MarkRunning { job }),
                (
                    succ_ev,
                    Command::ReportSuccess {
                        job,
                        outcome: GuardTag::const_new::<1>(),
                        output_context_id: ContextId::const_new::<1>(),
                        proposed_expansion,
                    },
                ),
            ] {
                drop(state.apply(Proposal::new(eid, cmd)).ok()?);
            }
            Some((create_ev, succ_ev))
        }

        fn setup_two_pending_root_splices() -> Option<(ExecutionState, [EventId; 6])> {
            let [p1, p2, p3, p4, p5, p6] = [
                PlaceId::const_new::<1>(),
                PlaceId::const_new::<2>(),
                PlaceId::const_new::<3>(),
                PlaceId::const_new::<4>(),
                PlaceId::const_new::<5>(),
                PlaceId::const_new::<6>(),
            ];
            let [t1, t2, t3, t4] = [
                TransitionId::const_new::<1>(),
                TransitionId::const_new::<2>(),
                TransitionId::const_new::<3>(),
                TransitionId::const_new::<4>(),
            ];
            let cap = CapabilityId::const_new::<1>();
            let root_wf = WorkflowNet::try_new(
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
                        Transition::try_atomic(
                            t4,
                            vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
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
            let child_wf = single_atomic_workflow_apply()?;

            let mut state = ExecutionState::new();
            let e_start = EventId::try_new(1, 1).ok()?;
            drop(
                state
                    .apply(Proposal::new(
                        e_start,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: root_wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );
            let (e_c1, _) = run_root_atomic(&mut state, 1, 2, JobId::const_new::<1>(), t1, None)?;
            // Create t2 with higher producer (5, 1) and t3 with lower producer (3, 1)
            // so reader EventIds arrive out of order and must sort ascending in splice causes.
            let (e_c2, succ_t2) = run_root_atomic(
                &mut state,
                5,
                1,
                JobId::const_new::<2>(),
                t2,
                Some(child_wf.clone()),
            )?;
            let (e_c3, succ_t3) =
                run_root_atomic(&mut state, 3, 1, JobId::const_new::<3>(), t3, Some(child_wf))?;
            Some((state, [e_start, e_c1, e_c2, e_c3, succ_t2, succ_t3]))
        }

        #[test]
        fn enforces_monotonic_revisions_and_deduplicated_reader_causes_across_consecutive_splices()
        {
            let checked = (|| -> Option<()> {
                let (mut state, [e_start, e_c1, e_c2, e_c3, succ_t2, succ_t3]) =
                    setup_two_pending_root_splices()?;

                // Equal initial revision is rejected.
                assert_eq!(
                    state.apply(Proposal::new(
                        EventId::try_new(6, 1).ok()?,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: succ_t2,
                            new_revision: INITIAL_REVISION_ID,
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::RevisionNotStrictlyIncreasing {
                        current: INITIAL_REVISION_ID,
                        proposed: INITIAL_REVISION_ID,
                    }))
                );

                // First splice to revision 3 cites [source, start, sorted readers (e_c1 < e_c3 < e_c2)].
                let rev3 = RevisionId::const_new::<3>();
                let e_splice1 = EventId::try_new(6, 2).ok()?;
                let accepted1 = state
                    .apply(Proposal::new(
                        e_splice1,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: succ_t2,
                            new_revision: rev3,
                        },
                    ))
                    .ok()?;
                assert_eq!(
                    accepted1.payload(),
                    &symbiote_kernel::Fact::SpliceAdmitted {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: succ_t2,
                        new_revision: rev3,
                        causes: vec![succ_t2, e_start, e_c1, e_c3, e_c2],
                    }
                );
                assert_eq!(state.view().highest_revision(), rev3);
                assert_eq!(state.view().scope_revision(ROOT_SCOPE_ID), Some(rev3));

                // Lower (2) and equal (3) revisions are rejected after moving to revision 3.
                for bad_rev in [RevisionId::const_new::<2>(), rev3] {
                    let bad_eid = EventId::try_new(6, 2 + bad_rev.as_u64()).ok()?;
                    assert_eq!(
                        state.apply(Proposal::new(
                            bad_eid,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: succ_t3,
                                new_revision: bad_rev,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::RevisionNotStrictlyIncreasing {
                            current: rev3,
                            proposed: bad_rev,
                        }))
                    );
                }

                // Create one fresh reader after splice 1 on the newly spliced transition.
                let fresh_ready = state.view().ready_atomic_transitions();
                assert_eq!(fresh_ready.len(), 1);
                let e_fresh = EventId::try_new(6, 10).ok()?;
                drop(
                    state
                        .apply(Proposal::new(
                            e_fresh,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: JobId::const_new::<4>(),
                                transition: fresh_ready[0].transition,
                                selected_indices: fresh_ready[0].selected_indices.clone(),
                            },
                        ))
                        .ok()?,
                );

                // Second splice to revision 9 resets prior readers, deduplicates e_splice1,
                // and cites only [succ_t3, e_splice1, e_fresh].
                let rev9 = RevisionId::const_new::<9>();
                let e_splice2 = EventId::try_new(6, 11).ok()?;
                let accepted2 = state
                    .apply(Proposal::new(
                        e_splice2,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: succ_t3,
                            new_revision: rev9,
                        },
                    ))
                    .ok()?;
                assert_eq!(
                    accepted2.payload(),
                    &symbiote_kernel::Fact::SpliceAdmitted {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: succ_t3,
                        new_revision: rev9,
                        causes: vec![succ_t3, e_splice1, e_fresh],
                    }
                );
                assert_eq!(state.view().highest_revision(), rev9);
                assert_eq!(state.view().scope_revision(ROOT_SCOPE_ID), Some(rev9));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn interior_sibling_wf(cap: CapabilityId) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let [p1, p2, p3, p4, p5, p6] = [
                PlaceId::const_new::<1>(),
                PlaceId::const_new::<2>(),
                PlaceId::const_new::<3>(),
                PlaceId::const_new::<4>(),
                PlaceId::const_new::<5>(),
                PlaceId::const_new::<6>(),
            ];
            let dep = |p| InputPort::dependency(p, None);
            let tr = |id, ins, outs| Transition::try_atomic(id, ins, outs, cap).ok();
            let net = PetriNet::try_new(
                vec![p1, p2, p3, p4, p5, p6],
                vec![
                    tr(TransitionId::const_new::<1>(), vec![dep(p1)], vec![p2, p3])?,
                    tr(TransitionId::const_new::<2>(), vec![dep(p2)], vec![p4])?,
                    tr(TransitionId::const_new::<3>(), vec![dep(p3)], vec![p4])?,
                    // t4 writes only to interior place p5 (zero exit outputs).
                    tr(TransitionId::const_new::<4>(), vec![dep(p4)], vec![p5])?,
                    tr(TransitionId::const_new::<5>(), vec![dep(p5)], vec![p6])?,
                ],
            )
            .ok()?;
            WorkflowNet::try_new(net, p1, p6, Vec::new()).ok()
        }

        fn finish_job_step(
            state: &mut ExecutionState,
            seq: &mut u64,
            job: JobId,
            ready: &symbiote_kernel::ReadyTransition,
            expansion: Option<WorkflowNet<CapabilityId, GuardTag>>,
        ) -> Option<EventId> {
            let _ = apply_seq(
                state,
                seq,
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job,
                    transition: ready.transition,
                    selected_indices: ready.selected_indices.clone(),
                },
            )?;
            let _ = apply_seq(
                state,
                seq,
                Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None },
            )?;
            let _ = apply_seq(state, seq, Command::MarkRunning { job })?;
            apply_seq(
                state,
                seq,
                Command::ReportSuccess {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    output_context_id: ContextId::const_new::<1>(),
                    proposed_expansion: expansion,
                },
            )
        }

        fn run_nested_continuation_splices(
            st: &mut ExecutionState,
            seq: &mut u64,
            child: &WorkflowNet<CapabilityId, GuardTag>,
        ) -> Option<()> {
            let g1 = GuardTag::const_new::<1>();
            let ctx = ContextId::const_new::<1>();
            let ready_in_cont = |state: &ExecutionState, rev: RevisionId| {
                let view = state.view();
                let wf =
                    view.scope_continuations(ROOT_SCOPE_ID).into_iter().find(|(r, _)| *r == rev)?.1;
                view.ready_atomic_transitions()
                    .into_iter()
                    .find(|r| wf.net().transition(r.transition).is_some())
            };
            let t4_ready = ready_in_cont(st, RevisionId::const_new::<3>())?;
            let [ja, jb] = [JobId::const_new::<24>(), JobId::const_new::<25>()];
            for job in [ja, jb] {
                for cmd in [
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: t4_ready.transition,
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob {
                        job,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                    Command::MarkRunning { job },
                ] {
                    let _ = apply_seq(st, seq, cmd)?;
                }
            }
            let mut results = Vec::new();
            for job in [ja, jb] {
                results.push(apply_seq(
                    st,
                    seq,
                    Command::ReportSuccess {
                        job,
                        outcome: g1,
                        output_context_id: ctx,
                        proposed_expansion: Some(child.clone()),
                    },
                )?);
            }
            for (ev, rev) in [
                (results[0], RevisionId::const_new::<5>()),
                (results[1], RevisionId::const_new::<6>()),
            ] {
                let _ = apply_seq(
                    st,
                    seq,
                    Command::AdmitSplice {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: ev,
                        new_revision: rev,
                    },
                )?;
            }
            let r6 = ready_in_cont(st, RevisionId::const_new::<6>())?;
            let _ = finish_job_step(st, seq, JobId::const_new::<26>(), &r6, None)?;
            Some(())
        }

        #[test]
        fn nested_continuation_inside_non_exit_outer_transition_preserves_exit_routing() {
            let checked = (|| -> Option<()> {
                let g1 = GuardTag::const_new::<1>();
                let ctx = ContextId::const_new::<1>();
                let ready_in_cont = |state: &ExecutionState, rev: RevisionId| {
                    let view = state.view();
                    let wf = view
                        .scope_continuations(ROOT_SCOPE_ID)
                        .into_iter()
                        .find(|(r, _)| *r == rev)?
                        .1;
                    view.ready_atomic_transitions()
                        .into_iter()
                        .find(|r| wf.net().transition(r.transition).is_some())
                };
                let cap_r3 = CapabilityId::const_new::<11>();
                let cap_r4 = CapabilityId::const_new::<12>();
                let cap_r6 = CapabilityId::const_new::<13>();
                let child = linear_steps_wf(1, cap_r6)?;
                let (mut st, _) = common_support::seed_sibling_continuation_state(
                    CapabilityId::const_new::<10>(),
                    cap_r3,
                    ctx,
                    g1,
                )?;
                let mut seq = 100u64;
                let r3 = ready_in_cont(&st, RevisionId::const_new::<3>())?;
                let res_r3 = finish_job_step(
                    &mut st,
                    &mut seq,
                    JobId::const_new::<20>(),
                    &r3,
                    Some(interior_sibling_wf(cap_r4)?),
                )?;
                let _ = apply_seq(
                    &mut st,
                    &mut seq,
                    Command::AdmitSplice {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: res_r3,
                        new_revision: RevisionId::const_new::<4>(),
                    },
                )?;
                for j_raw in 21u64..=23 {
                    let ready = ready_in_cont(&st, RevisionId::const_new::<3>())?;
                    let _ = finish_job_step(
                        &mut st,
                        &mut seq,
                        JobId::try_from_u64(j_raw)?,
                        &ready,
                        None,
                    )?;
                }
                run_nested_continuation_splices(&mut st, &mut seq, &child)?;
                assert_eq!(st.view().scope_continuations(ROOT_SCOPE_ID).len(), 2);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn two_step_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let cap = CapabilityId::const_new::<1>();
            let tr1 = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                cap,
            )
            .ok()?;
            let tr2 = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p3],
                cap,
            )
            .ok()?;
            let net = PetriNet::try_new(vec![p1, p2, p3], vec![tr1, tr2]).ok()?;
            WorkflowNet::try_new(net, p1, p3, Vec::new()).ok()
        }

        fn multi_exit_wf(exit_reps: usize) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let tr = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2; exit_reps],
                CapabilityId::const_new::<1>(),
            )
            .ok()?;
            let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
            WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
        }

        fn run_job_plain(
            state: &mut ExecutionState,
            seq: &mut u64,
            job: JobId,
            tr: TransitionId,
            exp: Option<WorkflowNet<CapabilityId, GuardTag>>,
        ) -> Option<EventId> {
            let g1 = GuardTag::const_new::<1>();
            let ctx = ContextId::const_new::<1>();
            *seq += 1;
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, *seq).ok()?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: tr,
                            selected_indices: vec![0],
                        },
                    ))
                    .ok()?,
            );
            *seq += 1;
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, *seq).ok()?,
                        Command::SubmitJob {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ))
                    .ok()?,
            );
            *seq += 1;
            drop(
                state
                    .apply(Proposal::new(
                        EventId::try_new(1, *seq).ok()?,
                        Command::MarkRunning { job },
                    ))
                    .ok()?,
            );
            *seq += 1;
            let succ_ev = EventId::try_new(1, *seq).ok()?;
            drop(
                state
                    .apply(Proposal::new(
                        succ_ev,
                        Command::ReportSuccess {
                            job,
                            outcome: g1,
                            output_context_id: ctx,
                            proposed_expansion: exp,
                        },
                    ))
                    .ok()?,
            );
            Some(succ_ev)
        }

        fn created_job_state() -> Option<(ExecutionState, u64)> {
            let mut state = ExecutionState::new();
            let ev = |n| EventId::try_new(1, n).ok();
            drop(
                state
                    .apply(Proposal::new(
                        ev(1)?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: two_step_wf()?,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(Proposal::new(
                        ev(2)?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: JobId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ))
                    .ok()?,
            );
            Some((state, 2))
        }

        #[test]
        fn rejects_invalid_submit_unknown_phase_and_cancel_mismatch() {
            let checked = (|| -> Option<()> {
                let (mut state, mut seq) = created_job_state()?;
                let j1 = JobId::const_new::<1>();
                let missing_job = JobId::const_new::<99>();
                let mut ev = || {
                    seq += 1;
                    EventId::try_new(1, seq).ok()
                };
                assert_eq!(
                    state.apply(Proposal::new(ev()?, Command::MarkRunning { job: missing_job })),
                    Err(Refusal::DomainRejected(KernelError::UnknownJob(missing_job)))
                );
                let submit = Command::SubmitJob {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                };
                drop(state.apply(Proposal::new(ev()?, submit.clone())).ok()?);
                assert_eq!(
                    state.apply(Proposal::new(ev()?, submit)),
                    Err(Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
                        job: j1,
                        phase: JobPhase::Submitted,
                    }))
                );
                let probe_ev = EventId::try_new(1, 900).ok()?;
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::AcknowledgeCancel { job: missing_job, cancel_event: probe_ev },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownJob(missing_job)))
                );
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::AcknowledgeCancel { job: j1, cancel_event: probe_ev },
                    )),
                    Err(Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
                        job: j1,
                        phase: JobPhase::Submitted,
                    }))
                );
                drop(state.apply(Proposal::new(ev()?, Command::MarkRunning { job: j1 })).ok()?);
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::AcknowledgeCancel { job: j1, cancel_event: probe_ev },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CancelNotRequested(j1)))
                );
                let cancel_ev = ev()?;
                drop(
                    state
                        .apply(Proposal::new(cancel_ev, Command::RequestCancel { job: j1 }))
                        .ok()?,
                );
                let wrong_ev = EventId::try_new(1, 999).ok()?;
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::AcknowledgeCancel { job: j1, cancel_event: wrong_ev },
                    )),
                    Err(Refusal::DomainRejected(KernelError::CancelRequestMismatch {
                        job: j1,
                        expected: cancel_ev,
                        supplied: wrong_ev,
                    }))
                );
                assert!(
                    state
                        .apply(Proposal::new(
                            ev()?,
                            Command::AcknowledgeCancel { job: j1, cancel_event: cancel_ev },
                        ))
                        .is_ok()
                );
                // Replaying a forged CancelAcknowledged fact with empty causes fails closed.
                let mut forged_log = symbiote_event_log::EventLog::new();
                for accepted in state.event_log().accepted() {
                    let payload = match accepted.payload() {
                        symbiote_kernel::Fact::CancelAcknowledged { job, .. } => {
                            symbiote_kernel::Fact::CancelAcknowledged {
                                job: *job,
                                causes: Vec::new(),
                            }
                        }
                        other => other.clone(),
                    };
                    drop(forged_log.restore_accepted(accepted.id(), payload).ok()?);
                }
                let ack_id = state.event_log().accepted().last()?.id();
                assert_eq!(
                    ExecutionState::replay(forged_log.accepted()),
                    Err(KernelError::ReplayLogMismatch(ack_id))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_simple_phase_and_retry_evidence_errors() {
            use symbiote_kernel::{RetrySafetyEvidence, RetryWitnessId};

            let checked = (|| -> Option<()> {
                let (mut state, mut seq) = created_job_state()?;
                let j1 = JobId::const_new::<1>();
                let missing = JobId::const_new::<99>();
                let mut ev = || {
                    seq += 1;
                    EventId::try_new(1, seq).ok()
                };
                assert_eq!(
                    state.apply(Proposal::new(ev()?, Command::MarkRunning { job: j1 })),
                    Err(Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
                        job: j1,
                        phase: JobPhase::Created,
                    }))
                );
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(1)?);
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::RecordRetryEvidence { job: missing, evidence },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownJob(missing)))
                );
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::RecordRetryEvidence { job: j1, evidence },
                    )),
                    Err(Refusal::DomainRejected(KernelError::InvalidPhaseTransition {
                        job: j1,
                        phase: JobPhase::Created,
                    }))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_late_notification_unknown_non_terminal_and_per_job_limit() {
            use symbiote_kernel::Fact;
            use symbiote_kernel::{FailureKind, MAX_LATE_NOTIFICATIONS_PER_JOB};

            let checked = (|| -> Option<()> {
                let (mut state, mut seq) = created_job_state()?;
                let j1 = JobId::const_new::<1>();
                let missing = JobId::const_new::<99>();
                let mut ev = || {
                    seq += 1;
                    EventId::try_new(1, seq).ok()
                };
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::RecordLateNotification { job: missing, detail: String::from("x") },
                    )),
                    Err(Refusal::DomainRejected(KernelError::UnknownJob(missing)))
                );
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::RecordLateNotification { job: j1, detail: String::from("early") },
                    )),
                    Err(Refusal::DomainRejected(
                        KernelError::LateNotificationRequiresTerminalPredecessor {
                            job: j1,
                            phase: JobPhase::Created,
                        }
                    ))
                );
                drop(
                    state
                        .apply(Proposal::new(
                            ev()?,
                            Command::ReportFailure {
                                job: j1,
                                reason: FailureKind::CapabilityError,
                            },
                        ))
                        .ok()?,
                );
                for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                    drop(
                        state
                            .apply(Proposal::new(
                                ev()?,
                                Command::RecordLateNotification {
                                    job: j1,
                                    detail: format!("late-{idx}"),
                                },
                            ))
                            .ok()?,
                    );
                }
                assert_eq!(
                    state.apply(Proposal::new(
                        ev()?,
                        Command::RecordLateNotification {
                            job: j1,
                            detail: String::from("overflow"),
                        },
                    )),
                    Err(Refusal::DomainRejected(KernelError::LateNotificationLimitExceeded {
                        job: j1,
                        max: MAX_LATE_NOTIFICATIONS_PER_JOB,
                    }))
                );
                let mut log = symbiote_event_log::EventLog::new();
                for acc in state.event_log().accepted() {
                    drop(log.restore_accepted(acc.id(), acc.payload().clone()).ok()?);
                }
                let last_cause = state.event_log().accepted().last()?.id();
                drop(
                    log.admit(
                        Proposal::new(
                            ev()?,
                            Fact::LateNotificationRecorded {
                                job: j1,
                                detail: String::from("replay-overflow"),
                                causes: vec![last_cause],
                            },
                        ),
                        |_, _| Ok::<(), ()>(()),
                    )
                    .ok()?,
                );
                assert_eq!(
                    ExecutionState::replay(log.accepted()),
                    Err(KernelError::LateNotificationLimitExceeded {
                        job: j1,
                        max: MAX_LATE_NOTIFICATIONS_PER_JOB,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_inadmissible_second_isolated_splice_on_already_spliced_target() {
            let checked = (|| -> Option<()> {
                let p_entry = PlaceId::const_new::<1>();
                let p_mid = PlaceId::const_new::<2>();
                let p_exit = PlaceId::const_new::<3>();
                let cap = CapabilityId::const_new::<1>();
                let tr_fork = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p_entry, None)],
                    vec![p_mid, p_mid],
                    cap,
                )
                .ok()?;
                let tr_target = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p_mid, None)],
                    vec![p_exit, p_exit],
                    cap,
                )
                .ok()?;
                let fork_net =
                    PetriNet::try_new(vec![p_entry, p_mid, p_exit], vec![tr_fork, tr_target])
                        .ok()?;
                let fork_wf = WorkflowNet::try_new(fork_net, p_entry, p_exit, Vec::new()).ok()?;
                let mut s = ExecutionState::new();
                let mut seq = 1u64;
                drop(
                    s.apply(Proposal::new(
                        EventId::try_new(1, seq).ok()?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: fork_wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?,
                );
                let _ = run_job_plain(
                    &mut s,
                    &mut seq,
                    JobId::const_new::<1>(),
                    TransitionId::const_new::<1>(),
                    None,
                )?;
                let res1 = run_job_plain(
                    &mut s,
                    &mut seq,
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<2>(),
                    Some(multi_exit_wf(1)?),
                )?;
                let res2 = run_job_plain(
                    &mut s,
                    &mut seq,
                    JobId::const_new::<3>(),
                    TransitionId::const_new::<2>(),
                    Some(multi_exit_wf(33)?),
                )?;
                seq += 1;
                drop(
                    s.apply(Proposal::new(
                        EventId::try_new(1, seq).ok()?,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: res1,
                            new_revision: RevisionId::const_new::<2>(),
                        },
                    ))
                    .ok()?,
                );
                seq += 1;
                let res = s.apply(Proposal::new(
                    EventId::try_new(1, seq).ok()?,
                    Command::AdmitSplice {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: res2,
                        new_revision: RevisionId::const_new::<3>(),
                    },
                ));
                assert!(matches!(
                    res,
                    Err(Refusal::DomainRejected(KernelError::SpliceRejected(_)))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn fork_target_wf(target_exit_reps: usize) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            fork_target_wf_with(target_exit_reps, &[])
        }

        /// The step `target` writes the exit `target_exit_reps` times and each of `terminals` once.
        fn fork_target_wf_with(
            target_exit_reps: usize,
            terminals: &[PlaceId],
        ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p_entry = PlaceId::const_new::<1>();
            let p_mid = PlaceId::const_new::<2>();
            let p_exit = PlaceId::const_new::<3>();
            let cap = CapabilityId::const_new::<1>();
            let tr_fork = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p_entry, None)],
                vec![p_mid, p_mid],
                cap,
            )
            .ok()?;
            let tr_target = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p_mid, None)],
                [vec![p_exit; target_exit_reps], terminals.to_vec()].concat(),
                cap,
            )
            .ok()?;
            let places = [&[p_entry, p_mid, p_exit], terminals].concat();
            let net = PetriNet::try_new(places, vec![tr_fork, tr_target]).ok()?;
            WorkflowNet::try_new(net, p_entry, p_exit, terminals.to_vec()).ok()
        }

        /// Run the steps `fork` and twice `target`, splice `child` for both results, and return
        /// the steps of the second copy, which is isolated in a continuation.
        fn splice_twice(
            state: &mut ExecutionState,
            seq: &mut u64,
            next_job: &mut u64,
            [fork, target]: [TransitionId; 2],
            child: &WorkflowNet<CapabilityId, GuardTag>,
        ) -> Option<Vec<TransitionId>> {
            let mut job = || {
                *next_job += 1;
                JobId::try_from_u64(*next_job)
            };
            let _ = run_job_plain(state, seq, job()?, fork, None)?;
            let first = run_job_plain(state, seq, job()?, target, Some(child.clone()))?;
            let second = run_job_plain(state, seq, job()?, target, Some(child.clone()))?;
            for source_result_event in [first, second] {
                let new_revision =
                    RevisionId::try_from_u64(state.view().highest_revision().as_u64() + 1)?;
                *seq += 1;
                let splice = Command::AdmitSplice {
                    scope: ROOT_SCOPE_ID,
                    source_result_event,
                    new_revision,
                };
                drop(state.apply(Proposal::new(EventId::try_new(1, *seq).ok()?, splice)).ok()?);
            }
            let (_, copy) = state.view().scope_continuations(ROOT_SCOPE_ID).pop()?;
            Some(copy.net().transitions().iter().map(Transition::id).collect())
        }

        /// A scope with a net inside a net beside the main one.
        struct Nested {
            state: ExecutionState,
            seq: u64,
            next_job: JobId,
            /// The only step of the innermost net, ready to run.
            innermost: TransitionId,
        }

        /// Splice `child` into `root`, and a net of one step into that copy of `child`.
        fn nest(
            root: WorkflowNet<CapabilityId, GuardTag>,
            child: &WorkflowNet<CapabilityId, GuardTag>,
        ) -> Option<Nested> {
            let mut state = ExecutionState::new();
            let (mut seq, mut job) = (1u64, 0u64);
            let start = Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: root,
                initial_context_id: ContextId::const_new::<1>(),
                entry_outcome: GuardTag::const_new::<1>(),
                run_salt: None,
            };
            drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, start)).ok()?);
            let steps = [TransitionId::const_new::<1>(), TransitionId::const_new::<2>()];
            let nested =
                splice_twice(&mut state, &mut seq, &mut job, steps, child)?.try_into().ok()?;
            let innermost =
                *splice_twice(&mut state, &mut seq, &mut job, nested, &multi_exit_wf(1)?)?
                    .first()?;
            Some(Nested { state, seq, next_job: JobId::try_from_u64(job + 1)?, innermost })
        }

        /// Tell, for each entry of `exits`, whether the innermost net admits a splice that writes
        /// its exit that many times.
        fn innermost_admissibility<const N: usize>(
            root: WorkflowNet<CapabilityId, GuardTag>,
            child: &WorkflowNet<CapabilityId, GuardTag>,
            exits: [usize; N],
        ) -> Option<[Option<symbiote_kernel::SpliceAdmissibility>; N]> {
            let Nested { state, seq, next_job, innermost } = nest(root, child)?;
            Some(exits.map(|exits| {
                let (mut state, mut seq) = (state.clone(), seq);
                let expansion = Some(multi_exit_wf(exits)?);
                let result = run_job_plain(&mut state, &mut seq, next_job, innermost, expansion)?;
                state.view().pending_splice_admissibility(ROOT_SCOPE_ID, result)
            }))
        }

        /// The step that the innermost net replaced writes a terminal of the middle net and the
        /// exit of it, and the exit stands for two outputs in the main net.
        #[test]
        fn a_token_at_the_innermost_exit_reaches_the_middle_and_the_main_net() {
            let checked = (|| -> Option<()> {
                let child = fork_target_wf_with(1, &[PlaceId::const_new::<4>()])?;
                let Nested { mut state, mut seq, next_job, innermost } =
                    nest(fork_target_wf(2)?, &child)?;
                let [(middle, middle_net), (inner, inner_net)]: [_; 2] =
                    state.view().scope_continuations(ROOT_SCOPE_ID).try_into().ok()?;
                let terminal = *middle_net.terminals().first()?;
                let (middle_exit, inner_exit) = (middle_net.exit(), inner_net.exit());
                let tokens = |state: &ExecutionState| -> Option<[usize; 4]> {
                    let view = state.view();
                    let main = view.scope_marking(ROOT_SCOPE_ID)?;
                    let middle = view.scope_continuation_marking(ROOT_SCOPE_ID, middle)?;
                    let inner = view.scope_continuation_marking(ROOT_SCOPE_ID, inner)?;
                    Some([
                        main.count_at(PlaceId::const_new::<3>()),
                        middle.count_at(terminal),
                        middle.count_at(middle_exit),
                        inner.count_at(inner_exit),
                    ])
                };
                let [main, in_terminal, 0, 0] = tokens(&state)? else {
                    return None;
                };
                let _ = run_job_plain(&mut state, &mut seq, next_job, innermost, None)?;
                assert_eq!(tokens(&state)?, [main + 2, in_terminal + 1, 0, 0]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        /// One token at the exit of the innermost net becomes 2 x 4 tokens in the scope, so a
        /// splice there may write its exit 8 times (64 tokens) but not 9 times.
        #[test]
        fn counts_the_exit_fanout_of_every_enclosing_continuation() {
            use symbiote_kernel::SpliceAdmissibility::{Admissible, Inadmissible};
            let checked =
                (|| innermost_admissibility(fork_target_wf(2)?, &fork_target_wf(4)?, [8, 9]))();
            assert_eq!(checked, Some([Some(Admissible), Some(Inadmissible)]));
        }

        /// A terminal has exactly one incoming arc. The innermost net reaches a terminal of each
        /// net around it, so a splice there must write its exit exactly once.
        #[test]
        fn protects_the_terminals_of_every_enclosing_net() {
            use symbiote_kernel::SpliceAdmissibility::{Admissible, Inadmissible};
            let terminal: &[PlaceId] = &[PlaceId::const_new::<4>()];
            for (outermost, middle) in [(terminal, &[][..]), (&[][..], terminal)] {
                let checked = (|| {
                    let root = fork_target_wf_with(1, outermost)?;
                    innermost_admissibility(root, &fork_target_wf_with(1, middle)?, [1, 2])
                })();
                assert_eq!(checked, Some([Some(Admissible), Some(Inadmissible)]));
            }
        }

        #[test]
        fn admits_nested_splice_inside_isolated_continuation() {
            let checked = (|| -> Option<()> {
                let mut seq2 = 1u64;
                let mut tmp = ExecutionState::new();
                drop(
                    tmp.apply(Proposal::new(
                        EventId::try_new(1, seq2).ok()?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: fork_target_wf(1)?,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?,
                );
                let _ = run_job_plain(
                    &mut tmp,
                    &mut seq2,
                    JobId::const_new::<1>(),
                    TransitionId::const_new::<1>(),
                    None,
                )?;
                let r1 = run_job_plain(
                    &mut tmp,
                    &mut seq2,
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<2>(),
                    Some(multi_exit_wf(1)?),
                )?;
                let r2 = run_job_plain(
                    &mut tmp,
                    &mut seq2,
                    JobId::const_new::<3>(),
                    TransitionId::const_new::<2>(),
                    Some(multi_exit_wf(1)?),
                )?;
                for (src, rev) in [(r1, 2u64), (r2, 3u64)] {
                    seq2 += 1;
                    drop(
                        tmp.apply(Proposal::new(
                            EventId::try_new(1, seq2).ok()?,
                            Command::AdmitSplice {
                                scope: ROOT_SCOPE_ID,
                                source_result_event: src,
                                new_revision: RevisionId::try_from_u64(rev)?,
                            },
                        ))
                        .ok()?,
                    );
                }
                let cont_tr = tmp
                    .view()
                    .ready_atomic_transitions()
                    .into_iter()
                    .find(|r| r.transition != TransitionId::const_new::<3>())
                    .map(|r| r.transition)?;
                let r3 = run_job_plain(
                    &mut tmp,
                    &mut seq2,
                    JobId::const_new::<4>(),
                    cont_tr,
                    Some(multi_exit_wf(1)?),
                )?;
                seq2 += 1;
                drop(
                    tmp.apply(Proposal::new(
                        EventId::try_new(1, seq2).ok()?,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: r3,
                            new_revision: RevisionId::const_new::<4>(),
                        },
                    ))
                    .ok()?,
                );
                assert_eq!(tmp.view().highest_revision(), RevisionId::const_new::<4>());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod replay_with_max_events {
        use super::*;

        #[test]
        fn event_capacity_enforcement_rejects_overflow_on_replay_state() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let cap = CapabilityId::const_new::<1>();
            let wf =
                Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
            let e1 = EventId::try_new(1, 1).ok();
            let e2 = EventId::try_new(1, 2).ok();
            let checked = wf.zip(e1.zip(e2)).map(|(wf, (e1, e2))| {
                let cap1 = symbiote_event_log::EventCapacity::const_new::<1>();
                let mut state = ExecutionState::with_max_events(cap1);
                let cmd = Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                };
                assert!(state.apply(Proposal::new(e1, cmd)).is_ok());

                // Replay with explicit max_events preserves capacity and still refuses e2.
                let replayed =
                    ExecutionState::replay_with_max_events(state.event_log().accepted(), cap1);
                assert_eq!(replayed.as_ref().map(|s| s.event_log().max_events()), Ok(cap1));
                assert_eq!(
                    replayed.map(|mut restored_state| {
                        restored_state.apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: JobId::const_new::<1>(),
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ))
                    }),
                    Ok(Err(Refusal::CapacityExceeded))
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod replay {
        use symbiote_event_log::EventLog;

        use super::*;
        use symbiote_kernel::Fact;
        use symbiote_kernel::{
            CompositeEntryRejectionReason, FailureKind, JobPhase, RetrySafetyEvidence,
            RetryWitnessId,
        };

        #[test]
        fn rejects_duplicate_event_id_on_replay() {
            let checked = (|| -> Option<()> {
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
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                let job = JobId::const_new::<1>();
                let [e1, e2, e3, e4, late] = [
                    EventId::try_new(1, 1).ok()?,
                    EventId::try_new(1, 2).ok()?,
                    EventId::try_new(1, 3).ok()?,
                    EventId::try_new(1, 4).ok()?,
                    EventId::try_new(2, 1).ok()?,
                ];
                let mut state = ExecutionState::new();
                for (eid, cmd) in [
                    (
                        e1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ),
                    (
                        e2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: t1,
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        e3,
                        Command::SubmitJob {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (e4, Command::ReportFailure { job, reason: FailureKind::TimedOut }),
                    (late, Command::RecordLateNotification { job, detail: "first".to_owned() }),
                ] {
                    drop(state.apply(Proposal::new(eid, cmd)).ok()?);
                }

                // Replay rejects a log containing a duplicated accepted EventId.
                let mut dup_log = state.event_log().accepted().to_vec();
                let dup_event = dup_log.last()?.clone();
                dup_log.push(dup_event);
                assert_eq!(
                    ExecutionState::replay(&dup_log),
                    Err(KernelError::ReplayLogMismatch(late))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_forged_retry_and_late_notification_facts_for_non_matching_phases() {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let tr = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;

                let ev = |n| EventId::try_new(1, n).ok();
                let j1 = JobId::const_new::<1>();
                let mut state = ExecutionState::new();
                drop(
                    state
                        .apply(Proposal::new(
                            ev(1)?,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ))
                        .ok()?,
                );
                let created = state
                    .apply(Proposal::new(
                        ev(2)?,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ))
                    .ok()?;

                let mut log_retry = EventLog::new();
                for acc in state.event_log().accepted() {
                    drop(log_retry.restore_accepted(acc.id(), acc.payload().clone()).ok()?);
                }
                drop(
                    log_retry
                        .admit(
                            Proposal::new(
                                ev(3)?,
                                Fact::RetryEvidenceRecorded {
                                    job: j1,
                                    evidence: RetrySafetyEvidence::typed_semantics(
                                        RetryWitnessId::try_from_u64(1)?,
                                    ),
                                    causes: vec![created.id()],
                                },
                            ),
                            |_, _| Ok::<(), ()>(()),
                        )
                        .ok()?,
                );
                assert_eq!(
                    ExecutionState::replay(log_retry.accepted()),
                    Err(KernelError::InvalidPhaseTransition { job: j1, phase: JobPhase::Created })
                );

                let mut log_late = EventLog::new();
                for acc in state.event_log().accepted() {
                    drop(log_late.restore_accepted(acc.id(), acc.payload().clone()).ok()?);
                }
                drop(
                    log_late
                        .admit(
                            Proposal::new(
                                ev(3)?,
                                Fact::LateNotificationRecorded {
                                    job: j1,
                                    detail: String::from("early"),
                                    causes: vec![created.id()],
                                },
                            ),
                            |_, _| Ok::<(), ()>(()),
                        )
                        .ok()?,
                );
                assert_eq!(
                    ExecutionState::replay(log_late.accepted()),
                    Err(KernelError::LateNotificationRequiresTerminalPredecessor {
                        job: j1,
                        phase: JobPhase::Created,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_forged_composite_entry_rejection_with_mismatched_tokens() {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let cap = CapabilityId::const_new::<1>();
                let inner_tr = Transition::try_atomic(
                    TransitionId::const_new::<10>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    cap,
                )
                .ok()?;
                let inner_net = PetriNet::try_new(vec![p1, p2], vec![inner_tr]).ok()?;
                let inner_wf = WorkflowNet::try_new(inner_net, p1, p2, Vec::new()).ok()?;
                let tr_comp = Transition::try_composite(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    inner_wf,
                )
                .ok()?;
                let net_comp = PetriNet::try_new(vec![p1, p2], vec![tr_comp]).ok()?;
                let wf_comp = WorkflowNet::try_new(net_comp, p1, p2, Vec::new()).ok()?;

                let ev = |n| EventId::try_new(1, n).ok();
                let mut comp_state = ExecutionState::new();
                let start_ev = comp_state
                    .apply(Proposal::new(
                        ev(1)?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf_comp,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?;
                let mut log_comp = EventLog::new();
                drop(log_comp.restore_accepted(start_ev.id(), start_ev.payload().clone()).ok()?);
                let bad_rej_ev = ev(2)?;
                drop(
                    log_comp
                        .admit(
                            Proposal::new(
                                bad_rej_ev,
                                Fact::CompositeEntryRejected {
                                    parent_scope: ROOT_SCOPE_ID,
                                    parent_revision: INITIAL_REVISION_ID,
                                    transition: TransitionId::const_new::<2>(),
                                    consumed_tokens: vec![KernelToken::new(
                                        ev(99)?,
                                        ContextId::const_new::<9>(),
                                        GuardTag::const_new::<1>(),
                                    )],
                                    reason: CompositeEntryRejectionReason::InvalidRecord,
                                    causes: vec![start_ev.id()],
                                },
                            ),
                            |_, _| Ok::<(), ()>(()),
                        )
                        .ok()?,
                );
                assert_eq!(
                    ExecutionState::replay(log_comp.accepted()),
                    Err(KernelError::ReplayLogMismatch(bad_rej_ev))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn replays_same_place_two_port_transition_skipping_used_token_index() {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let cap = CapabilityId::const_new::<1>();
                let tr_fork = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p2],
                    cap,
                )
                .ok()?;
                let tr_join = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None), InputPort::dependency(p2, None)],
                    vec![p3],
                    cap,
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2, p3], vec![tr_fork, tr_join]).ok()?;
                let wf = WorkflowNet::try_new(net, p1, p3, Vec::new()).ok()?;

                let mut state = ExecutionState::new();
                let ev = |n| EventId::try_new(1, n).ok();
                let ctx = ContextId::const_new::<1>();
                let g1 = GuardTag::const_new::<1>();
                drop(
                    state
                        .apply(Proposal::new(
                            ev(1)?,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ))
                        .ok()?,
                );
                let j1 = JobId::const_new::<1>();
                drop(
                    state
                        .apply(Proposal::new(
                            ev(2)?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ))
                        .ok()?,
                );
                drop(
                    state
                        .apply(Proposal::new(
                            ev(3)?,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .ok()?,
                );
                drop(state.apply(Proposal::new(ev(4)?, Command::MarkRunning { job: j1 })).ok()?);
                drop(
                    state
                        .apply(Proposal::new(
                            ev(5)?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g1,
                                output_context_id: ctx,
                                proposed_expansion: None,
                            },
                        ))
                        .ok()?,
                );
                drop(
                    state
                        .apply(Proposal::new(
                            ev(6)?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: JobId::const_new::<2>(),
                                transition: TransitionId::const_new::<2>(),
                                selected_indices: vec![0, 1],
                            },
                        ))
                        .ok()?,
                );
                assert_eq!(ExecutionState::replay(state.event_log().accepted()), Ok(state));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod derive_effective_input {
        use symbiote_context::{Context, ContextStore};

        use super::*;

        #[test]
        fn validates_missing_ancestors_and_matches_unchecked_replay_on_swapped_and_partial_stores()
        {
            let checked = (|| -> Option<()> {
                let c1 = ContextId::const_new::<1>();
                let c2 = ContextId::const_new::<2>();

                // 1. Overlapping diamond with empty seed omitted from partial store:
                //    checked state and unchecked replay must both reject MissingContext(c1)
                //    before falling back to provenance.
                let empty_seed_store = ContextStore::from_entries([
                    (c1, Context::empty()),
                    (c2, Context::try_new(vec!["same"]).ok()?),
                ])
                .ok()?;
                let partial_store =
                    ContextStore::from_entries([(c2, Context::try_new(vec!["same"]).ok()?)])
                        .ok()?;
                let checked_state =
                    common_support::build_two_branch_join_state(&empty_seed_store, c1, c2)?;
                let unchecked_state =
                    ExecutionState::replay(checked_state.event_log().accepted()).ok()?;

                let checked_missing =
                    checked_state.derive_effective_input(JobId::const_new::<4>(), &partial_store);
                let unchecked_missing =
                    unchecked_state.derive_effective_input(JobId::const_new::<4>(), &partial_store);
                assert_eq!(checked_missing, Err(KernelError::MissingContext(c1)));
                assert_eq!(checked_missing, unchecked_missing);

                // 2. Swapped sibling value in replacement store produces identical effective
                //    input for both checked and unchecked states.
                let orig_store = ContextStore::from_entries([
                    (c1, Context::try_new(vec!["r"]).ok()?),
                    (c2, Context::try_new(vec!["r", "x"]).ok()?),
                ])
                .ok()?;
                let swapped_store = ContextStore::from_entries([
                    (c1, Context::try_new(vec!["r"]).ok()?),
                    (c2, Context::try_new(vec!["r", "x", "y"]).ok()?),
                ])
                .ok()?;
                let checked_swapped =
                    common_support::build_two_branch_join_state(&orig_store, c1, c2)?;
                let unchecked_swapped =
                    ExecutionState::replay(checked_swapped.event_log().accepted()).ok()?;
                assert_eq!(
                    checked_swapped.derive_effective_input(JobId::const_new::<4>(), &swapped_store),
                    unchecked_swapped
                        .derive_effective_input(JobId::const_new::<4>(), &swapped_store)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn fork_join_child_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let [p1, p2, p3, p4] = [
                PlaceId::const_new::<1>(),
                PlaceId::const_new::<2>(),
                PlaceId::const_new::<3>(),
                PlaceId::const_new::<4>(),
            ];
            let cap = CapabilityId::const_new::<1>();
            let dep = |p| InputPort::dependency(p, None);
            let net = PetriNet::try_new(
                vec![p1, p2, p3, p4],
                vec![
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![dep(p1)],
                        vec![p2, p3],
                        cap,
                    )
                    .ok()?,
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![dep(p2), dep(p3)],
                        vec![p4],
                        cap,
                    )
                    .ok()?,
                ],
            )
            .ok()?;
            WorkflowNet::try_new(net, p1, p4, Vec::new()).ok()
        }

        fn two_branch_composite_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let [p1, p2, p3, p4, p5, p6] = [
                PlaceId::const_new::<1>(),
                PlaceId::const_new::<2>(),
                PlaceId::const_new::<3>(),
                PlaceId::const_new::<4>(),
                PlaceId::const_new::<5>(),
                PlaceId::const_new::<6>(),
            ];
            let cap = CapabilityId::const_new::<1>();
            let dep = |p| InputPort::dependency(p, None);
            let tr = |id, ins, outs| Transition::try_atomic(id, ins, outs, cap).ok();
            let child = fork_join_child_wf()?;
            let net = PetriNet::try_new(
                vec![p1, p2, p3, p4, p5, p6],
                vec![
                    tr(TransitionId::const_new::<1>(), vec![dep(p1)], vec![p2, p3])?,
                    tr(TransitionId::const_new::<2>(), vec![dep(p2)], vec![p4])?,
                    tr(TransitionId::const_new::<3>(), vec![dep(p3)], vec![p5])?,
                    Transition::try_composite(
                        TransitionId::const_new::<4>(),
                        vec![dep(p4), dep(p5)],
                        vec![p6],
                        child,
                    )
                    .ok()?,
                ],
            )
            .ok()?;
            WorkflowNet::try_new(net, p1, p6, Vec::new()).ok()
        }

        #[test]
        fn unchecked_passthrough_mismatch_falls_back_to_context_join() {
            use symbiote_context::{Context, ContextStore};
            use symbiote_kernel::ScopeInstanceId;

            let checked = (|| -> Option<()> {
                let g1 = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let c_root = store.intern(Context::try_new(vec![1]).ok()?).ok()?;
                let c_l = store.intern(Context::try_new(vec![1, 2]).ok()?).ok()?;
                let c_r = store.intern(Context::try_new(vec![1, 3]).ok()?).ok()?;
                let c_exact = store.intern(Context::try_new(vec![1, 2, 3]).ok()?).ok()?;
                let c_long = store.intern(Context::try_new(vec![1, 2, 3, 99]).ok()?).ok()?;
                let wf = two_branch_composite_wf()?;

                for (entry_ctx, expected) in [(c_exact, vec![1, 2, 3]), (c_long, vec![1, 2, 3, 99])]
                {
                    let mut st = ExecutionState::new();
                    let mut seq = 1u64;
                    let _ = apply_seq(
                        &mut st,
                        &mut seq,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf.clone(),
                            initial_context_id: c_root,
                            entry_outcome: g1,
                            run_salt: None,
                        },
                    )?;
                    for (job, tr, out) in [
                        (JobId::const_new::<1>(), TransitionId::const_new::<1>(), c_root),
                        (JobId::const_new::<2>(), TransitionId::const_new::<2>(), c_l),
                        (JobId::const_new::<3>(), TransitionId::const_new::<3>(), c_r),
                    ] {
                        for cmd in [
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: tr,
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
                                outcome: g1,
                                output_context_id: out,
                                proposed_expansion: None,
                            },
                        ] {
                            let _ = apply_seq(&mut st, &mut seq, cmd)?;
                        }
                    }
                    let child_scope = ScopeInstanceId::const_new::<2>();
                    let [j_fork, j_join] = [JobId::const_new::<4>(), JobId::const_new::<5>()];
                    for cmd in [
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope,
                            transition: TransitionId::const_new::<4>(),
                            selected_indices: vec![0, 0],
                            entry_context_id: entry_ctx,
                        },
                        Command::CreateJob {
                            scope: child_scope,
                            job: j_fork,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob {
                            job: j_fork,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                        Command::MarkRunning { job: j_fork },
                        Command::ReportSuccess {
                            job: j_fork,
                            outcome: g1,
                            output_context_id: entry_ctx,
                            proposed_expansion: None,
                        },
                        Command::CreateJob {
                            scope: child_scope,
                            job: j_join,
                            transition: TransitionId::const_new::<2>(),
                            selected_indices: vec![0, 0],
                        },
                    ] {
                        let _ = apply_seq(&mut st, &mut seq, cmd)?;
                    }
                    assert_eq!(
                        st.derive_effective_input(j_join, &store).map(|e| e.context().clone()),
                        Ok(Context::try_new(expected).ok()?)
                    );
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn two_branch_join_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let [p1, p2, p3, p4, p5, p6] = [
                PlaceId::const_new::<1>(),
                PlaceId::const_new::<2>(),
                PlaceId::const_new::<3>(),
                PlaceId::const_new::<4>(),
                PlaceId::const_new::<5>(),
                PlaceId::const_new::<6>(),
            ];
            let cap = CapabilityId::const_new::<1>();
            let dep = |p| InputPort::dependency(p, None);
            let tr = |id, ins, outs| Transition::try_atomic(id, ins, outs, cap).ok();
            let net = PetriNet::try_new(
                vec![p1, p2, p3, p4, p5, p6],
                vec![
                    tr(TransitionId::const_new::<1>(), vec![dep(p1)], vec![p2, p3])?,
                    tr(TransitionId::const_new::<2>(), vec![dep(p2)], vec![p4])?,
                    tr(TransitionId::const_new::<3>(), vec![dep(p3)], vec![p5])?,
                    tr(TransitionId::const_new::<4>(), vec![dep(p4), dep(p5)], vec![p6])?,
                ],
            )
            .ok()?;
            WorkflowNet::try_new(net, p1, p6, Vec::new()).ok()
        }

        #[test]
        fn unchecked_fan_in_overflows_context_item_limit() {
            use symbiote_context::{Context, ContextError, ContextStore, MAX_CONTEXT_ITEMS};
            use symbiote_kernel::KernelError;

            let checked = (|| -> Option<()> {
                let g1 = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let c_root = store.intern(Context::try_new(vec![0u32]).ok()?).ok()?;
                let c_many_l = store.intern(Context::try_new((0u32..200).collect()).ok()?).ok()?;
                let mut right_items = vec![0u32];
                let right_end = 200u32 + u32::try_from(MAX_CONTEXT_ITEMS).ok()? - 100;
                right_items.extend(200u32..right_end);
                let c_many_r = store.intern(Context::try_new(right_items).ok()?).ok()?;
                let c_non_mono = store.intern(Context::try_new(vec![99u32, 7]).ok()?).ok()?;
                let c_ok_r = store.intern(Context::try_new(vec![0u32, 8]).ok()?).ok()?;

                let run_unchecked_join =
                    |out_l: ContextId, out_r: ContextId| -> Option<ExecutionState> {
                        let mut st = ExecutionState::new();
                        let mut seq = 1u64;
                        let _ = apply_seq(
                            &mut st,
                            &mut seq,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: two_branch_join_wf()?,
                                initial_context_id: c_root,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        )?;
                        for (job, tr, out) in [
                            (JobId::const_new::<1>(), TransitionId::const_new::<1>(), c_root),
                            (JobId::const_new::<2>(), TransitionId::const_new::<2>(), out_l),
                            (JobId::const_new::<3>(), TransitionId::const_new::<3>(), out_r),
                        ] {
                            for cmd in [
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job,
                                    transition: tr,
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
                                    outcome: g1,
                                    output_context_id: out,
                                    proposed_expansion: None,
                                },
                            ] {
                                let _ = apply_seq(&mut st, &mut seq, cmd)?;
                            }
                        }
                        let _ = apply_seq(
                            &mut st,
                            &mut seq,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: JobId::const_new::<4>(),
                                transition: TransitionId::const_new::<4>(),
                                selected_indices: vec![0, 0],
                            },
                        )?;
                        Some(st)
                    };

                let join_job = JobId::const_new::<4>();
                let st_ov = run_unchecked_join(c_many_l, c_many_r)?;
                assert_eq!(
                    st_ov.derive_effective_input(join_job, &store),
                    Err(KernelError::Context(ContextError::LimitExceeded))
                );
                // Non-monotonic branch in u32 falls back to Context::join; partial store fails closed.
                let st_fb = run_unchecked_join(c_non_mono, c_ok_r)?;
                assert_eq!(
                    st_fb.derive_effective_input(join_job, &store).map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![99u32, 7, 0, 8]).ok()?)
                );
                let partial_store = ContextStore::from_entries([
                    (c_non_mono, Context::try_new(vec![99u32, 7]).ok()?),
                    (c_ok_r, Context::try_new(vec![0u32, 8]).ok()?),
                ])
                .ok()?;
                assert_eq!(
                    st_fb.derive_effective_input(join_job, &partial_store),
                    Err(KernelError::MissingContext(c_root))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn u32_single_dep_missing_ancestor_fails_closed() {
            use symbiote_context::{Context, ContextStore};
            use symbiote_kernel::KernelError;

            let checked = (|| -> Option<()> {
                let g1 = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let c_root = store.intern(Context::try_new(vec![0u32]).ok()?).ok()?;
                let c_ok_r = store.intern(Context::try_new(vec![0u32, 8]).ok()?).ok()?;
                let partial_store =
                    ContextStore::from_entries([(c_ok_r, Context::try_new(vec![0u32, 8]).ok()?)])
                        .ok()?;

                let mut st_one = ExecutionState::new();
                let mut oseq = 1u64;
                let [j1, j2] = [JobId::const_new::<1>(), JobId::const_new::<2>()];
                for cmd in [
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: linear_steps_wf(2, CapabilityId::const_new::<1>())?,
                        initial_context_id: c_root,
                        entry_outcome: g1,
                        run_salt: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob {
                        job: j1,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                    Command::MarkRunning { job: j1 },
                    Command::ReportSuccess {
                        job: j1,
                        outcome: g1,
                        output_context_id: c_ok_r,
                        proposed_expansion: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: j2,
                        transition: TransitionId::const_new::<2>(),
                        selected_indices: vec![0],
                    },
                ] {
                    let _ = apply_seq(&mut st_one, &mut oseq, cmd)?;
                }
                assert_eq!(
                    st_one.derive_effective_input(j2, &partial_store),
                    Err(KernelError::MissingContext(c_root))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn u32_checked_join_overflow_fails_closed() {
            use symbiote_context::{Context, ContextError, ContextStore, MAX_CONTEXT_ITEMS};
            use symbiote_kernel::KernelError;

            let checked = (|| -> Option<()> {
                let g1 = GuardTag::const_new::<1>();
                let mut store = ContextStore::<u32>::new();
                let c_root = store.intern(Context::try_new(vec![0u32]).ok()?).ok()?;
                let c_many_l = store.intern(Context::try_new((0u32..200).collect()).ok()?).ok()?;
                let mut right_items = vec![0u32];
                let right_end = 200u32 + u32::try_from(MAX_CONTEXT_ITEMS).ok()? - 100;
                right_items.extend(200u32..right_end);
                let c_many_r = store.intern(Context::try_new(right_items).ok()?).ok()?;

                let mut st_chk = ExecutionState::new();
                let mut cseq = 1u64;
                let mut cstep = |cmd: Command| -> Option<()> {
                    let eid = EventId::try_new(3, cseq).ok()?;
                    cseq += 1;
                    drop(st_chk.apply_with_contexts(Proposal::new(eid, cmd), &store).ok()?);
                    Some(())
                };
                cstep(Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: two_branch_join_wf()?,
                    initial_context_id: c_root,
                    entry_outcome: g1,
                    run_salt: None,
                })?;
                for (job, tr, out) in [
                    (JobId::const_new::<1>(), TransitionId::const_new::<1>(), c_root),
                    (JobId::const_new::<2>(), TransitionId::const_new::<2>(), c_many_l),
                    (JobId::const_new::<3>(), TransitionId::const_new::<3>(), c_many_r),
                ] {
                    for cmd in [
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: tr,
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
                            outcome: g1,
                            output_context_id: out,
                            proposed_expansion: None,
                        },
                    ] {
                        cstep(cmd)?;
                    }
                }
                let join_job = JobId::const_new::<4>();
                cstep(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: join_job,
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0, 0],
                })?;
                assert_eq!(
                    st_chk.derive_effective_input(join_job, &store),
                    Err(KernelError::Context(ContextError::LimitExceeded))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn multi_producer_checked_join_deduplicates_across_producers() {
            use symbiote_context::{Context, ContextStore};

            let checked = (|| -> Option<()> {
                let g1 = GuardTag::const_new::<1>();
                let mut store = ContextStore::<usize>::new();
                let c_root = store.intern(Context::try_new(vec![0]).ok()?).ok()?;
                let c_b1 = store.intern(Context::try_new(vec![0, 10]).ok()?).ok()?;
                let c_b2 = store.intern(Context::try_new(vec![0, 20]).ok()?).ok()?;
                let mut st_mp = ExecutionState::new();
                let mut s1 = 1u64;
                let mut s2 = 1u64;
                let apply_p = |st: &mut ExecutionState,
                               prod: u16,
                               seq: &mut u64,
                               cmd: Command|
                 -> Option<()> {
                    let eid = EventId::try_new(prod, *seq).ok()?;
                    *seq += 1;
                    drop(st.apply_with_contexts(Proposal::new(eid, cmd), &store).ok()?);
                    Some(())
                };
                apply_p(
                    &mut st_mp,
                    1,
                    &mut s1,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: two_branch_join_wf()?,
                        initial_context_id: c_root,
                        entry_outcome: g1,
                        run_salt: None,
                    },
                )?;
                for (prod, job, tr, out) in [
                    (1u16, JobId::const_new::<1>(), TransitionId::const_new::<1>(), c_root),
                    (1, JobId::const_new::<2>(), TransitionId::const_new::<2>(), c_b1),
                    (2, JobId::const_new::<3>(), TransitionId::const_new::<3>(), c_b2),
                ] {
                    let cur_seq = if prod == 1 { &mut s1 } else { &mut s2 };
                    for cmd in [
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: tr,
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
                            outcome: g1,
                            output_context_id: out,
                            proposed_expansion: None,
                        },
                    ] {
                        apply_p(&mut st_mp, prod, cur_seq, cmd)?;
                    }
                }
                let join_job = JobId::const_new::<4>();
                apply_p(
                    &mut st_mp,
                    1,
                    &mut s1,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: join_job,
                        transition: TransitionId::const_new::<4>(),
                        selected_indices: vec![0, 0],
                    },
                )?;
                assert_eq!(
                    st_mp.derive_effective_input(join_job, &store).map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![0, 10, 20]).ok()?)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn build_same_seq_join_state(
            wf: WorkflowNet<CapabilityId, GuardTag>,
            c_root: ContextId,
            c_b1: ContextId,
            c_b2: ContextId,
            store_base: &ContextStore<u32>,
            store_left: &ContextStore<u32>,
            store_right: &ContextStore<u32>,
        ) -> Option<ExecutionState> {
            let g1 = GuardTag::const_new::<1>();
            let mut st = ExecutionState::new();
            let apply_ev = |st: &mut ExecutionState,
                            prod: u16,
                            seq: u64,
                            cmd: Command,
                            store: &ContextStore<u32>|
             -> Option<()> {
                let eid = EventId::try_new(prod, seq).ok()?;
                drop(st.apply_with_contexts(Proposal::new(eid, cmd), store).ok()?);
                Some(())
            };
            apply_ev(
                &mut st,
                1,
                1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: c_root,
                    entry_outcome: g1,
                    run_salt: None,
                },
                store_base,
            )?;
            for (prod, base_seq, job, tr, out, st_ctx) in [
                (
                    1u16,
                    2u64,
                    JobId::const_new::<1>(),
                    TransitionId::const_new::<1>(),
                    c_root,
                    store_base,
                ),
                (2, 7, JobId::const_new::<2>(), TransitionId::const_new::<2>(), c_b1, store_left),
                (3, 7, JobId::const_new::<3>(), TransitionId::const_new::<3>(), c_b2, store_right),
            ] {
                for (off, cmd) in [
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: tr,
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
                        outcome: g1,
                        output_context_id: out,
                        proposed_expansion: None,
                    },
                ]
                .into_iter()
                .enumerate()
                {
                    apply_ev(&mut st, prod, base_seq + u64::try_from(off).ok()?, cmd, st_ctx)?;
                }
            }
            apply_ev(
                &mut st,
                1,
                20,
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<4>(),
                    transition: TransitionId::const_new::<4>(),
                    selected_indices: vec![0, 0],
                },
                store_left,
            )?;
            Some(st)
        }

        #[test]
        fn same_seq_producers_and_mixed_foreign_witness_orders_preserve_exact_items() {
            let checked = (|| -> Option<()> {
                let mut base_store = ContextStore::<u32>::new();
                let c_root = base_store.intern(Context::try_new(vec![0u32]).ok()?).ok()?;
                let mut store_a = base_store.clone();
                let c_b1 = store_a.intern(Context::try_new(vec![0, 10]).ok()?).ok()?;
                let c_b2 = store_a.intern(Context::try_new(vec![0, 20]).ok()?).ok()?;
                let mut store_b = base_store.clone();
                let c_b1_b = store_b.intern(Context::try_new(vec![0, 10, 101]).ok()?).ok()?;
                let c_b2_b = store_b.intern(Context::try_new(vec![0, 20, 202]).ok()?).ok()?;
                assert_eq!(c_b1, c_b1_b);
                assert_eq!(c_b2, c_b2_b);
                let join_job = JobId::const_new::<4>();

                // 1. Two distinct producers (2, 10) and (3, 10) sharing exact sequence number 10.
                let st_same = build_same_seq_join_state(
                    two_branch_join_wf()?,
                    c_root,
                    c_b1,
                    c_b2,
                    &base_store,
                    &store_a,
                    &store_a,
                )?;
                assert_eq!(
                    st_same.derive_effective_input(join_job, &store_a).map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![0u32, 10, 20]).ok()?)
                );

                // 2. Mixed valid/foreign store witnesses in BOTH orders:
                //    fork runs on base_store so branch 1 caches store_a's witness and
                //    branch 2 caches sibling-fork store_b's witness; try_join sees [Some(A), Some(B)].
                let st_mixed = build_same_seq_join_state(
                    two_branch_join_wf()?,
                    c_root,
                    c_b1,
                    c_b2,
                    &base_store,
                    &store_a,
                    &store_b,
                )?;
                assert_eq!(
                    st_mixed
                        .derive_effective_input(join_job, &store_a)
                        .map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![0u32, 10, 20]).ok()?)
                );
                assert_eq!(
                    st_mixed
                        .derive_effective_input(join_job, &store_b)
                        .map(|e| e.context().clone()),
                    Ok(Context::try_new(vec![0u32, 10, 101, 20, 202]).ok()?)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod default {
        use super::*;

        #[test]
        fn default_execution_state_is_unstarted_and_empty() {
            let state = ExecutionState::default();
            let view = state.view();
            assert_eq!(view.session_id(), None);
            assert_eq!(view.admission_count(), 0);
            assert_eq!(view.created_jobs(), Vec::new());
            assert_eq!(view.ready_atomic_transitions(), Vec::new());
            assert_eq!(view.ready_composite_entries(), Vec::new());
            assert_eq!(view.ready_composite_exits(), Vec::new());
            assert_eq!(view.pending_expansions(), Vec::new());
            assert_eq!(view.unmatched_guarded_tokens(), Vec::new());
            assert_eq!(view.scope_rollup(), Vec::new());
            assert!(!view.is_root_exited());
            assert!(view.is_all_scopes_drained());
            assert_eq!(view.root_exit_tokens(), Vec::new());
            assert_eq!(view.job(JobId::const_new::<1>()), None);
            assert_eq!(view.scope_revision(ROOT_SCOPE_ID), None);
            assert_eq!(view.highest_revision(), INITIAL_REVISION_ID);
            assert_eq!(view.scope_workflow(ROOT_SCOPE_ID), None);
            assert_eq!(view.scope_marking(ROOT_SCOPE_ID), None);
            assert_eq!(view.scope_output_state(ROOT_SCOPE_ID), None);
            assert_eq!(view.late_notifications(JobId::const_new::<1>()), &[]);
            assert_eq!(
                EventId::try_new(1, 1)
                    .ok()
                    .map(|eid| view.retry_evidence(JobId::const_new::<1>(), eid)),
                Some(None)
            );
            assert_eq!(view.event_log().len(), 0);
            assert_eq!(state.event_log().len(), 0);
        }
    }
}

pub(super) mod view {
    use super::*;

    pub(super) mod execution_view {
        use super::*;
        use symbiote_kernel::{RetrySafetyEvidence, RetryWitnessId, ScopeInstanceId};

        mod derive_composite_entry_input {
            use symbiote_context::{Context, ContextError, ContextStore};
            use symbiote_petri::FireError;

            use super::*;
            use symbiote_kernel::{CompositeEntryInput, KernelError, ReadyTransition};

            fn composite_join_workflow(
                control_only: bool,
            ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let child = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<9>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                let comp_inputs = if control_only {
                    vec![InputPort::control(p2, None), InputPort::control(p3, None)]
                } else {
                    vec![InputPort::dependency(p2, None), InputPort::control(p3, None)]
                };
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t2 = Transition::try_composite(
                    TransitionId::const_new::<2>(),
                    comp_inputs,
                    vec![p4],
                    child,
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t1, t2]).ok()?;
                WorkflowNet::try_new(net, p1, p4, Vec::new()).ok()
            }

            fn advance_to_ready_composite(
                wf: WorkflowNet<CapabilityId, GuardTag>,
                ctx: ContextId,
                entry_outcome: GuardTag,
                job_outcome: GuardTag,
            ) -> Option<ExecutionState> {
                let mut state = ExecutionState::new();
                let job = JobId::const_new::<1>();
                let cmds = [
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome,
                        run_salt: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: TransitionId::const_new::<1>(),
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
                        outcome: job_outcome,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    },
                ];
                for (idx, cmd) in cmds.into_iter().enumerate() {
                    let eid = EventId::try_new(1, (idx as u64) + 1).ok()?;
                    drop(state.apply(Proposal::new(eid, cmd)).ok()?);
                }
                Some(state)
            }

            #[test]
            fn joins_dependency_ports_and_returns_typed_errors_for_invalid_inputs() {
                let g1 = GuardTag::const_new::<1>();
                let g2 = GuardTag::const_new::<2>();
                let mut store = ContextStore::<u32>::new();
                let ctx1_opt =
                    Context::try_new(vec![10, 20]).ok().and_then(|c| store.intern(c).ok());
                let checked = ctx1_opt
                    .zip(composite_join_workflow(false))
                    .and_then(|(ctx1, wf)| {
                        let mut unadvanced = ExecutionState::new();
                        let e1 = EventId::try_new(1, 1).ok()?;
                        drop(
                            unadvanced
                                .apply(Proposal::new(
                                    e1,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf.clone(),
                                        initial_context_id: ctx1,
                                        entry_outcome: g1,
                                        run_salt: None,
                                    },
                                ))
                                .ok()?,
                        );
                        let advanced = advance_to_ready_composite(wf, ctx1, g1, g2)?;
                        Some((ctx1, unadvanced, advanced))
                    })
                    .map(|(ctx1, unadvanced, state)| {
                        let atomic_ready = unadvanced.view().ready_atomic_transitions()[0].clone();
                        assert_eq!(
                            unadvanced.view().derive_composite_entry_input(&atomic_ready, &store),
                            Err(KernelError::ExpectedCompositeTransition(
                                TransitionId::const_new::<1>()
                            ))
                        );

                        let ready = state.view().ready_composite_entries()[0].clone();
                        assert_eq!(
                            state.view().derive_composite_entry_input(&ready, &store),
                            Context::try_new(vec![10, 20])
                                .map(|context| CompositeEntryInput { context, outcome: g2 })
                                .map_err(KernelError::Context)
                        );
                        let bad_index =
                            ReadyTransition { selected_indices: vec![9, 0], ..ready.clone() };
                        assert_eq!(
                            state.view().derive_composite_entry_input(&bad_index, &store),
                            Err(KernelError::Petri(FireError::TokenIndexOutOfBounds {
                                place: PlaceId::const_new::<2>(),
                                index: 9,
                                available: 1,
                            }))
                        );
                        let bad_scope = ReadyTransition {
                            scope: ScopeInstanceId::const_new::<99>(),
                            ..ready.clone()
                        };
                        assert_eq!(
                            state.view().derive_composite_entry_input(&bad_scope, &store),
                            Err(KernelError::UnknownScope(ScopeInstanceId::const_new::<99>()))
                        );
                        assert_eq!(
                            state
                                .view()
                                .derive_composite_entry_input(&ready, &ContextStore::<u32>::new()),
                            Err(KernelError::MissingContext(ctx1))
                        );
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn handles_control_only_composite_entry_input() {
                let g1 = GuardTag::const_new::<1>();
                let g2 = GuardTag::const_new::<2>();
                let ctx1 = ContextId::const_new::<1>();
                let checked = composite_join_workflow(true)
                    .and_then(|wf| advance_to_ready_composite(wf, ctx1, g1, g2))
                    .map(|ctrl_state| {
                        let ctrl_ready = ctrl_state.view().ready_composite_entries()[0].clone();
                        assert_eq!(
                            ctrl_state.view().derive_composite_entry_input(
                                &ctrl_ready,
                                &ContextStore::<u32>::new()
                            ),
                            Ok(CompositeEntryInput { context: Context::empty(), outcome: g2 })
                        );
                    });
                assert_eq!(checked, Some(()));
            }

            fn build_n_branch_composite_fan_in_workflow(
                branches: usize,
            ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p_entry = PlaceId::const_new::<1>();
                let p_exit = PlaceId::const_new::<200>();
                let mut places = vec![p_entry, p_exit];
                let mut fork_outs = Vec::with_capacity(branches);
                let mut join_ins = Vec::with_capacity(branches);
                let mut transitions = Vec::new();
                for i in 0..branches {
                    let p_in = PlaceId::try_from_u16(u16::try_from(10 + i).ok()?)?;
                    let p_out = PlaceId::try_from_u16(u16::try_from(100 + i).ok()?)?;
                    places.push(p_in);
                    places.push(p_out);
                    fork_outs.push(p_in);
                    join_ins.push(InputPort::dependency(p_out, None));
                    transitions.push(
                        Transition::try_atomic(
                            TransitionId::try_from_u16(u16::try_from(10 + i).ok()?)?,
                            vec![InputPort::dependency(p_in, None)],
                            vec![p_out],
                            CapabilityId::try_from_u16(u16::try_from(10 + i).ok()?)?,
                        )
                        .ok()?,
                    );
                }
                transitions.push(
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p_entry, None)],
                        fork_outs,
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?,
                );
                let child_p1 = PlaceId::const_new::<1>();
                let child_p2 = PlaceId::const_new::<2>();
                let child_wf = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![child_p1, child_p2],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(child_p1, None)],
                                vec![child_p2],
                                CapabilityId::const_new::<200>(),
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    child_p1,
                    child_p2,
                    Vec::new(),
                )
                .ok()?;
                transitions.push(
                    Transition::try_composite(
                        TransitionId::const_new::<200>(),
                        join_ins,
                        vec![p_exit],
                        child_wf,
                    )
                    .ok()?,
                );
                WorkflowNet::try_new(
                    PetriNet::try_new(places, transitions).ok()?,
                    p_entry,
                    p_exit,
                    Vec::new(),
                )
                .ok()
            }

            #[derive(Debug)]
            struct CloneCountedPayload {
                bytes: usize,
                clones: std::sync::Arc<core::sync::atomic::AtomicUsize>,
            }

            impl Clone for CloneCountedPayload {
                fn clone(&self) -> Self {
                    let _ = self.clones.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    Self { bytes: self.bytes, clones: std::sync::Arc::clone(&self.clones) }
                }
            }

            impl PartialEq for CloneCountedPayload {
                fn eq(&self, other: &Self) -> bool {
                    self.bytes == other.bytes
                }
            }

            impl Eq for CloneCountedPayload {}

            impl core::hash::Hash for CloneCountedPayload {
                fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                    self.bytes.hash(state);
                }
            }

            impl symbiote_context::ContextItemBytes for CloneCountedPayload {
                fn context_item_bytes(&self) -> usize {
                    self.bytes
                }

                fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                    self.bytes.feed_canonical_bytes(sink);
                }
            }

            fn complete_n_branch_composite_fan_in_jobs(
                branches: usize,
                seed_id: ContextId,
                branch_output_id: ContextId,
                store: &ContextStore<CloneCountedPayload>,
            ) -> Option<(ExecutionState, u64)> {
                let tag = GuardTag::const_new::<1>();
                let wf = build_n_branch_composite_fan_in_workflow(branches)?;
                let mut state = ExecutionState::new();
                let mut seq = 1u64;
                let mut apply = |st: &mut ExecutionState, cmd: Command| -> Option<()> {
                    let eid = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    drop(st.apply_with_contexts(Proposal::new(eid, cmd), store).ok()?);
                    Some(())
                };
                for cmd in [
                    Command::StartSession {
                        session: SessionId::const_new::<64>(),
                        workflow: wf,
                        initial_context_id: seed_id,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                    Command::SubmitJob {
                        job: JobId::const_new::<1>(),
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                    Command::MarkRunning { job: JobId::const_new::<1>() },
                    Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: seed_id,
                        proposed_expansion: None,
                    },
                ] {
                    apply(&mut state, cmd)?;
                }
                for i in 0..branches {
                    let job = JobId::try_from_u64(u64::try_from(10 + i).ok()?)?;
                    let tr = TransitionId::try_from_u16(u16::try_from(10 + i).ok()?)?;
                    for cmd in [
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: tr,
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
                            output_context_id: branch_output_id,
                            proposed_expansion: None,
                        },
                    ] {
                        apply(&mut state, cmd)?;
                    }
                }
                Some((state, seq))
            }

            #[test]
            fn oversized_sixty_four_branch_fan_in_fails_byte_cap_with_zero_item_clones() {
                use core::sync::atomic::{AtomicUsize, Ordering};
                use std::sync::Arc;

                use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

                let checked = (|| -> Option<()> {
                    const BRANCHES: usize = 64;
                    let clones = Arc::new(AtomicUsize::new(0));
                    let mut store = ContextStore::<CloneCountedPayload>::new();
                    let seed_id = store.intern(Context::empty()).ok()?;
                    let big_id = store
                        .intern(
                            Context::try_new(vec![CloneCountedPayload {
                                bytes: MAX_CONTEXT_TOTAL_BYTES,
                                clones: Arc::clone(&clones),
                            }])
                            .ok()?,
                        )
                        .ok()?;
                    let (mut state, seq) =
                        complete_n_branch_composite_fan_in_jobs(BRANCHES, seed_id, big_id, &store)?;

                    // Reset clone counter before 64-branch x 2 MiB = 128 MiB fan-in derivation & rejection.
                    clones.store(0, Ordering::Relaxed);
                    let ready = state.view().ready_composite_entries().into_iter().next()?;
                    assert_eq!(
                        state.view().derive_composite_entry_input(&ready, &store),
                        Err(KernelError::Context(ContextError::ByteLimitExceeded))
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);

                    // Unchecked replayed state also enforces borrowed byte cap with 0 clones.
                    let unchecked = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    assert_eq!(
                        unchecked.view().derive_composite_entry_input(&ready, &store),
                        Err(KernelError::Context(ContextError::ByteLimitExceeded))
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);

                    // RejectCompositeEntry { RecordTooLarge } validates & replays with 0 clones!
                    let reject_eid = EventId::try_new(1, seq).ok()?;
                    drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                reject_eid,
                                Command::RejectCompositeEntry {
                                    parent_scope: ready.scope,
                                    transition: ready.transition,
                                    selected_indices: ready.selected_indices,
                                    reason: symbiote_kernel::CompositeEntryRejectionReason::RecordTooLarge,
                                },
                            ),
                            &store,
                        )
                        .ok()?,
                );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);
                    drop(
                        ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)
                            .ok()?,
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            fn two_branch_composite_join_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let [p1, p2, p3, p4, p5, p6] = [
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    PlaceId::const_new::<3>(),
                    PlaceId::const_new::<4>(),
                    PlaceId::const_new::<5>(),
                    PlaceId::const_new::<6>(),
                ];
                let cap = CapabilityId::const_new::<1>();
                let dep = |p| InputPort::dependency(p, None);
                let child = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2],
                        vec![
                            Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![dep(p1)],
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
                let net = PetriNet::try_new(
                    vec![p1, p2, p3, p4, p5, p6],
                    vec![
                        Transition::try_atomic(
                            TransitionId::const_new::<1>(),
                            vec![dep(p1)],
                            vec![p2, p3],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            TransitionId::const_new::<2>(),
                            vec![dep(p2)],
                            vec![p4],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            TransitionId::const_new::<3>(),
                            vec![dep(p3)],
                            vec![p5],
                            cap,
                        )
                        .ok()?,
                        Transition::try_composite(
                            TransitionId::const_new::<4>(),
                            vec![dep(p4), dep(p5)],
                            vec![p6],
                            child,
                        )
                        .ok()?,
                    ],
                )
                .ok()?;
                WorkflowNet::try_new(net, p1, p6, Vec::new()).ok()
            }

            fn run_branch_step_u32(
                st: &mut ExecutionState,
                prod: u16,
                base_seq: u64,
                job: JobId,
                tr: TransitionId,
                out: ContextId,
                store: &ContextStore<u32>,
            ) -> Option<()> {
                let g1 = GuardTag::const_new::<1>();
                for (off, cmd) in [
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job,
                        transition: tr,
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
                        outcome: g1,
                        output_context_id: out,
                        proposed_expansion: None,
                    },
                ]
                .into_iter()
                .enumerate()
                {
                    let eid = EventId::try_new(prod, base_seq + u64::try_from(off).ok()?).ok()?;
                    drop(st.apply_with_contexts(Proposal::new(eid, cmd), store).ok()?);
                }
                Some(())
            }

            #[test]
            fn same_seq_producers_and_mixed_foreign_witness_orders_preserve_composite_items() {
                let checked = (|| -> Option<()> {
                    let g1 = GuardTag::const_new::<1>();
                    let mut base_store = ContextStore::<u32>::new();
                    let c_root = base_store.intern(Context::try_new(vec![0u32]).ok()?).ok()?;
                    let mut store_a = base_store.clone();
                    let c_b1 = store_a.intern(Context::try_new(vec![0, 10]).ok()?).ok()?;
                    let c_b2 = store_a.intern(Context::try_new(vec![0, 20]).ok()?).ok()?;
                    let mut store_b = base_store.clone();
                    let c_b1_b = store_b.intern(Context::try_new(vec![0, 10, 101]).ok()?).ok()?;
                    let c_b2_b = store_b.intern(Context::try_new(vec![0, 20, 202]).ok()?).ok()?;
                    assert_eq!(c_b1, c_b1_b);
                    assert_eq!(c_b2, c_b2_b);

                    let mut state = ExecutionState::new();
                    let start_eid = EventId::try_new(1, 1).ok()?;
                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    start_eid,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: two_branch_composite_join_wf()?,
                                        initial_context_id: c_root,
                                        entry_outcome: g1,
                                        run_salt: None,
                                    },
                                ),
                                &base_store,
                            )
                            .ok()?,
                    );
                    run_branch_step_u32(
                        &mut state,
                        1,
                        2,
                        JobId::const_new::<1>(),
                        TransitionId::const_new::<1>(),
                        c_root,
                        &base_store,
                    )?;
                    run_branch_step_u32(
                        &mut state,
                        2,
                        7,
                        JobId::const_new::<2>(),
                        TransitionId::const_new::<2>(),
                        c_b1,
                        &store_a,
                    )?;
                    run_branch_step_u32(
                        &mut state,
                        3,
                        7,
                        JobId::const_new::<3>(),
                        TransitionId::const_new::<3>(),
                        c_b2,
                        &store_b,
                    )?;
                    let ready = state.view().ready_composite_entries().into_iter().next()?;
                    assert_eq!(
                        state.view().derive_composite_entry_input(&ready, &store_a),
                        Ok(CompositeEntryInput {
                            context: Context::try_new(vec![0u32, 10, 20]).ok()?,
                            outcome: g1
                        })
                    );
                    assert_eq!(
                        state.view().derive_composite_entry_input(&ready, &store_b),
                        Ok(CompositeEntryInput {
                            context: Context::try_new(vec![0u32, 10, 101, 20, 202]).ok()?,
                            outcome: g1
                        })
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod is_all_scopes_drained {
            use super::*;

            #[test]
            fn returns_false_while_any_scope_has_work_and_true_once_drained() {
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
                let events = EventId::try_new(1, 1)
                    .ok()
                    .zip(EventId::try_new(1, 2).ok())
                    .zip(EventId::try_new(1, 3).ok())
                    .zip(EventId::try_new(1, 4).ok())
                    .zip(EventId::try_new(1, 5).ok());
                let checked = wf.zip(events).map(|(wf, ((((e1, e2), e3), e4), e5))| {
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    assert!(state.view().is_all_scopes_drained());
                    assert!(
                        state
                            .apply(Proposal::new(
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ))
                            .is_ok()
                    );
                    assert!(!state.view().is_all_scopes_drained());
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
                    assert!(!state.view().is_all_scopes_drained());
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
                    assert!(state.apply(Proposal::new(e4, Command::MarkRunning { job })).is_ok());
                    assert!(
                        state
                            .apply(Proposal::new(
                                e5,
                                Command::ReportSuccess {
                                    job,
                                    outcome: GuardTag::const_new::<1>(),
                                    output_context_id: ContextId::const_new::<1>(),
                                    proposed_expansion: None,
                                },
                            ))
                            .is_ok()
                    );
                    assert!(state.view().is_root_exited());
                    assert!(state.view().is_all_scopes_drained());
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod retry_evidence {
            use super::*;

            #[test]
            fn returns_recorded_attestation_and_none_for_unknown_job_or_event() {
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
                let events = EventId::try_new(1, 1)
                    .ok()
                    .zip(EventId::try_new(1, 2).ok())
                    .zip(EventId::try_new(1, 3).ok())
                    .zip(EventId::try_new(1, 4).ok())
                    .zip(EventId::try_new(1, 5).ok());
                let checked = wf.zip(events).map(|(wf, ((((e1, e2), e3), e4), e5))| {
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<42>());
                    assert!(
                        state
                            .apply(Proposal::new(
                                e1,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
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
                    assert!(state.apply(Proposal::new(e4, Command::MarkInDoubt { job })).is_ok());
                    assert_eq!(state.view().retry_evidence(job, e5), None);
                    assert!(
                        state
                            .apply(Proposal::new(
                                e5,
                                Command::RecordRetryEvidence { job, evidence },
                            ))
                            .is_ok()
                    );
                    assert_eq!(state.view().retry_evidence(job, e5), Some(&evidence));
                    assert_eq!(state.view().retry_evidence(job, e4), None);
                    assert_eq!(state.view().retry_evidence(JobId::const_new::<9>(), e5), None);
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod retry_evidence_count {
            use super::*;
            use symbiote_kernel::{KernelError, MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

            #[test]
            fn tracks_bounded_per_job_retry_evidence_and_rejects_excess() {
                let checked = (|| -> Option<()> {
                    let (p1, p2, t1) = (
                        PlaceId::const_new::<1>(),
                        PlaceId::const_new::<2>(),
                        TransitionId::const_new::<1>(),
                    );
                    let tr = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    assert_eq!(state.view().retry_evidence_count(job), None);
                    for (seq, cmd) in [
                        (
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ),
                        (
                            2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ),
                        (
                            3,
                            Command::SubmitJob {
                                job,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ),
                        (4, Command::MarkInDoubt { job }),
                    ] {
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                    }
                    assert_eq!(
                        state.view().retry_evidence_count(job),
                        Some(RetryEvidenceCount::ZERO)
                    );
                    for i in 1..=u64::try_from(MAX_RETRY_EVIDENCE_PER_JOB).ok()? {
                        let ev =
                            RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(i)?);
                        drop(
                            state
                                .apply(Proposal::new(
                                    EventId::try_new(1, 4 + i).ok()?,
                                    Command::RecordRetryEvidence { job, evidence: ev },
                                ))
                                .ok()?,
                        );
                        assert_eq!(
                            state
                                .view()
                                .retry_evidence_count(job)
                                .map(RetryEvidenceCount::as_usize),
                            Some(usize::try_from(i).ok()?)
                        );
                    }
                    assert_eq!(
                        state.view().retry_evidence_count(job),
                        Some(RetryEvidenceCount::MAX)
                    );
                    let overflow_ev =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<999>());
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 100).ok()?,
                            Command::RecordRetryEvidence { job, evidence: overflow_ev },
                        )),
                        Err(Refusal::DomainRejected(KernelError::RetryEvidenceLimitExceeded {
                            job,
                            max: MAX_RETRY_EVIDENCE_PER_JOB,
                        }))
                    );
                    let mut replayed = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    replayed.restore_rejected(EventId::try_new(1, 100).ok()?).ok()?;
                    assert_eq!(replayed, state);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod session_late_notification_count {
            use super::*;
            use symbiote_kernel::{
                KernelError, MAX_LATE_NOTIFICATIONS_PER_JOB, MAX_LATE_NOTIFICATIONS_PER_SESSION,
                SessionLateNotificationCount,
            };

            fn setup_nine_retired_jobs() -> Option<(ExecutionState, Vec<JobId>, u64)> {
                let (p1, p2, t1) = (
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    TransitionId::const_new::<1>(),
                );
                let tr = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let mut state = ExecutionState::new();
                let mut seq = 1u64;
                let mut apply_next = |st: &mut ExecutionState, cmd: Command| -> Option<EventId> {
                    let id = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    Some(st.apply(Proposal::new(id, cmd)).ok()?.id())
                };
                assert_eq!(
                    state.view().session_late_notification_count(),
                    SessionLateNotificationCount::ZERO
                );
                let _ = apply_next(
                    &mut state,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                )?;
                let mut current = JobId::const_new::<1>();
                let _ = apply_next(
                    &mut state,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: current,
                        transition: t1,
                        selected_indices: vec![0],
                    },
                )?;
                let mut retired = Vec::new();
                for step in 1u64..=9 {
                    let _ = apply_next(
                        &mut state,
                        Command::SubmitJob {
                            job: current,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )?;
                    let _ = apply_next(&mut state, Command::MarkInDoubt { job: current })?;
                    let ev =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(step)?);
                    let ev_id = apply_next(
                        &mut state,
                        Command::RecordRetryEvidence { job: current, evidence: ev },
                    )?;
                    let replacement = JobId::try_from_u64(step + 1)?;
                    let _ = apply_next(
                        &mut state,
                        Command::RetryJob {
                            superseded: current,
                            replacement,
                            evidence_event: ev_id,
                        },
                    )?;
                    retired.push(current);
                    current = replacement;
                }
                Some((state, retired, seq))
            }

            #[test]
            fn bounds_total_late_notifications_across_multiple_retried_jobs() {
                let checked = (|| -> Option<()> {
                    let (mut state, retired, mut seq) = setup_nine_retired_jobs()?;
                    for &job in &retired[..8] {
                        for n in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                            let id = EventId::try_new(1, seq).ok()?;
                            seq += 1;
                            drop(
                                state
                                    .apply(Proposal::new(
                                        id,
                                        Command::RecordLateNotification {
                                            job,
                                            detail: format!("late-{n}"),
                                        },
                                    ))
                                    .ok()?,
                            );
                        }
                    }
                    assert_eq!(
                        state.view().session_late_notification_count(),
                        SessionLateNotificationCount::MAX
                    );
                    // When both job limit (retired[0]) and session limit are full, job limit takes precedence
                    // and leaves state unchanged when persistence fails or on domain rejection.
                    let before_job_full = state.clone();
                    let job_full_id = EventId::try_new(1, seq).ok()?;
                    seq += 1;
                    assert_eq!(
                        state.apply_with_persist(
                            Proposal::new(
                                job_full_id,
                                Command::RecordLateNotification {
                                    job: retired[0],
                                    detail: "both-full".to_owned(),
                                },
                            ),
                            |_| Err(()),
                        ),
                        Err(())
                    );
                    assert_eq!(state, before_job_full);
                    assert_eq!(
                        state.apply(Proposal::new(
                            job_full_id,
                            Command::RecordLateNotification {
                                job: retired[0],
                                detail: "both-full".to_owned(),
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::LateNotificationLimitExceeded {
                            job: retired[0],
                            max: MAX_LATE_NOTIFICATIONS_PER_JOB,
                        }))
                    );
                    assert_eq!(
                        state.view().late_notifications(retired[0]),
                        before_job_full.view().late_notifications(retired[0])
                    );
                    assert_eq!(
                        state.view().session_late_notification_count(),
                        SessionLateNotificationCount::MAX
                    );

                    let overflow_id = EventId::try_new(1, seq).ok()?;
                    assert_eq!(
                        state.apply(Proposal::new(
                            overflow_id,
                            Command::RecordLateNotification {
                                job: retired[8],
                                detail: "session-overflow".to_owned(),
                            },
                        )),
                        Err(Refusal::DomainRejected(
                            KernelError::SessionLateNotificationLimitExceeded {
                                max: MAX_LATE_NOTIFICATIONS_PER_SESSION,
                            }
                        ))
                    );
                    let mut replayed = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    replayed.restore_rejected(job_full_id).ok()?;
                    replayed.restore_rejected(overflow_id).ok()?;
                    assert_eq!(replayed, state);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod cancel_requested_event {
            use super::*;
            use symbiote_kernel::{JobPhase, KernelError};

            #[test]
            fn exposes_cancel_event_and_rejects_mismatched_cancel_token() {
                let checked = (|| -> Option<()> {
                    let (p1, p2, t1) = (
                        PlaceId::const_new::<1>(),
                        PlaceId::const_new::<2>(),
                        TransitionId::const_new::<1>(),
                    );
                    let tr = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    assert_eq!(state.view().cancel_requested_event(job), None);
                    for (seq, cmd) in [
                        (
                            1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ),
                        (
                            2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: t1,
                                selected_indices: vec![0],
                            },
                        ),
                        (
                            3,
                            Command::SubmitJob {
                                job,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ),
                        (4, Command::MarkRunning { job }),
                    ] {
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                    }
                    assert_eq!(state.view().cancel_requested_event(job), None);
                    let cancel_ev = EventId::try_new(1, 5).ok()?;
                    drop(
                        state
                            .apply(Proposal::new(cancel_ev, Command::RequestCancel { job }))
                            .ok()?,
                    );
                    assert_eq!(state.view().cancel_requested_event(job), Some(cancel_ev));

                    // Wrong token is refused with CancelRequestMismatch without transitioning phase.
                    let wrong_ev = EventId::try_new(1, 1).ok()?;
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 6).ok()?,
                            Command::AcknowledgeCancel { job, cancel_event: wrong_ev },
                        )),
                        Err(Refusal::DomainRejected(KernelError::CancelRequestMismatch {
                            job,
                            expected: cancel_ev,
                            supplied: wrong_ev,
                        }))
                    );
                    assert_eq!(
                        state.view().job(job).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::Running)
                    );

                    // Matching token transitions Running -> CancelObserved cleanly.
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 7).ok()?,
                                Command::AcknowledgeCancel { job, cancel_event: cancel_ev },
                            ))
                            .ok()?,
                    );
                    assert_eq!(
                        state.view().job(job).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::CancelObserved)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod scope_workflow {
            use super::*;

            #[test]
            fn returns_active_workflow_for_known_scopes_and_none_for_unknown() {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let child_wf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<2>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let parent_wf = child_wf
                    .as_ref()
                    .and_then(|c| {
                        Transition::try_composite(
                            t1,
                            vec![InputPort::dependency(p1, None)],
                            vec![p2],
                            c.clone(),
                        )
                        .ok()
                    })
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
                let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
                let checked =
                    child_wf.zip(parent_wf).zip(events).map(|((child_wf, parent_wf), (e1, e2))| {
                        let mut state = ExecutionState::new();
                        assert_eq!(state.view().scope_workflow(ROOT_SCOPE_ID), None);
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e1,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: parent_wf.clone(),
                                        initial_context_id: ContextId::const_new::<1>(),
                                        entry_outcome: GuardTag::const_new::<1>(),
                                        run_salt: None,
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(state.view().scope_workflow(ROOT_SCOPE_ID), Some(&parent_wf));
                        let child_scope = ScopeInstanceId::const_new::<2>();
                        assert_eq!(state.view().scope_workflow(child_scope), None);
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e2,
                                    Command::EnterComposite {
                                        parent_scope: ROOT_SCOPE_ID,
                                        child_scope,
                                        transition: t1,
                                        selected_indices: vec![0],
                                        entry_context_id: ContextId::const_new::<1>(),
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(state.view().scope_workflow(child_scope), Some(&child_wf));
                        assert_eq!(
                            state.view().scope_workflow(ScopeInstanceId::const_new::<99>()),
                            None
                        );
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod scope_continuations {
            use symbiote_petri::TransitionBody;

            use super::*;
            use symbiote_kernel::RevisionId;

            #[test]
            fn returns_isolated_continuations_in_revision_order_and_empty_for_unknown() {
                let empty = ExecutionState::new();
                assert_eq!(empty.view().scope_continuations(ROOT_SCOPE_ID), Vec::new());

                let first_cap = CapabilityId::const_new::<101>();
                let second_cap = CapabilityId::const_new::<102>();
                let checked = common_support::seed_sibling_continuation_state(
                    first_cap,
                    second_cap,
                    ContextId::const_new::<20>(),
                    GuardTag::const_new::<1>(),
                )
                .map(|(state, _)| {
                    let view = state.view();
                    let conts = view.scope_continuations(ROOT_SCOPE_ID);
                    assert_eq!(conts.len(), 1);
                    assert_eq!(conts[0].0, RevisionId::const_new::<3>());
                    let cont_caps: Vec<CapabilityId> = conts[0]
                        .1
                        .net()
                        .transitions()
                        .iter()
                        .filter_map(|tr| match tr.body() {
                            TransitionBody::Atomic(cap) => Some(*cap),
                            TransitionBody::Composite(_) => None,
                        })
                        .collect();
                    assert_eq!(cont_caps, vec![second_cap]);
                    assert_eq!(
                        view.scope_continuations(ScopeInstanceId::const_new::<99>()),
                        Vec::new()
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod scope_continuation_marking {
            use super::*;
            use symbiote_kernel::{KernelToken, RevisionId};

            #[test]
            fn returns_continuation_marking_for_active_revision_and_none_otherwise() {
                let empty = ExecutionState::new();
                assert_eq!(
                    empty.view().scope_continuation_marking(ROOT_SCOPE_ID, INITIAL_REVISION_ID),
                    None
                );

                let ctx_b = ContextId::const_new::<20>();
                let tag_b = GuardTag::const_new::<2>();
                let checked = common_support::seed_sibling_continuation_state(
                    CapabilityId::const_new::<101>(),
                    CapabilityId::const_new::<102>(),
                    ctx_b,
                    tag_b,
                )
                .map(|(state, second_res)| {
                    let view = state.view();
                    let cont_wf = view.scope_continuations(ROOT_SCOPE_ID)[0].1;
                    let expected_tok = KernelToken::new(second_res, ctx_b, tag_b);
                    assert_eq!(
                        view.scope_continuation_marking(ROOT_SCOPE_ID, INITIAL_REVISION_ID),
                        None
                    );
                    assert_eq!(
                        view.scope_continuation_marking(
                            ROOT_SCOPE_ID,
                            RevisionId::const_new::<2>()
                        ),
                        None
                    );
                    assert_eq!(
                        view.scope_continuation_marking(
                            ROOT_SCOPE_ID,
                            RevisionId::const_new::<3>()
                        )
                        .map(|m| m.tokens_at(cont_wf.entry())),
                        Some(&[expected_tok][..])
                    );
                    assert_eq!(
                        view.scope_continuation_marking(
                            ScopeInstanceId::const_new::<99>(),
                            RevisionId::const_new::<3>()
                        ),
                        None
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod pending_splice_admissibility {
            use super::*;
            use symbiote_kernel::{ScopeInstanceId, SpliceAdmissibility};

            fn linear_workflow(
                steps: usize,
                cap: CapabilityId,
            ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let mut places = Vec::with_capacity(steps + 1);
                for idx in 1..=(steps + 1) {
                    places.push(PlaceId::try_from_u16(u16::try_from(idx).ok()?)?);
                }
                let mut transitions = Vec::with_capacity(steps);
                for idx in 0..steps {
                    let tid = TransitionId::try_from_u16(u16::try_from(idx + 1).ok()?)?;
                    transitions.push(
                        Transition::try_atomic(
                            tid,
                            vec![InputPort::dependency(places[idx], None)],
                            vec![places[idx + 1]],
                            cap,
                        )
                        .ok()?,
                    );
                }
                let net = PetriNet::try_new(places.clone(), transitions).ok()?;
                WorkflowNet::try_new(net, places[0], places[steps], Vec::new()).ok()
            }

            fn state_with_running_job(
                root_wf: WorkflowNet<CapabilityId, GuardTag>,
            ) -> Option<(ExecutionState, EventId, EventId)> {
                let e1 = EventId::try_new(1, 1).ok()?;
                let e2 = EventId::try_new(1, 2).ok()?;
                let e3 = EventId::try_new(1, 3).ok()?;
                let e4 = EventId::try_new(1, 4).ok()?;
                let e5 = EventId::try_new(1, 5).ok()?;
                let j1 = JobId::const_new::<1>();
                let mut state = ExecutionState::new();
                drop(
                    state
                        .apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: root_wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        ))
                        .ok()?,
                );
                drop(
                    state
                        .apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ))
                        .ok()?,
                );
                drop(
                    state
                        .apply(Proposal::new(
                            e3,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .ok()?,
                );
                drop(state.apply(Proposal::new(e4, Command::MarkRunning { job: j1 })).ok()?);
                Some((state, e1, e5))
            }

            #[test]
            fn classifies_admissible_inadmissible_and_missing_pending_splices() {
                let root_wf = linear_workflow(1, CapabilityId::const_new::<1>());
                let small_wf = linear_workflow(1, CapabilityId::const_new::<2>());
                let oversized_wf =
                    linear_workflow(symbiote_petri::MAX_PLACES - 1, CapabilityId::const_new::<3>());
                let checked = root_wf
                    .and_then(state_with_running_job)
                    .zip(small_wf.zip(oversized_wf))
                    .map(|((mut st_ok, e1, e5), (small_wf, oversized_wf))| {
                        let ctx = ContextId::const_new::<1>();
                        let tag = GuardTag::const_new::<1>();
                        let j1 = JobId::const_new::<1>();
                        let mut st_bad = st_ok.clone();

                        assert_eq!(
                            st_ok.view().pending_splice_admissibility(ROOT_SCOPE_ID, e5),
                            None
                        );
                        assert!(
                            st_ok
                                .apply(Proposal::new(
                                    e5,
                                    Command::ReportSuccess {
                                        job: j1,
                                        outcome: tag,
                                        output_context_id: ctx,
                                        proposed_expansion: Some(small_wf),
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(
                            st_ok.view().pending_splice_admissibility(ROOT_SCOPE_ID, e5),
                            Some(SpliceAdmissibility::Admissible)
                        );
                        assert_eq!(
                            st_ok.view().pending_splice_admissibility(ROOT_SCOPE_ID, e1),
                            None
                        );
                        assert_eq!(
                            st_ok.view().pending_splice_admissibility(
                                ScopeInstanceId::const_new::<2>(),
                                e5
                            ),
                            None
                        );

                        assert!(
                            st_bad
                                .apply(Proposal::new(
                                    e5,
                                    Command::ReportSuccess {
                                        job: j1,
                                        outcome: tag,
                                        output_context_id: ctx,
                                        proposed_expansion: Some(oversized_wf),
                                    },
                                ))
                                .is_ok()
                        );
                        assert_eq!(
                            st_bad.view().pending_splice_admissibility(ROOT_SCOPE_ID, e5),
                            Some(SpliceAdmissibility::Inadmissible)
                        );
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn returns_none_when_pending_expansion_belongs_to_different_scope() {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let cap = CapabilityId::const_new::<1>();
                    let child_wf = linear_workflow(1, cap)?;
                    let tr_comp = Transition::try_composite(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        child_wf.clone(),
                    )
                    .ok()?;
                    let net = PetriNet::try_new(vec![p1, p2], vec![tr_comp]).ok()?;
                    let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;

                    let mut state = ExecutionState::new();
                    let ev = |n| EventId::try_new(1, n).ok();
                    let child_scope = ScopeInstanceId::const_new::<2>();
                    let j1 = JobId::const_new::<1>();
                    drop(
                        state
                            .apply(Proposal::new(
                                ev(1)?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                ev(2)?,
                                Command::EnterComposite {
                                    parent_scope: ROOT_SCOPE_ID,
                                    child_scope,
                                    transition: TransitionId::const_new::<1>(),
                                    selected_indices: vec![0],
                                    entry_context_id: ContextId::const_new::<1>(),
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                ev(3)?,
                                Command::CreateJob {
                                    scope: child_scope,
                                    job: j1,
                                    transition: TransitionId::const_new::<1>(),
                                    selected_indices: vec![0],
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                ev(4)?,
                                Command::SubmitJob {
                                    job: j1,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(ev(5)?, Command::MarkRunning { job: j1 }))
                            .ok()?,
                    );
                    let succ_ev = ev(6)?;
                    drop(
                        state
                            .apply(Proposal::new(
                                succ_ev,
                                Command::ReportSuccess {
                                    job: j1,
                                    outcome: GuardTag::const_new::<1>(),
                                    output_context_id: ContextId::const_new::<1>(),
                                    proposed_expansion: Some(child_wf),
                                },
                            ))
                            .ok()?,
                    );
                    assert_eq!(
                        state.view().pending_splice_admissibility(ROOT_SCOPE_ID, succ_ev),
                        None
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod late_notifications {
            use super::*;
            use symbiote_kernel::FailureKind;

            fn single_atomic_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
            }

            #[test]
            fn converges_to_canonical_event_id_order_across_arrival_orders() {
                let ids = EventId::try_new(1, 1)
                    .ok()
                    .zip(EventId::try_new(1, 2).ok())
                    .zip(EventId::try_new(1, 3).ok())
                    .zip(EventId::try_new(2, 1).ok());
                let late_ids = EventId::try_new(4, 1)
                    .ok()
                    .zip(EventId::try_new(3, 2).ok())
                    .zip(EventId::try_new(2, 2).ok());
                let checked = single_atomic_workflow().zip(ids).zip(late_ids).map(
                    |((wf, (((e1, e2), e3), e4)), ((l_hi, l_mid), l_lo))| {
                        let job = JobId::const_new::<1>();
                        let mut state = ExecutionState::new();
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e1,
                                    Command::StartSession {
                                        session: SessionId::const_new::<1>(),
                                        workflow: wf,
                                        initial_context_id: ContextId::const_new::<1>(),
                                        entry_outcome: GuardTag::const_new::<1>(),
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
                                        transition: TransitionId::const_new::<1>(),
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
                        assert!(
                            state
                                .apply(Proposal::new(
                                    e4,
                                    Command::ReportFailure { job, reason: FailureKind::TimedOut },
                                ))
                                .is_ok()
                        );
                        // Apply concurrent late notifications in descending EventId order.
                        for (id, detail) in
                            [(l_hi, "late-hi"), (l_mid, "late-mid"), (l_lo, "late-lo")]
                        {
                            assert!(
                                state
                                    .apply(Proposal::new(
                                        id,
                                        Command::RecordLateNotification {
                                            job,
                                            detail: detail.to_owned(),
                                        },
                                    ))
                                    .is_ok()
                            );
                        }

                        let canonical = [l_lo, l_mid, l_hi];
                        assert_eq!(state.view().late_notifications(job), &canonical);

                        let mut ascending_log = state.event_log().accepted().to_vec();
                        let len = ascending_log.len();
                        ascending_log[len - 3..].reverse();
                        let replayed = ExecutionState::replay(&ascending_log);
                        assert_eq!(
                            replayed.map(|s| s.view().late_notifications(job).to_vec()),
                            Ok(canonical.to_vec())
                        );
                    },
                );
                assert_eq!(checked, Some(()));
            }
        }

        mod reject_composite_entry {
            use symbiote_context::ContextId;
            use symbiote_event_log::{CausalRecord, EventId, Proposal};
            use symbiote_petri::{
                GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
            };

            use symbiote_kernel::{
                CapabilityId, CompositeEntryRejectionReason, INITIAL_REVISION_ID, JobId,
                KernelToken, ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeInstanceId,
                ScopeOutputState, SessionId,
            };
            use symbiote_kernel::{Command, ExecutionState, Fact};

            type TestWorkflow = WorkflowNet<CapabilityId, GuardTag>;

            fn confluence_workflows() -> Option<(TestWorkflow, TestWorkflow)> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let p6 = PlaceId::const_new::<6>();
                let p7 = PlaceId::const_new::<7>();
                let p8 = PlaceId::const_new::<8>();
                let p9 = PlaceId::const_new::<9>();
                let p10 = PlaceId::const_new::<10>();

                let inner_wf = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<10>(),
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                let child_wf = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3, p10, p8],
                    CapabilityId::const_new::<1>(),
                )
                .ok()
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p2, None)],
                        vec![p5],
                        CapabilityId::const_new::<2>(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<3>(),
                        vec![InputPort::dependency(p3, None)],
                        vec![p6],
                        CapabilityId::const_new::<3>(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_composite(
                        TransitionId::const_new::<4>(),
                        vec![InputPort::dependency(p4, None), InputPort::dependency(p9, None)],
                        vec![p7],
                        inner_wf.clone(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<5>(),
                        vec![InputPort::dependency(p8, None)],
                        vec![p9],
                        CapabilityId::const_new::<5>(),
                    )
                    .ok(),
                )
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<6>(),
                        vec![InputPort::dependency(p10, None)],
                        vec![p4],
                        CapabilityId::const_new::<6>(),
                    )
                    .ok(),
                )
                .and_then(|(((((t1, t2), t3), t4), t5), t6)| {
                    PetriNet::try_new(
                        vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
                        vec![t1, t2, t3, t4, t5, t6],
                    )
                    .ok()
                })
                .and_then(|net| WorkflowNet::try_new(net, p1, p5, vec![p6, p7]).ok())?;
                let parent_wf = Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    child_wf,
                )
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
                Some((parent_wf, inner_wf))
            }

            fn apply_ev(
                state: &mut ExecutionState,
                contexts: &symbiote_context::ContextStore<u64>,
                seq: &mut u64,
                producer: u16,
                command: Command,
            ) -> Option<EventId> {
                *seq += 1;
                EventId::try_new(producer, *seq)
                    .ok()
                    .and_then(|eid| {
                        state.apply_with_contexts(Proposal::new(eid, command), contexts).ok()
                    })
                    .map(|accepted| accepted.id())
            }

            #[expect(
                clippy::too_many_arguments,
                reason = "test helper forwards all child job creation fields explicitly"
            )]
            fn run_child_job(
                state: &mut ExecutionState,
                contexts: &symbiote_context::ContextStore<u64>,
                seq: &mut u64,
                child_scope: ScopeInstanceId,
                job: JobId,
                transition: TransitionId,
                ctx: ContextId,
                expansion: Option<TestWorkflow>,
            ) -> Option<EventId> {
                let tag = GuardTag::const_new::<1>();
                let _ = apply_ev(
                    state,
                    contexts,
                    seq,
                    1,
                    Command::CreateJob {
                        scope: child_scope,
                        job,
                        transition,
                        selected_indices: vec![0],
                    },
                )?;
                let _ = apply_ev(
                    state,
                    contexts,
                    seq,
                    1,
                    Command::SubmitJob {
                        job,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                )?;
                let _ = apply_ev(state, contexts, seq, 2, Command::MarkRunning { job })?;
                apply_ev(
                    state,
                    contexts,
                    seq,
                    2,
                    Command::ReportSuccess {
                        job,
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: expansion,
                    },
                )
            }

            fn assert_confluent_tail(
                state: &ExecutionState,
                contexts: &symbiote_context::ContextStore<u64>,
                child_scope: ScopeInstanceId,
            ) {
                let accepted = state.event_log().accepted();
                let n = accepted.len();
                let prefix = &accepted[..n - 3];
                let ev_rej = accepted[n - 3].clone();
                let ev_exit = accepted[n - 2].clone();
                let ev_splice = accepted[n - 1].clone();

                for tail in [
                    [ev_exit.clone(), ev_rej.clone(), ev_splice.clone()],
                    [ev_rej.clone(), ev_splice.clone(), ev_exit.clone()],
                ] {
                    let mut perm = prefix.to_vec();
                    perm.extend(tail);
                    let replayed = ExecutionState::replay_with_contexts(&perm, contexts).ok();
                    assert!(replayed.is_some());
                    if let Some(replayed_state) = replayed {
                        assert_eq!(
                            replayed_state.view().scope_rollup(),
                            state.view().scope_rollup()
                        );
                        assert_eq!(
                            replayed_state.view().scope_marking(child_scope),
                            state.view().scope_marking(child_scope)
                        );
                        assert_eq!(
                            replayed_state.view().scope_workflow(child_scope),
                            state.view().scope_workflow(child_scope)
                        );
                        assert_eq!(
                            replayed_state.view().scope_output_state(child_scope),
                            Some(ScopeOutputState::Returned)
                        );
                        assert_eq!(
                            replayed_state.view().scope_rollup()[1].drain_state,
                            ScopeDrainState::Active
                        );
                    }
                }

                let mut invalid = prefix.to_vec();
                invalid.extend([ev_splice, ev_rej, ev_exit]);
                assert!(ExecutionState::replay_with_contexts(&invalid, contexts).is_err());
            }

            struct ConfluenceFixture {
                state: ExecutionState,
                contexts: symbiote_context::ContextStore<u64>,
                seq: u64,
                ctx_left: ContextId,
                ctx_right: ContextId,
                enter_ev: EventId,
                left_ok: EventId,
                right_ok: EventId,
                splice_res: EventId,
            }

            fn setup_confluence_state(child_scope: ScopeInstanceId) -> Option<ConfluenceFixture> {
                let (parent_wf, splice_wf) = confluence_workflows()?;
                let mut contexts = symbiote_context::ContextStore::<u64>::new();
                let ctx = contexts.intern(symbiote_context::Context::empty()).ok()?;
                let ctx_left = symbiote_context::Context::try_new((1u64..=129).collect())
                    .ok()
                    .and_then(|c| contexts.intern(c).ok())?;
                let ctx_right = symbiote_context::Context::try_new((1001u64..=1128).collect())
                    .ok()
                    .and_then(|c| contexts.intern(c).ok())?;
                let tag = GuardTag::const_new::<1>();
                let mut state = ExecutionState::new();
                let mut seq = 0u64;

                let _ = apply_ev(
                    &mut state,
                    &contexts,
                    &mut seq,
                    1,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: parent_wf,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                )?;
                let enter_ev = apply_ev(
                    &mut state,
                    &contexts,
                    &mut seq,
                    1,
                    Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                        entry_context_id: ctx,
                    },
                )?;
                let _ = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<1>(),
                    TransitionId::const_new::<1>(),
                    ctx,
                    None,
                )?;
                let _ = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<2>(),
                    ctx,
                    None,
                )?;
                let splice_res = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<3>(),
                    TransitionId::const_new::<3>(),
                    ctx,
                    Some(splice_wf),
                )?;
                let left_ok = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<5>(),
                    TransitionId::const_new::<6>(),
                    ctx_left,
                    None,
                )?;
                let right_ok = run_child_job(
                    &mut state,
                    &contexts,
                    &mut seq,
                    child_scope,
                    JobId::const_new::<4>(),
                    TransitionId::const_new::<5>(),
                    ctx_right,
                    None,
                )?;
                Some(ConfluenceFixture {
                    state,
                    contexts,
                    seq,
                    ctx_left,
                    ctx_right,
                    enter_ev,
                    left_ok,
                    right_ok,
                    splice_res,
                })
            }

            #[test]
            fn tracks_structural_readers_and_replays_confluently_across_causal_linearizations() {
                let child_scope = ScopeInstanceId::const_new::<2>();
                let checked = setup_confluence_state(child_scope).and_then(|mut fixture| {
                    let tag = GuardTag::const_new::<1>();

                    fixture.seq += 1;
                    let rej_id = EventId::try_new(4, fixture.seq).ok()?;
                    let rej_accepted = fixture
                        .state
                        .apply_with_contexts(
                            Proposal::new(
                                rej_id,
                                Command::RejectCompositeEntry {
                                    parent_scope: child_scope,
                                    transition: TransitionId::const_new::<4>(),
                                    selected_indices: vec![0, 0],
                                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                                },
                            ),
                            &fixture.contexts,
                        )
                        .ok()?;
                    assert_eq!(
                        rej_accepted.payload(),
                        &Fact::CompositeEntryRejected {
                            parent_scope: child_scope,
                            parent_revision: INITIAL_REVISION_ID,
                            transition: TransitionId::const_new::<4>(),
                            consumed_tokens: vec![
                                KernelToken::new(fixture.left_ok, fixture.ctx_left, tag),
                                KernelToken::new(fixture.right_ok, fixture.ctx_right, tag),
                            ],
                            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            causes: vec![fixture.left_ok, fixture.right_ok, fixture.enter_ev],
                        }
                    );
                    let rej_ev = rej_accepted.id();

                    let _ = apply_ev(
                        &mut fixture.state,
                        &fixture.contexts,
                        &mut fixture.seq,
                        3,
                        Command::ExitComposite { child_scope, exit_token_index: 0 },
                    )?;
                    fixture.seq += 1;
                    let splice_id = EventId::try_new(5, fixture.seq).ok()?;
                    let splice_accepted = fixture
                        .state
                        .apply_with_contexts(
                            Proposal::new(
                                splice_id,
                                Command::AdmitSplice {
                                    scope: child_scope,
                                    source_result_event: fixture.splice_res,
                                    new_revision: RevisionId::const_new::<2>(),
                                },
                            ),
                            &fixture.contexts,
                        )
                        .ok()?;
                    assert!(splice_accepted.payload().causes().contains(&rej_ev));

                    assert_confluent_tail(&fixture.state, &fixture.contexts, child_scope);
                    Some(())
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_salt {
            use super::*;
            use symbiote_kernel::SessionRunSalt;

            #[test]
            fn returns_none_before_start_and_persisted_salt_after_start() {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let tr = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                    let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;

                    let mut state = ExecutionState::new();
                    assert_eq!(state.view().run_salt(), None);
                    let salt = SessionRunSalt::const_new::<42>();
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 1).ok()?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: Some(salt),
                                },
                            ))
                            .ok()?,
                    );
                    assert_eq!(state.view().run_salt(), Some(salt));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod scope_output_state {
            use super::*;
            use symbiote_kernel::ScopeOutputState;

            #[test]
            fn returns_pending_before_root_exit_and_returned_after_root_exit() {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let tr = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                    let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;

                    let mut state = ExecutionState::new();
                    let ev = |n| EventId::try_new(1, n).ok();
                    let j1 = JobId::const_new::<1>();
                    drop(
                        state
                            .apply(Proposal::new(
                                ev(1)?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ))
                            .ok()?,
                    );
                    assert_eq!(
                        state.view().scope_output_state(ROOT_SCOPE_ID),
                        Some(ScopeOutputState::Pending)
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                ev(2)?,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: j1,
                                    transition: TransitionId::const_new::<1>(),
                                    selected_indices: vec![0],
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                ev(3)?,
                                Command::SubmitJob {
                                    job: j1,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(ev(4)?, Command::MarkRunning { job: j1 }))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                ev(5)?,
                                Command::ReportSuccess {
                                    job: j1,
                                    outcome: GuardTag::const_new::<1>(),
                                    output_context_id: ContextId::const_new::<1>(),
                                    proposed_expansion: None,
                                },
                            ))
                            .ok()?,
                    );
                    assert_eq!(
                        state.view().scope_output_state(ROOT_SCOPE_ID),
                        Some(ScopeOutputState::Returned)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod steering_state {
            use symbiote_context::{Context, ContextStore};

            use super::*;
            use symbiote_kernel::{
                ConsumedGuidanceCount, CoordinatorSteeringState, MAX_PENDING_STEERING_GUIDANCE,
                SteeringGuidance,
            };
            use symbiote_kernel::{Fact, KernelError};

            fn two_step_steering_fixture()
            -> Option<(ExecutionState, ContextStore<String>, ContextId, GuardTag, JobId, JobId)>
            {
                let (p1, p2, p3) = (
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    PlaceId::const_new::<3>(),
                );
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t2 = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p3],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2, p3], vec![t1, t2]).ok()?,
                    p1,
                    p3,
                    Vec::new(),
                )
                .ok()?;
                let mut store = ContextStore::<String>::new();
                let c1 = store.intern(Context::empty()).ok()?;
                let c2 = store.intern(Context::try_new(vec!["step1".to_owned()]).ok()?).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let ev = |n| EventId::try_new(1, n).ok();

                let mut state = ExecutionState::new();
                assert_eq!(
                    state.apply(Proposal::new(ev(1)?, Command::PauseAdmissions)),
                    Err(Refusal::DomainRejected(KernelError::SessionNotStarted))
                );
                assert_eq!(state.view().steering_state(), CoordinatorSteeringState::Running);
                assert_eq!(state.view().pending_guidance(), []);
                assert_eq!(state.view().job_consumed_guidance(j1), []);
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                ev(2)?,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: c1,
                                    entry_outcome: tag,
                                    run_salt: None,
                                },
                            ),
                            &store,
                        )
                        .ok()?,
                );
                Some((state, store, c2, tag, j1, j2))
            }

            fn advance_through_paused_j2_creation(
                state: &mut ExecutionState,
                store: &ContextStore<String>,
                c2: ContextId,
                tag: GuardTag,
                j1: JobId,
                j2: JobId,
            ) -> Option<(SteeringGuidance, SteeringGuidance)> {
                let ev = |n| EventId::try_new(1, n).ok();
                assert_eq!(
                    state.apply(Proposal::new(ev(3)?, Command::ResumeAdmissions)),
                    Err(Refusal::DomainRejected(KernelError::InvalidSteeringTransition {
                        current: CoordinatorSteeringState::Running,
                        target: CoordinatorSteeringState::Running,
                    }))
                );
                let create1 = Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: j1,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                };
                drop(state.apply_with_contexts(Proposal::new(ev(4)?, create1), store).ok()?);
                let sub1 = state
                    .apply_with_contexts(
                        Proposal::new(
                            ev(5)?,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ),
                        store,
                    )
                    .ok()?;
                assert!(matches!(
                    sub1.payload(),
                    Fact::JobSubmitted { consumed_guidance_count: None, .. }
                ));
                drop(
                    state
                        .apply_with_contexts(Proposal::new(ev(6)?, Command::PauseAdmissions), store)
                        .ok()?,
                );
                assert_eq!(
                    state.apply(Proposal::new(ev(7)?, Command::PauseAdmissions)),
                    Err(Refusal::DomainRejected(KernelError::InvalidSteeringTransition {
                        current: CoordinatorSteeringState::Paused,
                        target: CoordinatorSteeringState::Paused,
                    }))
                );
                let g1 = SteeringGuidance::try_new("keep diff narrow".to_owned()).ok()?;
                let g2 = SteeringGuidance::try_new("verify replay".to_owned()).ok()?;
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                ev(8)?,
                                Command::QueueSteeringGuidance { guidance: g1.clone() },
                            ),
                            store,
                        )
                        .ok()?,
                );
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                ev(9)?,
                                Command::QueueSteeringGuidance { guidance: g2.clone() },
                            ),
                            store,
                        )
                        .ok()?,
                );
                drop(state.apply(Proposal::new(ev(10)?, Command::MarkRunning { job: j1 })).ok()?);
                let succ1 = Command::ReportSuccess {
                    job: j1,
                    outcome: tag,
                    output_context_id: c2,
                    proposed_expansion: None,
                };
                drop(state.apply_with_contexts(Proposal::new(ev(11)?, succ1), store).ok()?);
                let create2 = Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: j2,
                    transition: TransitionId::const_new::<2>(),
                    selected_indices: vec![0],
                };
                drop(state.apply_with_contexts(Proposal::new(ev(12)?, create2), store).ok()?);
                Some((g1, g2))
            }

            #[test]
            fn persists_pause_resume_and_guidance_consumption_through_replay() {
                let checked = (|| -> Option<()> {
                    let (mut state, store, c2, tag, j1, j2) = two_step_steering_fixture()?;
                    let (g1, g2) =
                        advance_through_paused_j2_creation(&mut state, &store, c2, tag, j1, j2)?;
                    let ev = |n| EventId::try_new(1, n).ok();

                    assert_eq!(
                        state.apply(Proposal::new(
                            ev(13)?,
                            Command::SubmitJob {
                                job: j2,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::AdmissionsPaused))
                    );
                    let paused_replayed =
                        ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)
                            .ok()?;
                    assert_eq!(
                        paused_replayed.view().steering_state(),
                        CoordinatorSteeringState::Paused
                    );
                    assert_eq!(
                        paused_replayed.view().pending_guidance(),
                        &[g1.clone(), g2.clone()]
                    );

                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(ev(14)?, Command::ResumeAdmissions),
                                &store,
                            )
                            .ok()?,
                    );
                    let sub2 = state
                        .apply_with_contexts(
                            Proposal::new(
                                ev(15)?,
                                Command::SubmitJob {
                                    job: j2,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ),
                            &store,
                        )
                        .ok()?;
                    assert!(matches!(
                        sub2.payload(),
                        Fact::JobSubmitted { consumed_guidance_count: Some(c), .. }
                            if *c == ConsumedGuidanceCount::const_new::<2>()
                    ));
                    assert_eq!(state.view().pending_guidance(), []);
                    assert_eq!(state.view().job_consumed_guidance(j2), &[g1.clone(), g2.clone()]);

                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(ev(16)?, Command::PauseAdmissions),
                                &store,
                            )
                            .ok()?,
                    );
                    for idx in 0..MAX_PENDING_STEERING_GUIDANCE {
                        let entry = SteeringGuidance::try_new(format!("q-{idx}")).ok()?;
                        drop(
                            state
                                .apply(Proposal::new(
                                    ev(17 + idx as u64)?,
                                    Command::QueueSteeringGuidance { guidance: entry },
                                ))
                                .ok()?,
                        );
                    }
                    let overflow = SteeringGuidance::try_new("overflow".to_owned()).ok()?;
                    assert_eq!(
                        state.apply(Proposal::new(
                            ev(17 + MAX_PENDING_STEERING_GUIDANCE as u64)?,
                            Command::QueueSteeringGuidance { guidance: overflow },
                        )),
                        Err(Refusal::DomainRejected(KernelError::SteeringGuidanceQueueFull {
                            max: MAX_PENDING_STEERING_GUIDANCE,
                        }))
                    );
                    let final_replayed =
                        ExecutionState::replay_with_contexts(state.event_log().accepted(), &store)
                            .ok()?;
                    assert_eq!(
                        final_replayed.view().steering_state(),
                        CoordinatorSteeringState::Paused
                    );
                    assert_eq!(
                        final_replayed.view().pending_guidance().len(),
                        MAX_PENDING_STEERING_GUIDANCE
                    );
                    assert_eq!(final_replayed.view().job_consumed_guidance(j2), &[g1, g2]);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn current_retry_evidence_tracks_only_the_active_doubt_in_order() {
                let checked = (|| -> Option<()> {
                    let mut state = ExecutionState::new();
                    let mut seq = 0u64;
                    let mut apply = |st: &mut ExecutionState, cmd: Command| {
                        seq += 1;
                        st.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()
                    };
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let tr = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let j1 = JobId::const_new::<1>();
                    let ev_a =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                    let ev_b =
                        RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<2>());
                    let ev_c =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<3>());

                    apply(
                        &mut state,
                        Command::StartSession {
                            session: SessionId::const_new::<701>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    )?;
                    assert_eq!(state.view().current_retry_evidence(j1), []);
                    apply(
                        &mut state,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    )?;
                    apply(
                        &mut state,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )?;
                    apply(&mut state, Command::MarkInDoubt { job: j1 })?;
                    assert_eq!(state.view().current_retry_evidence(j1), []);

                    let e1 = apply(
                        &mut state,
                        Command::RecordRetryEvidence { job: j1, evidence: ev_a },
                    )?
                    .id();
                    let e2 = apply(
                        &mut state,
                        Command::RecordRetryEvidence { job: j1, evidence: ev_b },
                    )?
                    .id();
                    assert_eq!(state.view().current_retry_evidence(j1), &[e1, e2]);

                    apply(&mut state, Command::ReconcileRunning { job: j1 })?;
                    assert_eq!(state.view().current_retry_evidence(j1), []);
                    assert_eq!(state.view().retry_evidence(j1, e1), Some(&ev_a));
                    assert_eq!(state.view().retry_evidence(JobId::const_new::<99>(), e1), None);

                    apply(&mut state, Command::MarkInDoubt { job: j1 })?;
                    assert_eq!(state.view().current_retry_evidence(j1), []);
                    let e3 = apply(
                        &mut state,
                        Command::RecordRetryEvidence { job: j1, evidence: ev_c },
                    )?
                    .id();
                    assert_eq!(state.view().current_retry_evidence(j1), &[e3]);
                    assert_eq!(state.view().retry_evidence(j1, e1), Some(&ev_a));
                    assert_eq!(state.view().retry_evidence(j1, e3), Some(&ev_c));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            fn setup_single_in_doubt_job(session_num: u64) -> Option<(ExecutionState, u64)> {
                let mut state = ExecutionState::new();
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let tr = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let j1 = JobId::const_new::<1>();
                let mut seq = 0u64;
                let mut step = |cmd: Command| {
                    seq += 1;
                    state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()
                };
                step(Command::StartSession {
                    session: SessionId::try_from_u64(session_num)?,
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                })?;
                step(Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: j1,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                })?;
                step(Command::SubmitJob {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                })?;
                step(Command::MarkInDoubt { job: j1 })?;
                Some((state, seq))
            }

            #[test]
            fn live_retry_refuses_earlier_doubt_evidence_and_resets_per_doubt_budget() {
                use symbiote_kernel::{JobPhase, MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

                let checked = (|| -> Option<()> {
                    let (mut state, mut seq) = setup_single_in_doubt_job(702)?;
                    let mut next_id = || {
                        seq += 1;
                        EventId::try_new(1, seq).ok()
                    };
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());

                    let mut first_doubt_first_ev = None;
                    for _ in 0..MAX_RETRY_EVIDENCE_PER_JOB {
                        let acc = state
                            .apply(Proposal::new(
                                next_id()?,
                                Command::RecordRetryEvidence { job: j1, evidence: ev },
                            ))
                            .ok()?;
                        if first_doubt_first_ev.is_none() {
                            first_doubt_first_ev = Some(acc.id());
                        }
                    }
                    let old_ev = first_doubt_first_ev?;
                    assert_eq!(
                        state.view().retry_evidence_count(j1),
                        Some(RetryEvidenceCount::MAX)
                    );
                    assert_eq!(
                        state.apply(Proposal::new(
                            next_id()?,
                            Command::RecordRetryEvidence { job: j1, evidence: ev },
                        )),
                        Err(Refusal::DomainRejected(KernelError::RetryEvidenceLimitExceeded {
                            job: j1,
                            max: MAX_RETRY_EVIDENCE_PER_JOB,
                        }))
                    );

                    // Returning to Running clears current-doubt evidence and resets the budget.
                    for cmd in
                        [Command::ReconcileRunning { job: j1 }, Command::MarkInDoubt { job: j1 }]
                    {
                        let is_reconcile = matches!(cmd, Command::ReconcileRunning { .. });
                        drop(state.apply(Proposal::new(next_id()?, cmd)).ok()?);
                        if is_reconcile {
                            assert_eq!(
                                state.view().retry_evidence_count(j1),
                                Some(RetryEvidenceCount::const_new::<0>())
                            );
                        }
                    }

                    // Live RetryJob refuses evidence recorded in the earlier doubt episode.
                    assert_eq!(
                        state.apply(Proposal::new(
                            next_id()?,
                            Command::RetryJob {
                                superseded: j1,
                                replacement: j2,
                                evidence_event: old_ev,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::RetryEvidenceNotFound {
                            job: j1,
                            evidence_event: old_ev,
                        }))
                    );

                    // Second doubt gets a full fresh 16-record budget and authorizes retry.
                    let mut latest_ev = old_ev;
                    for _ in 0..MAX_RETRY_EVIDENCE_PER_JOB {
                        latest_ev = state
                            .apply(Proposal::new(
                                next_id()?,
                                Command::RecordRetryEvidence { job: j1, evidence: ev },
                            ))
                            .ok()?
                            .id();
                    }
                    let retry_overflow = state.apply(Proposal::new(
                        next_id()?,
                        Command::RecordRetryEvidence { job: j1, evidence: ev },
                    ));
                    assert_eq!(
                        retry_overflow,
                        Err(Refusal::DomainRejected(KernelError::RetryEvidenceLimitExceeded {
                            job: j1,
                            max: MAX_RETRY_EVIDENCE_PER_JOB,
                        }))
                    );
                    let retried = state.apply(Proposal::new(
                        next_id()?,
                        Command::RetryJob {
                            superseded: j1,
                            replacement: j2,
                            evidence_event: latest_ev,
                        },
                    ));
                    assert!(retried.is_ok());
                    let replayed = ExecutionState::replay(state.event_log().accepted()).ok()?;
                    assert_eq!(replayed.view().job(j1)?.phase(), JobPhase::Retried);
                    assert_eq!(replayed.view().job(j2)?.phase(), JobPhase::Created);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn replay_accepts_historical_retry_citing_earlier_doubt() {
                use symbiote_event_log::EventLog;

                use symbiote_kernel::JobPhase;

                let checked = (|| -> Option<()> {
                    let (mut state, mut seq) = setup_single_in_doubt_job(703)?;
                    let mut next_id = || {
                        seq += 1;
                        EventId::try_new(1, seq).ok()
                    };
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());

                    let old_ev = state
                        .apply(Proposal::new(
                            next_id()?,
                            Command::RecordRetryEvidence { job: j1, evidence: ev },
                        ))
                        .ok()?
                        .id();
                    drop(
                        state
                            .apply(Proposal::new(next_id()?, Command::ReconcileRunning { job: j1 }))
                            .ok()?,
                    );
                    let doubt2 = state
                        .apply(Proposal::new(next_id()?, Command::MarkInDoubt { job: j1 }))
                        .ok()?
                        .id();

                    // Construct a historical log whose JobRetried references `old_ev` from doubt 1.
                    let mut historical_log = EventLog::new();
                    for acc in state.event_log().accepted() {
                        drop(
                            historical_log
                                .restore_accepted(acc.id(), acc.payload().clone())
                                .ok()?,
                        );
                    }
                    drop(
                        historical_log
                            .admit(
                                Proposal::new(
                                    EventId::try_new(2, 1).ok()?,
                                    Fact::JobRetried {
                                        superseded: j1,
                                        replacement: j2,
                                        evidence_event: old_ev,
                                        causes: vec![old_ev, doubt2],
                                    },
                                ),
                                |_, _| Ok::<(), ()>(()),
                            )
                            .ok()?,
                    );
                    let replayed = ExecutionState::replay(historical_log.accepted()).ok()?;
                    assert_eq!(replayed.view().job(j1)?.phase(), JobPhase::Retried);
                    assert_eq!(replayed.view().job(j2)?.phase(), JobPhase::Created);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn refusal_with_contexts_checks_command_and_contexts_without_mutating_state() {
                use symbiote_context::{Context, ContextStore};

                let checked = (|| -> Option<()> {
                    let mut store = ContextStore::<String>::new();
                    let root_ctx =
                        store.intern(Context::try_new(vec!["seed".to_owned()]).ok()?).ok()?;
                    let unrelated_ctx =
                        store.intern(Context::try_new(vec!["unrelated".to_owned()]).ok()?).ok()?;
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let tr = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let j1 = JobId::const_new::<1>();
                    let mut state = ExecutionState::new();
                    let mut seq = 0u64;
                    let mut apply = |cmd: Command| {
                        seq += 1;
                        state
                            .apply_with_contexts(
                                Proposal::new(EventId::try_new(1, seq).ok()?, cmd),
                                &store,
                            )
                            .ok()
                    };
                    apply(Command::StartSession {
                        session: SessionId::const_new::<704>(),
                        workflow: wf,
                        initial_context_id: root_ctx,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    })?;
                    apply(Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    })?;
                    apply(Command::SubmitJob {
                        job: j1,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    })?;
                    apply(Command::MarkRunning { job: j1 })?;

                    let probe_id = EventId::try_new(1, seq + 1).ok()?;
                    let before = state.clone();
                    assert_eq!(
                        state.refusal_with_contexts(
                            probe_id,
                            Command::MarkInDoubt { job: j1 },
                            &store
                        ),
                        None
                    );
                    assert_eq!(
                        state.refusal_with_contexts(
                            probe_id,
                            Command::ReconcileRunning { job: j1 },
                            &store,
                        ),
                        Some(KernelError::InvalidPhaseTransition {
                            job: j1,
                            phase: symbiote_kernel::JobPhase::Running,
                        })
                    );
                    let bad_success = Command::ReportSuccess {
                        job: j1,
                        outcome: GuardTag::const_new::<1>(),
                        output_context_id: unrelated_ctx,
                        proposed_expansion: None,
                    };
                    assert_eq!(
                        state.refusal_with_contexts(probe_id, bad_success, &store),
                        Some(KernelError::JobOutputNotMonotonic {
                            job: j1,
                            output_context_id: unrelated_ctx,
                        })
                    );
                    assert_eq!(state, before);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod multi_session_execution_view {
            use symbiote_context::{Context, ContextStore};

            use symbiote_kernel::KernelError;

            use super::*;

            fn two_input_join_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let t2 = Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None), InputPort::dependency(p3, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t1, t2]).ok()?;
                WorkflowNet::try_new(net, p1, p4, Vec::new()).ok()
            }

            fn seed_two_session_store() -> Option<(ContextStore<String>, [ContextId; 7])> {
                let mut store = ContextStore::<String>::new();
                let c_s1_0 = store.intern(Context::try_new(vec!["s1".to_owned()]).ok()?).ok()?;
                let c_s1_1 = store
                    .intern(Context::try_new(vec!["s1".to_owned(), "step1".to_owned()]).ok()?)
                    .ok()?;
                let c_s1_2 = store
                    .intern(
                        Context::try_new(vec![
                            "s1".to_owned(),
                            "step1".to_owned(),
                            "step2".to_owned(),
                        ])
                        .ok()?,
                    )
                    .ok()?;
                let c_s1_3 = store
                    .intern(
                        Context::try_new(vec![
                            "s1".to_owned(),
                            "step1".to_owned(),
                            "step2".to_owned(),
                            "upd".to_owned(),
                        ])
                        .ok()?,
                    )
                    .ok()?;
                let c_s2_0 = store.intern(Context::try_new(vec!["s2".to_owned()]).ok()?).ok()?;
                let c_s2_1 = store
                    .intern(Context::try_new(vec!["s2".to_owned(), "step1".to_owned()]).ok()?)
                    .ok()?;
                let c_non_mono =
                    store.intern(Context::try_new(vec!["unrelated".to_owned()]).ok()?).ok()?;
                Some((store, [c_s1_0, c_s1_1, c_s1_2, c_s1_3, c_s2_0, c_s2_1, c_non_mono]))
            }

            fn advance_job_to_success(
                state: &mut ExecutionState,
                store: &ContextStore<String>,
                seq: &mut u64,
                job: JobId,
                transition: TransitionId,
                selected_indices: Vec<usize>,
                out_ctx: ContextId,
            ) -> Option<()> {
                let g = GuardTag::const_new::<1>();
                let mut next = || -> Option<EventId> {
                    *seq += 1;
                    EventId::try_new(1, *seq).ok()
                };
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next()?,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job,
                                    transition,
                                    selected_indices,
                                },
                            ),
                            store,
                        )
                        .ok()?,
                );
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next()?,
                                Command::SubmitJob {
                                    job,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ),
                            store,
                        )
                        .ok()?,
                );
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(next()?, Command::MarkRunning { job }),
                            store,
                        )
                        .ok()?,
                );
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next()?,
                                Command::ReportSuccess {
                                    job,
                                    outcome: g,
                                    output_context_id: out_ctx,
                                    proposed_expansion: None,
                                },
                            ),
                            store,
                        )
                        .ok()?,
                );
                Some(())
            }

            fn seed_two_started_sessions(
                store: &ContextStore<String>,
                c_s1_0: ContextId,
                c_s2_0: ContextId,
            ) -> Option<(ExecutionState, u64)> {
                let wf = two_input_join_wf()?;
                let alt_wf = {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<99>(),
                    )
                    .ok()?;
                    WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![t1]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?
                };
                let s1 = SessionId::const_new::<1>();
                let s2 = SessionId::const_new::<2>();
                let g = GuardTag::const_new::<1>();
                let mut state = ExecutionState::new();
                let mut seq = 0u64;
                let mut next = || -> Option<EventId> {
                    seq += 1;
                    EventId::try_new(1, seq).ok()
                };
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: wf.clone(),
                                    initial_context_id: c_s1_0,
                                    entry_outcome: g,
                                    run_salt: None,
                                },
                            ),
                            store,
                        )
                        .ok()?,
                );
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next()?,
                            Command::StartSession {
                                session: s2,
                                workflow: alt_wf,
                                initial_context_id: c_s2_0,
                                entry_outcome: g,
                                run_salt: None,
                            },
                        ),
                        store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::SessionWorkflowMismatch {
                        session: s2
                    }))
                );
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next()?,
                                Command::StartSession {
                                    session: s2,
                                    workflow: wf,
                                    initial_context_id: c_s2_0,
                                    entry_outcome: g,
                                    run_salt: None,
                                },
                            ),
                            store,
                        )
                        .ok()?,
                );
                Some((state, seq))
            }

            fn assert_initial_two_session_view(
                state: &ExecutionState,
                s1: SessionId,
                s2: SessionId,
                c_s1_0: ContextId,
                c_s2_0: ContextId,
            ) {
                let view = state.view();
                assert_eq!(view.sessions().len(), 2);
                assert_eq!(view.active_sessions(), vec![s1, s2]);
                assert_eq!(view.session_head(s1), Some(c_s1_0));
                assert_eq!(view.session_head(s2), Some(c_s2_0));
                assert_eq!(view.session_for_context(c_s1_0), Some(s1));
                assert_eq!(view.session_for_context(c_s2_0), Some(s2));
                assert_eq!(view.session_head_for_context(c_s1_0), Some((s1, c_s1_0)));
                assert_eq!(view.context_owners().len(), 2);
                assert_eq!(
                    view.session_steering_state(s1),
                    Some(symbiote_kernel::CoordinatorSteeringState::Running)
                );
                assert_eq!(view.session_pending_guidance(s1), &[]);
                assert_eq!(
                    view.session_late_notification_count_for(s1),
                    Some(symbiote_kernel::SessionLateNotificationCount::ZERO)
                );
                assert!(!view.is_session_exited(s1));
                assert!(!view.is_session_drained(s1));
                assert!(!view.is_session_ready_to_complete(s1));
                assert!(view.session_has_ready_work(s1));
                assert_eq!(view.session_admission_count(s1), 0);
                assert_eq!(view.session_open_jobs(s1), Vec::<JobId>::new());
                assert_eq!(
                    view.session_created_jobs(s1),
                    Vec::<symbiote_kernel::CreatedJobSummary>::new()
                );
            }

            fn verify_head_update_complete_cancel_and_replay(
                state: &mut ExecutionState,
                store: &ContextStore<String>,
                seq: &mut u64,
                s1: SessionId,
                s2: SessionId,
                ids: [ContextId; 5],
            ) -> Option<()> {
                let [c_s1_0, c_s1_2, c_s1_3, c_s2_1, c_non_mono] = ids;
                let mut next_ev = || -> Option<EventId> {
                    *seq += 1;
                    EventId::try_new(1, *seq).ok()
                };
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::UpdateSessionContext { session: s1, context_id: c_non_mono },
                        ),
                        store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::SessionContextNotMonotonic {
                        session: s1,
                        head: c_s1_2,
                        supplied: c_non_mono,
                    }))
                );
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(
                                next_ev()?,
                                Command::UpdateSessionContext { session: s1, context_id: c_s1_3 },
                            ),
                            store,
                        )
                        .ok()?,
                );
                assert_eq!(state.view().session_head(s1), Some(c_s1_3));
                assert_eq!(state.view().session_for_context(c_s1_3), Some(s1));
                assert_eq!(state.view().session_head_for_context(c_s1_0), Some((s1, c_s1_3)));
                assert!(state.view().is_session_ready_to_complete(s1));
                assert_eq!(state.view().session_exit_tokens(s1).len(), 1);
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(next_ev()?, Command::CompleteSession { session: s1 }),
                            store,
                        )
                        .ok()?,
                );
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(next_ev()?, Command::CancelSession { session: s1 }),
                        store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::InvalidSessionTransition {
                        session: s1,
                        current: symbiote_kernel::SessionStatus::Completed,
                        target: symbiote_kernel::SessionStatus::Cancelled,
                    }))
                );
                drop(
                    state
                        .apply_with_contexts(
                            Proposal::new(next_ev()?, Command::CancelSession { session: s2 }),
                            store,
                        )
                        .ok()?,
                );
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next_ev()?,
                            Command::UpdateSessionContext { session: s2, context_id: c_s2_1 },
                        ),
                        store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::SessionNotActive {
                        session: s2,
                        status: symbiote_kernel::SessionStatus::Cancelled,
                    }))
                );
                let mut replayed =
                    ExecutionState::replay_with_contexts(state.event_log().accepted(), store)
                        .ok()?;
                for &rid in state.event_log().rejected() {
                    replayed.restore_rejected(rid).ok()?;
                }
                assert_eq!(replayed, *state);
                Some(())
            }

            fn verify_unknown_and_token_mix_rejections(
                state: &mut ExecutionState,
                store: &ContextStore<String>,
                seq: &mut u64,
                s1: SessionId,
                s2: SessionId,
                c_s1_1: ContextId,
                c_s2_1: ContextId,
            ) -> Option<()> {
                let s_unknown = SessionId::const_new::<99>();
                let next = |seq: &mut u64| -> Option<EventId> {
                    *seq += 1;
                    EventId::try_new(1, *seq).ok()
                };
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(next(seq)?, Command::CompleteSession { session: s_unknown }),
                        store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::UnknownSession(s_unknown)))
                );
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(next(seq)?, Command::CancelSession { session: s_unknown }),
                        store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::UnknownSession(s_unknown)))
                );
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(next(seq)?, Command::CompleteSession { session: s1 }),
                        store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::SessionNotReadyToComplete(s1)))
                );
                advance_job_to_success(
                    state,
                    store,
                    seq,
                    JobId::const_new::<1>(),
                    TransitionId::const_new::<1>(),
                    vec![0],
                    c_s1_1,
                )?;
                advance_job_to_success(
                    state,
                    store,
                    seq,
                    JobId::const_new::<2>(),
                    TransitionId::const_new::<1>(),
                    vec![0],
                    c_s2_1,
                )?;
                assert_eq!(
                    state.apply_with_contexts(
                        Proposal::new(
                            next(seq)?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: JobId::const_new::<3>(),
                                transition: TransitionId::const_new::<2>(),
                                selected_indices: vec![0, 1],
                            },
                        ),
                        store,
                    ),
                    Err(Refusal::DomainRejected(KernelError::CrossSessionTokenMix {
                        expected: s1,
                        actual: s2,
                    }))
                );
                Some(())
            }

            #[test]
            fn exercises_multi_session_lifecycle_context_lookup_and_error_paths() {
                let checked = (|| -> Option<()> {
                    let (store, [c_s1_0, c_s1_1, c_s1_2, c_s1_3, c_s2_0, c_s2_1, c_non_mono]) =
                        seed_two_session_store()?;
                    let s1 = SessionId::const_new::<1>();
                    let s2 = SessionId::const_new::<2>();
                    let (mut state, mut seq) = seed_two_started_sessions(&store, c_s1_0, c_s2_0)?;
                    assert_initial_two_session_view(&state, s1, s2, c_s1_0, c_s2_0);
                    verify_unknown_and_token_mix_rejections(
                        &mut state, &store, &mut seq, s1, s2, c_s1_1, c_s2_1,
                    )?;
                    let next = |seq: &mut u64| -> Option<EventId> {
                        *seq += 1;
                        EventId::try_new(1, *seq).ok()
                    };
                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    next(&mut seq)?,
                                    Command::PauseSessionAdmissions { session: s2 },
                                ),
                                &store,
                            )
                            .ok()?,
                    );
                    let guide =
                        symbiote_kernel::SteeringGuidance::try_new("s2-note".to_owned()).ok()?;
                    drop(
                        state
                            .apply_with_contexts(
                                Proposal::new(
                                    next(&mut seq)?,
                                    Command::QueueSessionSteeringGuidance {
                                        session: s2,
                                        guidance: guide.clone(),
                                    },
                                ),
                                &store,
                            )
                            .ok()?,
                    );
                    assert_eq!(state.view().session_pending_guidance(s2), &[guide]);
                    advance_job_to_success(
                        &mut state,
                        &store,
                        &mut seq,
                        JobId::const_new::<3>(),
                        TransitionId::const_new::<2>(),
                        vec![0, 0],
                        c_s1_2,
                    )?;
                    verify_head_update_complete_cancel_and_replay(
                        &mut state,
                        &store,
                        &mut seq,
                        s1,
                        s2,
                        [c_s1_0, c_s1_2, c_s1_3, c_s2_1, c_non_mono],
                    )
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_duplicate_session_completion_and_missing_update_contexts() {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let t1 = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, Some(GuardTag::const_new::<1>()))],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let net = PetriNet::try_new(vec![p1, p2], vec![t1]).ok()?;
                    let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;

                    let mut store: ContextStore<String> = ContextStore::new();
                    let c1 = store.intern(Context::try_new(vec!["s1".to_owned()]).ok()?).ok()?;
                    let c2 = store.intern(Context::try_new(vec!["s2".to_owned()]).ok()?).ok()?;
                    let s1 = SessionId::const_new::<1>();
                    let s2 = SessionId::const_new::<2>();
                    let mut state = ExecutionState::new();
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 1).ok()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: wf.clone(),
                                    initial_context_id: c1,
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            ))
                            .ok()?,
                    );
                    // Start s2 with mismatched GuardTag(2) so s2 has an unmatched guarded token.
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 2).ok()?,
                                Command::StartSession {
                                    session: s2,
                                    workflow: wf,
                                    initial_context_id: c2,
                                    entry_outcome: GuardTag::const_new::<2>(),
                                    run_salt: None,
                                },
                            ))
                            .ok()?,
                    );
                    assert!(!state.view().is_session_drained(s2));
                    assert!(!state.view().is_session_ready_to_complete(s2));
                    assert_eq!(state.view().unmatched_guarded_tokens().len(), 1);

                    // Cancelling s2 hides its unmatched token from active unmatched checks and rejects CompleteSession.
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 3).ok()?,
                                Command::CancelSession { session: s2 },
                            ))
                            .ok()?,
                    );
                    assert_eq!(state.view().unmatched_guarded_tokens().len(), 0);
                    assert!(!state.view().is_session_ready_to_complete(s2));
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 4).ok()?,
                            Command::CompleteSession { session: s2 },
                        )),
                        Err(Refusal::DomainRejected(KernelError::InvalidSessionTransition {
                            session: s2,
                            current: symbiote_kernel::SessionStatus::Cancelled,
                            target: symbiote_kernel::SessionStatus::Completed,
                        }))
                    );

                    // Missing previous head or supplied context in ContextStore rejects UpdateSessionContext.
                    let empty_store: ContextStore<String> = ContextStore::new();
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, 5).ok()?,
                                Command::UpdateSessionContext { session: s1, context_id: c1 },
                            ),
                            &empty_store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::MissingContext(c1)))
                    );
                    let missing_id = ContextId::const_new::<999>();
                    assert_eq!(
                        state.apply_with_contexts(
                            Proposal::new(
                                EventId::try_new(1, 6).ok()?,
                                Command::UpdateSessionContext {
                                    session: s1,
                                    context_id: missing_id
                                },
                            ),
                            &store,
                        ),
                        Err(Refusal::DomainRejected(KernelError::MissingContext(missing_id)))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn session_has_ready_work_tracks_composite_entries_exits_and_pending_splices() {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let child_tr = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let child_net = PetriNet::try_new(vec![p1, p2], vec![child_tr]).ok()?;
                    let child_wf = WorkflowNet::try_new(child_net, p1, p2, Vec::new()).ok()?;
                    let parent_tr = Transition::try_composite(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        child_wf.clone(),
                    )
                    .ok()?;
                    let parent_net = PetriNet::try_new(vec![p1, p2], vec![parent_tr]).ok()?;
                    let parent_wf = WorkflowNet::try_new(parent_net, p1, p2, Vec::new()).ok()?;

                    let s1 = SessionId::const_new::<1>();
                    let s2 = SessionId::const_new::<2>();
                    let c1 = ContextId::const_new::<1>();
                    let g = GuardTag::const_new::<1>();
                    let child_scope = ScopeInstanceId::const_new::<2>();
                    let j1 = JobId::const_new::<1>();
                    let mut state = ExecutionState::new();
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 1).ok()?,
                                Command::StartSession {
                                    session: s1,
                                    workflow: parent_wf,
                                    initial_context_id: c1,
                                    entry_outcome: g,
                                    run_salt: None,
                                },
                            ))
                            .ok()?,
                    );
                    assert!(state.view().session_has_ready_work(s1));
                    assert!(!state.view().session_has_ready_work(s2));

                    // First check ready_composite_entries and ready_composite_exits via child_scope.
                    let steps = [
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope,
                            transition: TransitionId::const_new::<2>(),
                            selected_indices: vec![0],
                            entry_context_id: c1,
                        },
                        Command::CreateJob {
                            scope: child_scope,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                        Command::MarkRunning { job: j1 },
                        Command::ReportSuccess {
                            job: j1,
                            outcome: g,
                            output_context_id: c1,
                            proposed_expansion: None,
                        },
                    ];
                    for (offset, cmd) in steps.into_iter().enumerate() {
                        let seq = u64::try_from(offset + 2).ok()?;
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                    }
                    assert!(state.view().session_has_ready_work(s1));
                    assert!(!state.view().session_has_ready_work(s2));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn session_has_ready_work_tracks_pending_expansions() {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let child_tr = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?;
                    let child_net = PetriNet::try_new(vec![p1, p2], vec![child_tr]).ok()?;
                    let child_wf = WorkflowNet::try_new(child_net, p1, p2, Vec::new()).ok()?;
                    let s1 = SessionId::const_new::<1>();
                    let s2 = SessionId::const_new::<2>();
                    let c1 = ContextId::const_new::<1>();
                    let g = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut exp_state = ExecutionState::new();
                    let exp_steps = [
                        Command::StartSession {
                            session: s1,
                            workflow: child_wf.clone(),
                            initial_context_id: c1,
                            entry_outcome: g,
                            run_salt: None,
                        },
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ];
                    for (offset, cmd) in exp_steps.into_iter().enumerate() {
                        let seq = u64::try_from(offset + 1).ok()?;
                        drop(
                            exp_state
                                .apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd))
                                .ok()?,
                        );
                    }
                    assert!(!exp_state.view().is_session_drained(s1));
                    let rest = [
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                        Command::MarkRunning { job: j1 },
                        Command::ReportSuccess {
                            job: j1,
                            outcome: g,
                            output_context_id: c1,
                            proposed_expansion: Some(child_wf),
                        },
                    ];
                    for (offset, cmd) in rest.into_iter().enumerate() {
                        let seq = u64::try_from(offset + 3).ok()?;
                        drop(
                            exp_state
                                .apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd))
                                .ok()?,
                        );
                    }
                    assert!(exp_state.view().session_has_ready_work(s1));
                    assert!(!exp_state.view().session_has_ready_work(s2));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            fn start_two_sessions_on_wf(
                wf: &WorkflowNet<CapabilityId, GuardTag>,
            ) -> Option<ExecutionState> {
                let mut state = ExecutionState::new();
                let g = GuardTag::const_new::<1>();
                for (seq, sid, cid) in [
                    (1u64, SessionId::const_new::<1>(), ContextId::const_new::<1>()),
                    (2, SessionId::const_new::<2>(), ContextId::const_new::<2>()),
                ] {
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, seq).ok()?,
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
                Some(state)
            }

            fn single_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let tr = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()
            }

            #[test]
            fn rejects_atomic_commands_on_unknown_cancelled_or_cross_session_contexts() {
                let checked = (|| -> Option<()> {
                    let s1 = SessionId::const_new::<1>();
                    let s2 = SessionId::const_new::<2>();
                    let s9 = SessionId::const_new::<9>();
                    let c2 = ContextId::const_new::<2>();
                    let g = GuardTag::const_new::<1>();
                    let mut state = start_two_sessions_on_wf(&single_atomic_wf()?)?;
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 3).ok()?,
                            Command::PauseSessionAdmissions { session: s9 },
                        )),
                        Err(Refusal::DomainRejected(KernelError::UnknownSession(s9)))
                    );
                    let note = symbiote_kernel::SteeringGuidance::try_new("n".to_owned()).ok()?;
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 4).ok()?,
                            Command::QueueSessionSteeringGuidance { session: s9, guidance: note },
                        )),
                        Err(Refusal::DomainRejected(KernelError::UnknownSession(s9)))
                    );
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 5).ok()?,
                            Command::UpdateSessionContext { session: s1, context_id: c2 },
                        )),
                        Err(Refusal::DomainRejected(KernelError::ContextOwnedByAnotherSession {
                            context_id: c2,
                            owner: s2,
                            requester: s1,
                        }))
                    );
                    let j1 = JobId::const_new::<1>();
                    for (seq, cmd) in [
                        (
                            6u64,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ),
                        (
                            7,
                            Command::SubmitJob {
                                job: j1,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ),
                        (8, Command::MarkRunning { job: j1 }),
                    ] {
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                    }
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 9).ok()?,
                            Command::ReportSuccess {
                                job: j1,
                                outcome: g,
                                output_context_id: c2,
                                proposed_expansion: None,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::ContextOwnedByAnotherSession {
                            context_id: c2,
                            owner: s2,
                            requester: s1,
                        }))
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 10).ok()?,
                                Command::CancelSession { session: s2 },
                            ))
                            .ok()?,
                    );
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 11).ok()?,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: JobId::const_new::<2>(),
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::SessionNotActive {
                            session: s2,
                            status: symbiote_kernel::SessionStatus::Cancelled,
                        }))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_composite_commands_on_cancelled_or_cross_session_contexts() {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let comp_tr = Transition::try_composite(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        single_atomic_wf()?,
                    )
                    .ok()?;
                    let comp_wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![comp_tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let s1 = SessionId::const_new::<1>();
                    let s2 = SessionId::const_new::<2>();
                    let c1 = ContextId::const_new::<1>();
                    let c2 = ContextId::const_new::<2>();
                    let mut cstate = start_two_sessions_on_wf(&comp_wf)?;
                    assert_eq!(
                        cstate.apply(Proposal::new(
                            EventId::try_new(1, 3).ok()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: TransitionId::const_new::<2>(),
                                selected_indices: vec![0],
                                entry_context_id: c2,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::ContextOwnedByAnotherSession {
                            context_id: c2,
                            owner: s2,
                            requester: s1,
                        }))
                    );
                    drop(
                        cstate
                            .apply(Proposal::new(
                                EventId::try_new(1, 4).ok()?,
                                Command::CancelSession { session: s1 },
                            ))
                            .ok()?,
                    );
                    assert_eq!(
                        cstate.apply(Proposal::new(
                            EventId::try_new(1, 5).ok()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: TransitionId::const_new::<2>(),
                                selected_indices: vec![0],
                                entry_context_id: c1,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::SessionNotActive {
                            session: s1,
                            status: symbiote_kernel::SessionStatus::Cancelled,
                        }))
                    );
                    assert_eq!(
                        cstate.apply(Proposal::new(
                            EventId::try_new(1, 6).ok()?,
                            Command::RejectCompositeEntry {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: TransitionId::const_new::<2>(),
                                selected_indices: vec![0],
                                reason:
                                    symbiote_kernel::CompositeEntryRejectionReason::InvalidRecord,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::SessionNotActive {
                            session: s1,
                            status: symbiote_kernel::SessionStatus::Cancelled,
                        }))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_retry_job_on_cancelled_session() {
                let checked = (|| -> Option<()> {
                    let s1 = SessionId::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut state = start_two_sessions_on_wf(&single_atomic_wf()?)?;
                    let steps = [
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                        Command::MarkRunning { job: j1 },
                        Command::MarkInDoubt { job: j1 },
                        Command::RecordRetryEvidence {
                            job: j1,
                            evidence: symbiote_kernel::RetrySafetyEvidence::typed_semantics(
                                symbiote_kernel::RetryWitnessId::const_new::<1>(),
                            ),
                        },
                        Command::CancelSession { session: s1 },
                    ];
                    let mut evidence_event = EventId::try_new(1, 3).ok()?;
                    for (idx, cmd) in steps.into_iter().enumerate() {
                        let seq = u64::try_from(idx + 3).ok()?;
                        let ev = EventId::try_new(1, seq).ok()?;
                        if idx == 4 {
                            evidence_event = ev;
                        }
                        drop(state.apply(Proposal::new(ev, cmd)).ok()?);
                    }
                    assert_eq!(
                        state.apply(Proposal::new(
                            EventId::try_new(1, 9).ok()?,
                            Command::RetryJob {
                                superseded: j1,
                                replacement: JobId::const_new::<2>(),
                                evidence_event,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::SessionNotActive {
                            session: s1,
                            status: symbiote_kernel::SessionStatus::Cancelled,
                        }))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_cross_session_token_mix_on_composite_entry_and_rejection() {
                let checked = (|| -> Option<()> {
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let comp_tr = Transition::try_composite(
                        TransitionId::const_new::<2>(),
                        vec![InputPort::dependency(p1, None), InputPort::dependency(p1, None)],
                        vec![p2],
                        single_atomic_wf()?,
                    )
                    .ok()?;
                    let comp_wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![comp_tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                    let s1 = SessionId::const_new::<1>();
                    let s2 = SessionId::const_new::<2>();
                    let mut cstate = start_two_sessions_on_wf(&comp_wf)?;
                    assert_eq!(
                        cstate.apply(Proposal::new(
                            EventId::try_new(1, 3).ok()?,
                            Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                child_scope: ScopeInstanceId::const_new::<2>(),
                                transition: TransitionId::const_new::<2>(),
                                selected_indices: vec![0, 1],
                                entry_context_id: ContextId::const_new::<1>(),
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::CrossSessionTokenMix {
                            expected: s1,
                            actual: s2,
                        }))
                    );
                    assert_eq!(
                        cstate.apply(Proposal::new(
                            EventId::try_new(1, 4).ok()?,
                            Command::RejectCompositeEntry {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: TransitionId::const_new::<2>(),
                                selected_indices: vec![0, 1],
                                reason:
                                    symbiote_kernel::CompositeEntryRejectionReason::InvalidRecord,
                            },
                        )),
                        Err(Refusal::DomainRejected(KernelError::CrossSessionTokenMix {
                            expected: s1,
                            actual: s2,
                        }))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn session_query_helpers_filter_submittable_open_and_admitted_jobs_per_session() {
                let checked = (|| -> Option<()> {
                    let wf = single_atomic_wf()?;
                    let s1 = SessionId::const_new::<1>();
                    let s2 = SessionId::const_new::<2>();
                    let mut state = start_two_sessions_on_wf(&wf)?;
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let tr = TransitionId::const_new::<1>();

                    assert!(state.view().session_has_ready_work(s1));
                    assert!(state.view().session_has_ready_work(s2));
                    assert!(!state.view().session_has_ready_work(SessionId::const_new::<99>()));

                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 3).ok()?,
                                Command::CreateJob {
                                    job: j1,
                                    scope: ROOT_SCOPE_ID,
                                    transition: tr,
                                    selected_indices: vec![0],
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 4).ok()?,
                                Command::CreateJob {
                                    job: j2,
                                    scope: ROOT_SCOPE_ID,
                                    transition: tr,
                                    selected_indices: vec![0],
                                },
                            ))
                            .ok()?,
                    );
                    assert_eq!(state.view().submittable_created_jobs().len(), 2);
                    assert_eq!(state.view().session_created_jobs(s1).len(), 1);
                    assert_eq!(state.view().session_created_jobs(s2).len(), 1);
                    assert_eq!(state.view().session_open_jobs(s1), vec![j1]);
                    assert_eq!(state.view().session_open_jobs(s2), vec![j2]);
                    assert_eq!(state.view().session_admission_count(s1), 0);

                    // Pause s1: only s2's created job remains submittable.
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 5).ok()?,
                                Command::PauseSessionAdmissions { session: s1 },
                            ))
                            .ok()?,
                    );
                    let submittable = state.view().submittable_created_jobs();
                    assert_eq!(submittable.len(), 1);
                    assert_eq!(submittable[0].job_id, j2);

                    // Submit j2 and cancel s1: s2 has 1 admitted job, neither has submittable jobs.
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 6).ok()?,
                                Command::SubmitJob {
                                    job: j2,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ))
                            .ok()?,
                    );
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, 7).ok()?,
                                Command::CancelSession { session: s1 },
                            ))
                            .ok()?,
                    );
                    assert_eq!(state.view().submittable_created_jobs(), Vec::new());
                    assert_eq!(state.view().session_admission_count(s2), 1);
                    assert_eq!(state.view().session_admission_count(s1), 0);
                    assert!(!state.view().session_has_ready_work(s1));
                    assert!(!state.view().session_has_ready_work(s2));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod ready_atomic_transitions {
            use super::*;

            fn shared_place_backtrack_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let p_entry = PlaceId::const_new::<1>();
                let p_shared = PlaceId::const_new::<2>();
                let p_b1 = PlaceId::const_new::<3>();
                let p_b2 = PlaceId::const_new::<4>();
                let p_exit = PlaceId::const_new::<5>();
                let cap = CapabilityId::const_new::<1>();
                let dep = InputPort::dependency;
                let tr = |id, ins, outs| Transition::try_atomic(id, ins, outs, cap).ok();
                let net = PetriNet::try_new(
                    vec![p_entry, p_shared, p_b1, p_b2, p_exit],
                    vec![
                        tr(
                            TransitionId::const_new::<1>(),
                            vec![dep(p_entry, None)],
                            vec![p_b1, p_b2],
                        )?,
                        tr(TransitionId::const_new::<2>(), vec![dep(p_b1, None)], vec![p_shared])?,
                        tr(TransitionId::const_new::<3>(), vec![dep(p_b2, None)], vec![p_shared])?,
                        tr(
                            TransitionId::const_new::<4>(),
                            vec![
                                dep(p_shared, None),
                                InputPort::control(p_shared, Some(GuardTag::const_new::<2>())),
                            ],
                            vec![p_exit],
                        )?,
                    ],
                )
                .ok()?;
                WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok()
            }

            #[test]
            fn ready_transition_matching_backtracks_across_shared_place_ports() {
                let checked = (|| -> Option<()> {
                    let g1 = GuardTag::const_new::<1>();
                    let g2 = GuardTag::const_new::<2>();
                    let ctx = ContextId::const_new::<1>();
                    let wf = shared_place_backtrack_workflow()?;

                    // Token 0 on p_shared has G2 (matches both ports); token 1 has G1 (only port 0).
                    let mut state = ExecutionState::new();
                    let mut seq = 1u64;
                    let mut apply = |cmd: Command| -> Option<()> {
                        let eid = EventId::try_new(1, seq).ok()?;
                        seq += 1;
                        drop(state.apply(Proposal::new(eid, cmd)).ok()?);
                        Some(())
                    };
                    apply(Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ctx,
                        entry_outcome: g1,
                        run_salt: None,
                    })?;
                    for (job, tr, outcome) in [
                        (JobId::const_new::<1>(), TransitionId::const_new::<1>(), g1),
                        (JobId::const_new::<2>(), TransitionId::const_new::<2>(), g2),
                        (JobId::const_new::<3>(), TransitionId::const_new::<3>(), g1),
                    ] {
                        apply(Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job,
                            transition: tr,
                            selected_indices: vec![0],
                        })?;
                        apply(Command::SubmitJob {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        })?;
                        apply(Command::MarkRunning { job })?;
                        apply(Command::ReportSuccess {
                            job,
                            outcome,
                            output_context_id: ctx,
                            proposed_expansion: None,
                        })?;
                    }

                    let ready = state.view().ready_atomic_transitions();
                    assert_eq!(ready.len(), 1);
                    assert_eq!(ready[0].transition, TransitionId::const_new::<4>());
                    assert_eq!(ready[0].selected_indices, vec![1, 0]);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            fn twenty_token_overflow_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
                let [p_entry, p_exit, p_q, p_q_guarded, p_term, p_term_guarded] = [
                    PlaceId::const_new::<1>(),
                    PlaceId::const_new::<2>(),
                    PlaceId::const_new::<3>(),
                    PlaceId::const_new::<4>(),
                    PlaceId::const_new::<5>(),
                    PlaceId::const_new::<6>(),
                ];
                let cap = CapabilityId::const_new::<1>();
                let g2 = GuardTag::const_new::<2>();
                let mut fork_outputs = vec![p_exit];
                fork_outputs.extend(std::iter::repeat_n(p_q, 20));
                fork_outputs.extend(std::iter::repeat_n(p_q_guarded, 20));
                let mut guarded_miss = vec![InputPort::dependency(p_q_guarded, None); 19];
                guarded_miss.push(InputPort::control(p_q_guarded, Some(g2)));
                let net = PetriNet::try_new(
                    vec![p_entry, p_exit, p_q, p_q_guarded, p_term, p_term_guarded],
                    vec![
                        Transition::try_atomic(
                            TransitionId::const_new::<1>(),
                            vec![InputPort::dependency(p_entry, None)],
                            fork_outputs,
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            TransitionId::const_new::<2>(),
                            vec![InputPort::dependency(p_q, None); 21],
                            vec![p_term],
                            cap,
                        )
                        .ok()?,
                        Transition::try_atomic(
                            TransitionId::const_new::<3>(),
                            guarded_miss,
                            vec![p_term_guarded],
                            cap,
                        )
                        .ok()?,
                    ],
                )
                .ok()?;
                WorkflowNet::try_new(net, p_entry, p_exit, vec![p_term, p_term_guarded]).ok()
            }

            #[test]
            fn ready_transition_matching_rejects_twenty_tokens_for_twenty_one_or_mismatched_ports()
            {
                let p_q = PlaceId::const_new::<3>();
                let g1 = GuardTag::const_new::<1>();
                let ctx = ContextId::const_new::<1>();
                let checked = (|| -> Option<()> {
                    let wf = twenty_token_overflow_wf()?;
                    let mut state = ExecutionState::new();
                    let job = JobId::const_new::<1>();
                    for (seq, cmd) in [
                        (
                            1u64,
                            Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ctx,
                                entry_outcome: g1,
                                run_salt: None,
                            },
                        ),
                        (
                            2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ),
                        (
                            3,
                            Command::SubmitJob {
                                job,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ),
                        (4, Command::MarkRunning { job }),
                        (
                            5,
                            Command::ReportSuccess {
                                job,
                                outcome: g1,
                                output_context_id: ctx,
                                proposed_expansion: None,
                            },
                        ),
                    ] {
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                    }
                    let view = state.view();
                    assert_eq!(view.ready_atomic_transitions(), Vec::new());
                    assert_eq!(view.scope_rollup().len(), 1);
                    assert_eq!(
                        view.scope_marking(ROOT_SCOPE_ID).map(|m| m.count_at(p_q)),
                        Some(20)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }
}
