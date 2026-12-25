use proptest::prelude::*;
use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::{Context, ContextStore, EffectiveInput, MAX_CONTEXT_ITEMS};
use symbiote_event_log::Refusal;
use symbiote_kernel::{
    CapabilityId, Fact, FailureKind, INITIAL_REVISION_ID, JobId, KernelError, ROOT_SCOPE_ID,
    ScopeDrainState, ScopeInstanceId, ScopeOutputState, ScopeRollup, SessionId,
};
use symbiote_petri::{GuardTag, MAX_PLACES, MAX_TRANSITIONS, TransitionId};
use symbiote_runtime::{
    CancelSignal, Coordinator, DeterministicEnv, DispatchedJob, EventId, JobDeadlineTarget,
    JobReportCursor, JobReportSeq, RuntimeError, SessionBinding, SessionOriginDigest, TickKind,
    TickOutcome, WorkerJobOwnership, WorkerPort as _, WorkerReport, WorkerRetentionState,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{
    AdversarialLoopWorker, BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
    BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario, CAP_BND_LOOP_CANCEL_VICTIM,
    CAP_BND_LOOP_CHILD_SIDE, CAP_BND_LOOP_INIT, LoopInFlight, LoopJobPhase, SpliceCeilingKind,
    assert_cancel_refused, run_boundary_composite_overflow_scenario,
    run_boundary_context_join_scenario, run_boundary_loop_retry_scenario,
    run_boundary_splice_race_scenario, step_loop_worker_or_halt, summarize_loop_facts,
    validate_cancel_refusal, validate_composite_overflow_rollup, validate_exact_max_context_items,
    validate_loop_retry_rollup, validate_owned_in_doubt_retry_probe,
    validate_splice_ceiling_bounds,
};
use crate::fault::{FaultProfile, Percent};
use crate::oracle::OracleError;
use crate::rng::SimSeed;
use crate::scenario::SimError;
use crate::store::FaultyEventLogStore;

mod boundary_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn reproduces_identical_boundary_reports_for_any_seed(seed in any::<u64>()) {
            let s = SimSeed(seed);
            let p = FaultProfile::chaos();

            let a1 = BoundarySpliceRaceScenario::default()
                .with_confluence_trials(2)
                .run(SpliceCeilingKind::MaxPlaces, s, p);
            let a2 = BoundarySpliceRaceScenario::new()
                .with_confluence_trials(2)
                .run(SpliceCeilingKind::MaxPlaces, s, p);
            prop_assert_eq!(&a1, &a2);
            prop_assert!(a1.is_ok());

            let mt = run_boundary_splice_race_scenario(SpliceCeilingKind::MaxTransitions, seed, p);
            prop_assert!(mt.is_ok());
            if let Ok(rep) = mt {
                prop_assert_eq!(rep.final_transition_count, MAX_TRANSITIONS);
            }
            let sp_zero = BoundarySpliceRaceScenario::new().with_confluence_trials(0).run(
                SpliceCeilingKind::MaxPlaces,
                s,
                FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() },
            );
            prop_assert_eq!(sp_zero.map(|r| r.confluence_trials_passed), Ok(0));
            prop_assert_eq!(
                BoundarySpliceRaceScenario::new().with_max_ticks(1).run(
                    SpliceCeilingKind::MaxPlaces,
                    s,
                    FaultProfile::clean(),
                ),
                Err(SimError::TickBudgetExceeded { limit: 1 })
            );

            let b1 = BoundaryLoopAndRetryChaosScenario::default()
                .with_confluence_trials(2)
                .run(s, p);
            let b2 = run_boundary_loop_retry_scenario(seed, p);
            prop_assert!(b1.is_ok());
            prop_assert!(b2.is_ok());
            if let (Ok(r1), Ok(r2)) = (&b1, &b2) {
                prop_assert_eq!(r1.loop_iterations, r2.loop_iterations);
                prop_assert_eq!(r1.splices_admitted, r2.splices_admitted);
            }
            let lp_zero = BoundaryLoopAndRetryChaosScenario::new().with_confluence_trials(0).run(
                s,
                FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() },
            );
            prop_assert_eq!(lp_zero.map(|r| r.confluence_trials_passed), Ok(0));
            prop_assert_eq!(
                BoundaryLoopAndRetryChaosScenario::new()
                    .with_max_ticks(1)
                    .run(s, FaultProfile::clean()),
                Err(SimError::TickBudgetExceeded { limit: 1 })
            );

            let c1 = BoundaryContextJoinScenario::default()
                .with_confluence_trials(2)
                .run(s, p);
            let c2 = run_boundary_context_join_scenario(seed, p);
            prop_assert_eq!(c1.map(|rep| rep.final_context_len), Ok(MAX_CONTEXT_ITEMS));
            prop_assert_eq!(c2.map(|rep| rep.final_context_len), Ok(MAX_CONTEXT_ITEMS));
            let cj_zero = BoundaryContextJoinScenario::new().with_confluence_trials(0).run(
                s,
                FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() },
            );
            prop_assert_eq!(cj_zero.map(|r| r.confluence_trials_passed), Ok(0));
            prop_assert_eq!(
                BoundaryContextJoinScenario::new()
                    .with_max_ticks(1)
                    .run(s, FaultProfile::clean()),
                Err(SimError::TickBudgetExceeded { limit: 1 })
            );

            let d1 = BoundaryCompositeOverflowScenario::default()
                .with_confluence_trials(2)
                .run(s, p);
            let d2 = run_boundary_composite_overflow_scenario(seed, p);
            prop_assert_eq!(d1.map(|rep| rep.composite_entry_rejections), Ok(2));
            prop_assert_eq!(d2.map(|rep| rep.composite_entry_rejections), Ok(2));
            let ov_zero = BoundaryCompositeOverflowScenario::new().with_confluence_trials(0).run(
                s,
                FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() },
            );
            prop_assert_eq!(ov_zero.map(|r| r.confluence_trials_passed), Ok(0));
            prop_assert_eq!(
                BoundaryCompositeOverflowScenario::new()
                    .with_max_ticks(1)
                    .run(s, FaultProfile::clean()),
                Err(SimError::TickBudgetExceeded { limit: 1 })
            );
        }

        #[test]
        fn boundary_validators_and_adversarial_loop_worker_enforce_contracts(seed in any::<u64>()) {
            // Splice ceiling, max context items, loop retry, and composite overflow validators.
            prop_assert_eq!(validate_splice_ceiling_bounds(MAX_PLACES, MAX_TRANSITIONS), Ok(()));
            prop_assert_eq!(
                validate_splice_ceiling_bounds(MAX_PLACES + 1, MAX_TRANSITIONS),
                Err(SimError::Oracle(OracleError::StateMismatch {
                    field: "splice_ceiling_bounds",
                }))
            );
            prop_assert_eq!(
                validate_splice_ceiling_bounds(MAX_PLACES, MAX_TRANSITIONS + 1),
                Err(SimError::Oracle(OracleError::StateMismatch {
                    field: "splice_ceiling_bounds",
                }))
            );
            prop_assert_eq!(validate_exact_max_context_items(MAX_CONTEXT_ITEMS), Ok(()));
            prop_assert_eq!(
                validate_exact_max_context_items(MAX_CONTEXT_ITEMS - 1),
                Err(SimError::Oracle(OracleError::StateMismatch {
                    field: "exact_max_context_items",
                }))
            );

            let good_rollup = ScopeRollup {
                scope_id: ROOT_SCOPE_ID,
                parent: None,
                session_id: None,
                revision: INITIAL_REVISION_ID,
                open_jobs: 0,
                completed_jobs: 0,
                output_state: ScopeOutputState::Returned,
                drain_state: ScopeDrainState::Drained,
            };
            prop_assert_eq!(validate_loop_retry_rollup(&[good_rollup; 5]), Ok(()));
            prop_assert!(validate_loop_retry_rollup(&[good_rollup; 4]).is_err());
            let mut bad_out = [good_rollup; 5];
            bad_out[0].output_state = ScopeOutputState::Pending;
            prop_assert!(validate_loop_retry_rollup(&bad_out).is_err());
            let mut bad_drain = [good_rollup; 5];
            bad_drain[0].drain_state = ScopeDrainState::Active;
            prop_assert!(validate_loop_retry_rollup(&bad_drain).is_err());
            let mut bad_open = [good_rollup; 5];
            bad_open[0].open_jobs = 1;
            prop_assert!(validate_loop_retry_rollup(&bad_open).is_err());

            let child_rollup = ScopeRollup {
                scope_id: ScopeInstanceId::const_new::<2>(),
                parent: Some(ROOT_SCOPE_ID),
                ..good_rollup
            };
            prop_assert_eq!(validate_composite_overflow_rollup(&[good_rollup, child_rollup]), Ok(()));
            prop_assert!(validate_composite_overflow_rollup(&[good_rollup]).is_err());
            prop_assert!(validate_composite_overflow_rollup(&[child_rollup, good_rollup]).is_err());
            let mut bad_child = child_rollup;
            bad_child.open_jobs = 1;
            prop_assert!(validate_composite_overflow_rollup(&[good_rollup, bad_child]).is_err());

            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let j4 = JobId::const_new::<4>();
            prop_assert_eq!(
                validate_owned_in_doubt_retry_probe(
                    true,
                    j1,
                    &Err(RuntimeError::WorkerStillOwnsJob(j1)),
                ),
                Ok(())
            );
            prop_assert!(
                validate_owned_in_doubt_retry_probe(
                    false,
                    j1,
                    &Err(RuntimeError::WorkerStillOwnsJob(j1)),
                )
                .is_err()
            );
            prop_assert!(
                validate_owned_in_doubt_retry_probe(
                    true,
                    j1,
                    &Err(RuntimeError::EventLogCapacityExceeded),
                )
                .is_err()
            );
            prop_assert_eq!(
                validate_cancel_refusal(&Refusal::DomainRejected(
                    KernelError::CancelAlreadyRequested(j1)
                )),
                Ok(())
            );
            prop_assert!(
                validate_cancel_refusal(&Refusal::DomainRejected(KernelError::UnknownJob(j1)))
                    .is_err()
            );
            let unacked_timeout =
                Fact::JobFailed { job: j1, reason: FailureKind::TimedOut, causes: Vec::new() };
            prop_assert!(!summarize_loop_facts(&[(1, &unacked_timeout)]).cancel_observed_timeout_verified);

            // AdversarialLoopWorker contract, retention fields, cancel phases, and WorkerPort methods.
            let mk_job = |job_id: JobId, scope: ScopeInstanceId, cap: CapabilityId| DispatchedJob {
                job_id,
                scope,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(cap, Context::default()),
                deadline_epoch_ms: None,
            };
            let mut worker = AdversarialLoopWorker::new(SimSeed(seed), FaultProfile::clean());
            prop_assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
            prop_assert_eq!(worker.poll_report(), None);
            prop_assert_eq!(worker.poll_sequenced_report(), None);
            prop_assert_eq!(worker.unacknowledged_report_seq(), None);
            let target = JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
            };
            prop_assert_eq!(worker.next_job_deadline(target), None);
            prop_assert_eq!(worker.current_epoch_millis(), None);
            prop_assert_eq!(worker.session_binding(), None);
            let binding = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"loop-worker"),
            );
            let empty_ctx = Context::default();
            prop_assert_eq!(worker.verify_session_binding(binding), Ok(()));
            prop_assert_eq!(worker.bind_session(binding), Ok(()));
            prop_assert_eq!(worker.session_initial_context(), None);
            prop_assert_eq!(worker.verify_session_binding_with_context(binding, &empty_ctx), Ok(()));
            prop_assert_eq!(worker.bind_session_with_context(binding, &empty_ctx), Ok(()));
            worker.restore_job_report_cursor(
                j1,
                JobReportCursor::Next(JobReportSeq::const_new::<1>()),
            );
            worker.deliver_steering_guidance(j1, &[]);
            worker.send_cancel(j1, CancelSignal::FenceRetired);

            if let Ok(cancel_event) = EventId::try_new(1, 1) {
                prop_assert_eq!(
                    worker.dispatch(mk_job(j1, ROOT_SCOPE_ID, CAP_BND_LOOP_CHILD_SIDE)),
                    Ok(())
                );
                worker.send_cancel(j1, CancelSignal::Requested(cancel_event));
                worker.step_delivery();
                let polled = worker.poll_durable_report();
                let is_started = matches!(polled, Some(WorkerReport::Started { job }) if job == j1);
                prop_assert!(is_started);
                prop_assert_eq!(worker.poll_durable_report(), polled.clone());
                prop_assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                worker.acknowledge_report(j2);
                prop_assert_eq!(worker.poll_report(), polled);

                worker.in_flight.push(LoopInFlight {
                    job: mk_job(j2, ROOT_SCOPE_ID, CAP_BND_LOOP_INIT),
                    phase: LoopJobPhase::InDoubt { will_retry: false },
                });
                worker.in_flight.push(LoopInFlight {
                    job: mk_job(j3, ROOT_SCOPE_ID, CAP_BND_LOOP_INIT),
                    phase: LoopJobPhase::InDoubt { will_retry: true },
                });
                worker.in_flight.push(LoopInFlight {
                    job: mk_job(j4, ROOT_SCOPE_ID, CAP_BND_LOOP_INIT),
                    phase: LoopJobPhase::InDoubt { will_retry: true },
                });
                worker.in_flight.push(LoopInFlight {
                    job: mk_job(JobId::const_new::<6>(), ROOT_SCOPE_ID, CAP_BND_LOOP_CANCEL_VICTIM),
                    phase: LoopJobPhase::Running,
                });
                worker.send_cancel(j2, CancelSignal::Requested(cancel_event));
                let _ = worker.cancel_requested_jobs.insert(j3, cancel_event);
                worker.send_cancel(j4, CancelSignal::Requested(cancel_event));
                prop_assert_eq!(
                    worker.in_flight.get(worker.in_flight.len().saturating_sub(2)).map(|e| &e.phase),
                    Some(&LoopJobPhase::InDoubt { will_retry: false })
                );
                worker.step_delivery();
                prop_assert_eq!(worker.job_ownership(j2), WorkerJobOwnership::Owned);
                prop_assert_eq!(worker.job_ownership(JobId::const_new::<6>()), WorkerJobOwnership::Owned);

                let side = mk_job(
                    JobId::const_new::<5>(),
                    ScopeInstanceId::const_new::<2>(),
                    CAP_BND_LOOP_CHILD_SIDE,
                );
                let first_s = worker.build_success(&side);
                let second_s = worker.build_success(&side);
                let first_has_exp = matches!(first_s, WorkerReport::Succeeded { expansion: Some(_), .. });
                let second_no_exp = matches!(second_s, WorkerReport::Succeeded { expansion: None, .. });
                prop_assert!(first_has_exp);
                prop_assert!(second_no_exp);

                // Exercise every retention_state branch individually.
                let mut by_retry = AdversarialLoopWorker::new(SimSeed(seed), FaultProfile::clean());
                let _ = by_retry.retry_counts.insert((ROOT_SCOPE_ID, TransitionId::const_new::<1>()), 1);
                prop_assert_eq!(by_retry.retention_state(), WorkerRetentionState::RetainingWork);
                let mut by_forced = AdversarialLoopWorker::new(SimSeed(seed), FaultProfile::clean());
                by_forced.forced_chain_done = true;
                prop_assert_eq!(by_forced.retention_state(), WorkerRetentionState::RetainingWork);
                let mut by_splices = AdversarialLoopWorker::new(SimSeed(seed), FaultProfile::clean());
                let _ = by_splices.child_splices_done.insert(ROOT_SCOPE_ID);
                prop_assert_eq!(by_splices.retention_state(), WorkerRetentionState::RetainingWork);
                let mut by_cancels = AdversarialLoopWorker::new(SimSeed(seed), FaultProfile::clean());
                let _ = by_cancels.cancel_requested_jobs.insert(j1, cancel_event);
                prop_assert_eq!(by_cancels.retention_state(), WorkerRetentionState::RetainingWork);
            }

            // step_loop_worker_or_halt error path + assert_cancel_refused error & acceptance paths.
            let cap = Capacity::const_new::<2>();
            let mk_coord = |pct: Percent| {
                Coordinator::new(
                    FaultyEventLogStore::new(SimSeed(seed), pct),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    AdversarialLoopWorker::new(SimSeed(seed), FaultProfile::clean()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(cap, CausalFifoRanker),
                    ContextStore::new(),
                )
            };
            let mut empty_coord = mk_coord(Percent::ZERO);
            prop_assert_eq!(
                step_loop_worker_or_halt(&mut empty_coord, TickKind::Idle),
                Err(SimError::SessionDidNotComplete(TickKind::Idle))
            );
            let mut refused_count = 0usize;
            let mut store_faults = 0usize;
            prop_assert!(
                assert_cancel_refused(&mut empty_coord, j1, cap, &mut refused_count, &mut store_faults)
                    .is_err()
            );
            // Non-refusal OracleError (CapacityExceeded during store-fault retry) propagates directly.
            if let Ok(fork_wf) = symbiote_atlas::fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            ) {
                let mut coord_cap = Coordinator::new(
                    FaultyEventLogStore::new(SimSeed(seed), Percent::HUNDRED)
                        .with_max_consecutive_faults(1),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    AdversarialLoopWorker::new(SimSeed(seed), FaultProfile::clean()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                while coord_cap
                    .start_session(
                        SessionId::const_new::<1>(),
                        fork_wf.clone(),
                        sim_context!("g"),
                        GuardTag::const_new::<1>(),
                    )
                    .is_err()
                {}
                for _ in 0..64 {
                    if coord_cap.view().admission_count() >= 2 {
                        break;
                    }
                    match coord_cap.tick() {
                        Ok(TickOutcome::Blocked(_) | TickOutcome::Idle) => {
                            coord_cap.worker_mut().step_delivery();
                        }
                        Ok(TickOutcome::Completed(_) | TickOutcome::Stuck(_)) => break,
                        Ok(_) | Err(_) => {}
                    }
                }
                let cap_err = assert_cancel_refused(
                    &mut coord_cap,
                    JobId::const_new::<999>(),
                    Capacity::const_new::<1>(),
                    &mut refused_count,
                    &mut store_faults,
                );
                let is_cap_exceeded = matches!(
                    cap_err,
                    Err(SimError::Oracle(OracleError::CapacityExceeded { .. }))
                );
                prop_assert!(is_cap_exceeded);
            }

            // Unexpected acceptance on an active Submitted job.
            if let Some(wf) = BoundaryLoopAndRetryChaosScenario::build_workflow() {
                let mut coord = mk_coord(Percent::ZERO);
                drop(coord.start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    sim_context!("goal"),
                    GuardTag::const_new::<1>(),
                ));
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.tick().is_ok());
                prop_assert_eq!(
                    assert_cancel_refused(&mut coord, j1, cap, &mut refused_count, &mut store_faults),
                    Err(SimError::Oracle(OracleError::StateMismatch {
                        field: "invalid_cancel_unexpectedly_accepted",
                    }))
                );
            }
        }
    }
}
