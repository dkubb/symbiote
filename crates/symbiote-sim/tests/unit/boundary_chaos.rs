use symbiote_context::{Context, ContextStore, EffectiveInput, MAX_CONTEXT_ITEMS};
use symbiote_event_log::Refusal;
use symbiote_kernel::{
    Fact, FailureKind, INITIAL_REVISION_ID, JobId, KernelError, ROOT_SCOPE_ID, ScopeDrainState,
    ScopeInstanceId, ScopeOutputState, ScopeRollup, SpliceRejectionReason,
};
use symbiote_petri::{MAX_PLACES, MAX_TRANSITIONS, TransitionId};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, RuntimeError, TickKind, WorkerJobOwnership,
    WorkerPort, WorkerReport, WorkerRetentionState,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{
    AdversarialLoopWorker, BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
    BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario, CAP_BND_LOOP_CHILD_SIDE,
    CAP_BND_LOOP_INIT, EXPECTED_COMPOSITE_OVERFLOW_CONTEXT, LoopInFlight, LoopJobPhase,
    SpliceCeilingKind, assert_cancel_refused, run_boundary_composite_overflow_scenario,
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

mod boundary_splice_race_scenario {
    use super::*;

    #[test]
    fn max_places_race_rejects_overflow_and_admits_smaller_followup_splice() {
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        for seed in 1u64..=12 {
            let res = run_boundary_splice_race_scenario(
                SpliceCeilingKind::MaxPlaces,
                seed,
                FaultProfile::chaos(),
            );
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.splices_rejected, 1);
                    assert_eq!(
                        rep.rejection_reasons,
                        vec![SpliceRejectionReason::PlaceLimitExceeded]
                    );
                    assert!(rep.final_place_count <= MAX_PLACES);
                    assert!(rep.final_place_count >= MAX_PLACES - 8);
                    assert_eq!(
                        rep.final_context_items,
                        vec![
                            "goal", "start", "wait-1", "wait-2", "small-c", "small", "small",
                            "small", "small", "small", "small", "small", "small"
                        ]
                    );
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
    }

    #[test]
    fn max_transitions_race_rejects_overflow_and_hits_exact_transition_ceiling() {
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        for seed in 1u64..=12 {
            let res = run_boundary_splice_race_scenario(
                SpliceCeilingKind::MaxTransitions,
                seed,
                FaultProfile::chaos(),
            );
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.splices_rejected, 1);
                    assert_eq!(
                        rep.rejection_reasons,
                        vec![SpliceRejectionReason::TransitionLimitExceeded]
                    );
                    assert_eq!(rep.final_transition_count, MAX_TRANSITIONS);
                    assert_eq!(
                        rep.final_context_items,
                        vec!["goal", "start", "wait-1", "wait-2", "small-c", "small", "small"]
                    );
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
    }

    #[test]
    fn default_zero_confluence_tick_budget_and_ceiling_bounds_validator() {
        let scenario = BoundarySpliceRaceScenario::default();
        assert_eq!(scenario, BoundarySpliceRaceScenario::new());

        let zero_conf = scenario.with_confluence_trials(0).run(
            SpliceCeilingKind::MaxPlaces,
            SimSeed(1),
            FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() },
        );
        assert_eq!(zero_conf.map(|rep| rep.confluence_trials_passed), Ok(0));

        let budgeted = scenario.with_max_ticks(1).run(
            SpliceCeilingKind::MaxPlaces,
            SimSeed(1),
            FaultProfile::clean(),
        );
        assert_eq!(budgeted, Err(SimError::TickBudgetExceeded { limit: 1 }));

        assert_eq!(validate_splice_ceiling_bounds(MAX_PLACES, MAX_TRANSITIONS), Ok(()));
        assert_eq!(
            validate_splice_ceiling_bounds(MAX_PLACES + 1, MAX_TRANSITIONS),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "splice_ceiling_bounds" }))
        );
        assert_eq!(
            validate_splice_ceiling_bounds(MAX_PLACES, MAX_TRANSITIONS + 1),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "splice_ceiling_bounds" }))
        );
    }
}

mod boundary_loop_and_retry_chaos_scenario {
    use super::*;

    fn dispatched_job(
        job_id: u64,
        scope: ScopeInstanceId,
        capability: symbiote_kernel::CapabilityId,
    ) -> DispatchedJob<String> {
        let res = JobId::try_from_u64(job_id);
        assert!(res.is_some(), "invalid test JobId({job_id})");
        DispatchedJob {
            job_id: res.unwrap_or(JobId::const_new::<1>()),
            scope,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(capability, Context::default()),
            deadline_epoch_ms: None,
        }
    }

    #[test]
    fn cyclic_workflow_runs_four_iterations_length_4_retry_chain_and_all_phase_cancels() {
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        for seed in 1u64..=12 {
            let res = run_boundary_loop_retry_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.loop_iterations, 4);
                    assert_eq!(rep.splices_admitted, 4);
                    assert!(rep.max_retry_chain_len >= 4);
                    assert!(rep.invalid_cancels_refused >= 4);
                    assert!(rep.cancel_observed_timeout_verified);
                    assert!(rep.max_causal_depth >= 40);
                    assert_eq!(rep.scope_rollup.len(), 5);
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
    }

    #[test]
    fn default_zero_confluence_tick_budget_and_loop_validators() {
        let scenario = BoundaryLoopAndRetryChaosScenario::default();
        assert_eq!(scenario, BoundaryLoopAndRetryChaosScenario::new());

        let zero_conf = scenario.with_confluence_trials(0).run(
            SimSeed(1),
            FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() },
        );
        assert_eq!(zero_conf.map(|rep| rep.confluence_trials_passed), Ok(0));

        let budgeted = scenario.with_max_ticks(1).run(SimSeed(1), FaultProfile::clean());
        assert_eq!(budgeted, Err(SimError::TickBudgetExceeded { limit: 1 }));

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
        assert_eq!(validate_loop_retry_rollup(&[good_rollup; 5]), Ok(()));
        assert_eq!(
            validate_loop_retry_rollup(&[good_rollup; 4]),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "loop_retry_rollup" }))
        );
        let mut bad_output = [good_rollup; 5];
        bad_output[0].output_state = ScopeOutputState::Pending;
        assert_eq!(
            validate_loop_retry_rollup(&bad_output),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "loop_retry_rollup" }))
        );
        let mut bad_drain = [good_rollup; 5];
        bad_drain[0].drain_state = ScopeDrainState::Active;
        assert_eq!(
            validate_loop_retry_rollup(&bad_drain),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "loop_retry_rollup" }))
        );
        let mut bad_open = [good_rollup; 5];
        bad_open[0].open_jobs = 1;
        assert_eq!(
            validate_loop_retry_rollup(&bad_open),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "loop_retry_rollup" }))
        );

        let j1 = JobId::const_new::<1>();
        assert_eq!(
            validate_owned_in_doubt_retry_probe(
                true,
                j1,
                &Err(RuntimeError::WorkerStillOwnsJob(j1))
            ),
            Ok(())
        );
        assert_eq!(
            validate_owned_in_doubt_retry_probe(
                false,
                j1,
                &Err(RuntimeError::WorkerStillOwnsJob(j1)),
            ),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "owned_in_doubt_forbids_retry_evidence",
            }))
        );
        assert_eq!(
            validate_owned_in_doubt_retry_probe(
                true,
                j1,
                &Err(RuntimeError::EventLogCapacityExceeded)
            ),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "owned_in_doubt_forbids_retry_evidence",
            }))
        );

        assert_eq!(
            validate_cancel_refusal(&Refusal::DomainRejected(KernelError::CancelAlreadyRequested(
                j1
            ))),
            Ok(())
        );
        assert_eq!(
            validate_cancel_refusal(&Refusal::DomainRejected(KernelError::UnknownJob(j1))),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "unexpected_cancel_refusal",
            }))
        );

        let unacked_timeout =
            Fact::JobFailed { job: j1, reason: FailureKind::TimedOut, causes: Vec::new() };
        let summary = summarize_loop_facts(&[(1, &unacked_timeout)]);
        assert!(!summary.cancel_observed_timeout_verified);
    }

    #[test]
    fn adversarial_loop_worker_covers_cancel_polling_ownership_and_retention_paths() {
        let mut worker = AdversarialLoopWorker::new(SimSeed(7), FaultProfile::clean());
        assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
        assert_eq!(worker.poll_report(), None);

        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let j4 = JobId::const_new::<4>();

        let cancel_res = symbiote_runtime::EventId::try_new(1, 1);
        assert!(cancel_res.is_ok());
        let Ok(cancel_event) = cancel_res else {
            return;
        };

        // Test cancel requested prior to Dispatched -> CancelTimedOut, and InDoubt { will_retry: true } -> InDoubt { will_retry: false }.
        assert_eq!(
            worker.dispatch(dispatched_job(1, ROOT_SCOPE_ID, CAP_BND_LOOP_CHILD_SIDE)),
            Ok(())
        );
        worker.send_cancel(j1, symbiote_runtime::CancelSignal::Requested(cancel_event));
        worker.step_delivery();
        let polled = worker.poll_durable_report();
        assert!(matches!(polled, Some(WorkerReport::Started { job }) if job == j1));
        assert_eq!(worker.poll_durable_report(), polled);
        assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
        worker.acknowledge_report(j2);
        assert_eq!(worker.poll_report(), polled);

        // Cover InDoubt { will_retry: false } and { will_retry: true } when cancel was requested.
        worker.in_flight.push(LoopInFlight {
            job: dispatched_job(2, ROOT_SCOPE_ID, CAP_BND_LOOP_INIT),
            phase: LoopJobPhase::InDoubt { will_retry: false },
        });
        worker.in_flight.push(LoopInFlight {
            job: dispatched_job(3, ROOT_SCOPE_ID, CAP_BND_LOOP_INIT),
            phase: LoopJobPhase::InDoubt { will_retry: true },
        });
        worker.in_flight.push(LoopInFlight {
            job: dispatched_job(4, ROOT_SCOPE_ID, CAP_BND_LOOP_INIT),
            phase: LoopJobPhase::InDoubt { will_retry: true },
        });
        worker.send_cancel(j2, symbiote_runtime::CancelSignal::Requested(cancel_event));
        let _ = worker.cancel_requested_jobs.insert(j3, cancel_event);
        worker.send_cancel(j4, symbiote_runtime::CancelSignal::Requested(cancel_event));
        assert_eq!(
            worker.in_flight.last().map(|e| &e.phase),
            Some(&LoopJobPhase::InDoubt { will_retry: false })
        );
        worker.step_delivery();
        assert_eq!(worker.job_ownership(j2), WorkerJobOwnership::Owned);

        // Second build_success for same scope on CAP_BND_LOOP_CHILD_SIDE omits expansion.
        let side = dispatched_job(5, ScopeInstanceId::const_new::<2>(), CAP_BND_LOOP_CHILD_SIDE);
        let first = worker.build_success(&side);
        let second = worker.build_success(&side);
        assert!(matches!(first, WorkerReport::Succeeded { expansion: Some(_), .. }));
        assert!(matches!(second, WorkerReport::Succeeded { expansion: None, .. }));

        // Cover each individual retention_state field branch cleanly.
        let mut by_retry = AdversarialLoopWorker::new(SimSeed(8), FaultProfile::clean());
        let _ = by_retry.retry_counts.insert((ROOT_SCOPE_ID, TransitionId::const_new::<1>()), 1);
        assert_eq!(by_retry.retention_state(), WorkerRetentionState::RetainingWork);

        let mut by_forced = AdversarialLoopWorker::new(SimSeed(8), FaultProfile::clean());
        by_forced.forced_chain_done = true;
        assert_eq!(by_forced.retention_state(), WorkerRetentionState::RetainingWork);

        let mut by_splices = AdversarialLoopWorker::new(SimSeed(8), FaultProfile::clean());
        let _ = by_splices.child_splices_done.insert(ROOT_SCOPE_ID);
        assert_eq!(by_splices.retention_state(), WorkerRetentionState::RetainingWork);

        let mut by_cancels = AdversarialLoopWorker::new(SimSeed(8), FaultProfile::clean());
        let _ = by_cancels.cancel_requested_jobs.insert(j1, cancel_event);
        assert_eq!(by_cancels.retention_state(), WorkerRetentionState::RetainingWork);

        // Cover step_loop_worker_or_halt error path and assert_cancel_refused non-refusal error path.
        let mut empty_coord = Coordinator::new(
            FaultyEventLogStore::new(SimSeed(1), Percent::ZERO),
            symbiote_atlas::InMemoryPatternCatalog::new(),
            AdversarialLoopWorker::new(SimSeed(1), FaultProfile::clean()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert_eq!(
            step_loop_worker_or_halt(&mut empty_coord, TickKind::Idle),
            Err(SimError::SessionDidNotComplete(TickKind::Idle))
        );
        let mut refused_count = 0usize;
        let mut store_faults = 0usize;
        assert!(matches!(
            assert_cancel_refused(
                &mut empty_coord,
                j1,
                Capacity::const_new::<2>(),
                &mut refused_count,
                &mut store_faults,
            ),
            Err(SimError::Runtime(_)
                | SimError::Oracle(OracleError::StateMismatch {
                    field: "unexpected_cancel_refusal",
                }),)
        ));
    }

    #[test]
    fn adversarial_loop_worker_explicit_worker_port_contract_methods() {
        let mut worker = AdversarialLoopWorker::new(SimSeed(9), FaultProfile::clean());
        let j1 = JobId::const_new::<1>();
        let binding = symbiote_runtime::SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<1>(),
            symbiote_runtime::SessionOriginDigest::from_bytes(b"loop-worker"),
        );
        let ctx = Context::default();
        let target = symbiote_runtime::JobDeadlineTarget {
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            capability: symbiote_kernel::CapabilityId::const_new::<1>(),
        };
        assert_eq!(worker.poll_sequenced_report(), None);
        assert_eq!(worker.unacknowledged_report_seq(), None);
        assert_eq!(worker.next_job_deadline(target), None);
        assert_eq!(worker.current_epoch_millis(), None);
        assert_eq!(worker.session_binding(), None);
        assert_eq!(worker.verify_session_binding(binding), Ok(()));
        assert_eq!(worker.bind_session(binding), Ok(()));
        assert_eq!(worker.session_initial_context(), None);
        assert_eq!(worker.verify_session_binding_with_context(binding, &ctx), Ok(()));
        assert_eq!(worker.bind_session_with_context(binding, &ctx), Ok(()));
        worker.restore_job_report_cursor(
            j1,
            symbiote_runtime::JobReportCursor::Next(
                symbiote_runtime::JobReportSeq::const_new::<1>(),
            ),
        );
        worker.deliver_steering_guidance(j1, &[]);
        worker.send_cancel(j1, symbiote_runtime::CancelSignal::FenceRetired);
        assert_eq!(worker.poll_report(), None);
    }

    #[test]
    fn assert_cancel_refused_reports_unexpected_acceptance_for_active_job() {
        let mut coord = Coordinator::new(
            FaultyEventLogStore::new(SimSeed(1), Percent::ZERO),
            symbiote_atlas::InMemoryPatternCatalog::new(),
            AdversarialLoopWorker::new(SimSeed(1), FaultProfile::clean()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let mut refused_count = 0usize;
        let mut store_faults = 0usize;
        let wf = BoundaryLoopAndRetryChaosScenario::build_workflow();
        assert!(wf.is_some());
        if let Some(wf) = wf {
            assert!(
                coord
                    .start_session(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        wf,
                        sim_context!("goal"),
                        symbiote_petri::GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            assert!(coord.tick().is_ok());
            assert!(coord.tick().is_ok());
            assert_eq!(
                assert_cancel_refused(
                    &mut coord,
                    JobId::const_new::<1>(),
                    Capacity::const_new::<2>(),
                    &mut refused_count,
                    &mut store_faults,
                ),
                Err(SimError::Oracle(OracleError::StateMismatch {
                    field: "invalid_cancel_unexpectedly_accepted",
                }))
            );
        }
    }
}

mod boundary_context_join_scenario {
    use super::*;

    #[test]
    fn exact_256_composite_and_atomic_joins_complete_and_reject_257_side_overflow() {
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_overflow_rejections = 0usize;
        for seed in 1u64..=12 {
            let res = run_boundary_context_join_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.final_context_len, MAX_CONTEXT_ITEMS);
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_overflow_rejections += rep.overflow_validation_rejections;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
        assert!(total_overflow_rejections > 0);
    }

    #[test]
    fn default_zero_confluence_tick_budget_and_context_length_validator() {
        let scenario = BoundaryContextJoinScenario::default();
        assert_eq!(scenario, BoundaryContextJoinScenario::new());

        let zero_conf = scenario.with_confluence_trials(0).run(
            SimSeed(1),
            FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() },
        );
        assert_eq!(zero_conf.map(|rep| rep.confluence_trials_passed), Ok(0));

        let budgeted = scenario.with_max_ticks(1).run(SimSeed(1), FaultProfile::clean());
        assert_eq!(budgeted, Err(SimError::TickBudgetExceeded { limit: 1 }));

        assert_eq!(validate_exact_max_context_items(MAX_CONTEXT_ITEMS), Ok(()));
        assert_eq!(
            validate_exact_max_context_items(MAX_CONTEXT_ITEMS - 1),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "exact_max_context_items" }))
        );
    }
}

mod boundary_composite_overflow_scenario {
    use super::*;

    #[test]
    fn composite_join_overflow_isolates_root_and_nested_terminal_branches_under_chaos() {
        let expected: Vec<String> =
            EXPECTED_COMPOSITE_OVERFLOW_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_post_exit_rejections = 0usize;

        let clean = run_boundary_composite_overflow_scenario(1, FaultProfile::clean());
        assert_eq!(
            clean.map(|rep| {
                assert_eq!(rep.store_faults_recovered, 0);
                assert_eq!(rep.composite_entry_rejections, 2);
                assert_eq!(rep.post_exit_composite_entry_rejections, 1);
                assert_eq!(rep.atomic_join_overflow_rejections, 1);
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.scope_rollup.len(), 2);
                assert_eq!(rep.final_context_items, expected);
            }),
            Ok(())
        );

        for seed in 1u64..=16 {
            let res = run_boundary_composite_overflow_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.composite_entry_rejections, 2);
                    assert_eq!(rep.atomic_join_overflow_rejections, 1);
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.scope_rollup.len(), 2);
                    assert_eq!(rep.final_context_items, expected);
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_post_exit_rejections += rep.post_exit_composite_entry_rejections;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
        assert!(total_post_exit_rejections > 0);
    }

    #[test]
    fn default_zero_confluence_tick_budget_and_overflow_rollup_validator() {
        let scenario = BoundaryCompositeOverflowScenario::default();
        assert_eq!(scenario, BoundaryCompositeOverflowScenario::new());

        let zero_conf = scenario.with_confluence_trials(0).run(
            SimSeed(1),
            FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() },
        );
        assert_eq!(zero_conf.map(|rep| rep.confluence_trials_passed), Ok(0));

        let budgeted = scenario.with_max_ticks(1).run(SimSeed(1), FaultProfile::clean());
        assert_eq!(budgeted, Err(SimError::TickBudgetExceeded { limit: 1 }));

        let root_rollup = ScopeRollup {
            scope_id: ROOT_SCOPE_ID,
            parent: None,
            session_id: None,
            revision: INITIAL_REVISION_ID,
            open_jobs: 0,
            completed_jobs: 0,
            output_state: ScopeOutputState::Returned,
            drain_state: ScopeDrainState::Drained,
        };
        let child_rollup = ScopeRollup {
            scope_id: ScopeInstanceId::const_new::<2>(),
            parent: Some(ROOT_SCOPE_ID),
            session_id: None,
            revision: INITIAL_REVISION_ID,
            open_jobs: 0,
            completed_jobs: 0,
            output_state: ScopeOutputState::Returned,
            drain_state: ScopeDrainState::Drained,
        };
        assert_eq!(validate_composite_overflow_rollup(&[root_rollup, child_rollup]), Ok(()));
        assert_eq!(
            validate_composite_overflow_rollup(&[root_rollup]),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "composite_overflow_rollup",
            }))
        );
        assert_eq!(
            validate_composite_overflow_rollup(&[child_rollup, root_rollup]),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "composite_overflow_rollup",
            }))
        );
        let mut bad_child = child_rollup;
        bad_child.open_jobs = 1;
        assert_eq!(
            validate_composite_overflow_rollup(&[root_rollup, bad_child]),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "composite_overflow_rollup",
            }))
        );
    }
}

mod wave3_stress {
    use super::*;

    #[test]
    #[ignore = "500-seed Wave 3 release boundary chaos sweep; invoke with --ignored"]
    fn stress_500_seeds_boundary_chaos() {
        let splice = BoundarySpliceRaceScenario::new().with_confluence_trials(4);
        let loop_sc = BoundaryLoopAndRetryChaosScenario::new().with_confluence_trials(4);
        let ctx_sc = BoundaryContextJoinScenario::new().with_confluence_trials(4);
        let ovf_sc = BoundaryCompositeOverflowScenario::new().with_confluence_trials(4);
        let expected_ovf: Vec<String> =
            EXPECTED_COMPOSITE_OVERFLOW_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

        let mut total_ticks = 0usize;
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_confluence = 0usize;
        let mut total_retries = 0usize;
        let mut total_composite_rejections = 0usize;
        let mut total_post_exit_composite_rejections = 0usize;

        for seed in 1u64..=500 {
            let s = SimSeed(seed);
            let p = FaultProfile::chaos();

            let r1 = splice.run(SpliceCeilingKind::MaxPlaces, s, p);
            assert_eq!(
                r1.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.splices_rejected, 1);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "MaxPlaces seed {seed} failed"
            );

            let r2 = splice.run(SpliceCeilingKind::MaxTransitions, s, p);
            assert_eq!(
                r2.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.splices_rejected, 1);
                    assert_eq!(rep.final_transition_count, MAX_TRANSITIONS);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "MaxTransitions seed {seed} failed"
            );

            let r3 = loop_sc.run(s, p);
            assert_eq!(
                r3.map(|rep| {
                    assert_eq!(rep.loop_iterations, 4);
                    assert_eq!(rep.splices_admitted, 4);
                    assert!(rep.max_retry_chain_len >= 4);
                    assert!(rep.cancel_observed_timeout_verified);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_retries += rep.retries_executed;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "LoopRetry seed {seed} failed"
            );

            let r4 = ctx_sc.run(s, p);
            assert_eq!(
                r4.map(|rep| {
                    assert_eq!(rep.final_context_len, MAX_CONTEXT_ITEMS);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "ContextJoin seed {seed} failed"
            );

            let r5 = ovf_sc.run(s, p);
            assert_eq!(
                r5.map(|rep| {
                    assert_eq!(rep.composite_entry_rejections, 2);
                    assert_eq!(rep.atomic_join_overflow_rejections, 1);
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.final_context_items, expected_ovf);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_composite_rejections += rep.composite_entry_rejections;
                    total_post_exit_composite_rejections +=
                        rep.post_exit_composite_entry_rejections;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "CompositeOverflow seed {seed} failed"
            );
        }
        println!(
            "WAVE4-BND 500x5=2500 sessions: ticks={total_ticks} crashes={total_crashes} store_faults={total_store_faults} retries={total_retries} comp_rejections={total_composite_rejections} post_exit_comp_rejections={total_post_exit_composite_rejections} confluence={total_confluence}"
        );
    }

    #[test]
    fn assert_cancel_refused_propagates_non_refusal_errors_and_loop_worker_handles_fence_retired() {
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{CapabilityId, Fact, JobId, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_runtime::{
            CancelSignal, Coordinator, DeterministicEnv, TickOutcome, WorkerPort as _,
        };
        use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

        use super::super::{
            AdversarialLoopWorker, BoundaryLoopAndRetryChaosScenario, assert_cancel_refused,
        };
        use crate::fault::{FaultProfile, Percent};
        use crate::oracle::OracleError;
        use crate::rng::SimSeed;
        use crate::scenario::SimError;
        use crate::store::FaultyEventLogStore;

        let mut worker = AdversarialLoopWorker::new(SimSeed(1), FaultProfile::clean());
        worker.send_cancel(JobId::const_new::<1>(), CancelSignal::FenceRetired);

        let cap = Capacity::const_new::<2>();
        let mk_coord = |seed: u64, pct: Percent, w: AdversarialLoopWorker| {
            Coordinator::new(
                FaultyEventLogStore::new(SimSeed(seed), pct),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                w,
                DeterministicEnv::new(),
                SchedulerPolicy::new(cap, CausalFifoRanker),
                ContextStore::new(),
            )
        };

        // 1. Unexpected refusal variant (SessionNotStarted) fails validate_cancel_refusal.
        let mut coord_no_session = mk_coord(1, Percent::ZERO, worker.clone());
        let mut refused = 0usize;
        let mut faults = 0usize;
        assert!(matches!(
            assert_cancel_refused(
                &mut coord_no_session,
                JobId::const_new::<1>(),
                cap,
                &mut refused,
                &mut faults
            ),
            Err(SimError::Oracle(_))
        ));

        // 2. Valid cancel on a Running job hits Ok(_) => invalid_cancel_unexpectedly_accepted.
        let wf = BoundaryLoopAndRetryChaosScenario::build_workflow();
        let ctx = Context::try_new(vec!["g".to_owned()]).ok();
        if let Some((wf, ctx)) = wf.zip(ctx) {
            let mut coord_running = mk_coord(3, Percent::ZERO, worker);
            drop(coord_running.start_session(
                SessionId::const_new::<1>(),
                wf,
                ctx,
                GuardTag::const_new::<1>(),
            ));
            let mut running_job = None;
            for _ in 0..16 {
                match coord_running.tick() {
                    Ok(TickOutcome::Progressed(acc)) => {
                        if let Fact::JobRunning { job, .. } = acc.payload() {
                            running_job = Some(*job);
                            break;
                        }
                    }
                    Ok(TickOutcome::Blocked(_) | TickOutcome::Idle) => {
                        coord_running.worker_mut().step_delivery();
                    }
                    _ => break,
                }
            }
            if let Some(job) = running_job {
                assert_eq!(
                    assert_cancel_refused(&mut coord_running, job, cap, &mut refused, &mut faults),
                    Err(SimError::Oracle(OracleError::StateMismatch {
                        field: "invalid_cancel_unexpectedly_accepted",
                    }))
                );
            }
        }
    }

    #[test]
    fn assert_cancel_refused_propagates_non_refusal_oracle_error_from_store_retry() {
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{CapabilityId, JobId, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_runtime::{Coordinator, DeterministicEnv, TickOutcome};
        use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

        use super::super::{AdversarialLoopWorker, assert_cancel_refused};
        use crate::fault::{FaultProfile, Percent};
        use crate::oracle::OracleError;
        use crate::rng::SimSeed;
        use crate::scenario::SimError;
        use crate::store::FaultyEventLogStore;

        let fork_wf = symbiote_atlas::fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok();
        let ctx_fork = Context::try_new(vec!["g".to_owned()]).ok();
        if let Some((wf, ctx)) = fork_wf.zip(ctx_fork) {
            let mut coord_cap = Coordinator::new(
                FaultyEventLogStore::new(SimSeed(2), Percent::const_new::<100>())
                    .with_max_consecutive_faults(1),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                AdversarialLoopWorker::new(SimSeed(1), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            );
            while coord_cap
                .start_session(
                    SessionId::const_new::<1>(),
                    wf.clone(),
                    ctx.clone(),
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
            assert!(coord_cap.view().admission_count() >= 2);
            let mut refused = 0usize;
            let mut faults = 0usize;
            assert!(matches!(
                assert_cancel_refused(
                    &mut coord_cap,
                    JobId::const_new::<999>(),
                    Capacity::const_new::<1>(),
                    &mut refused,
                    &mut faults,
                ),
                Err(SimError::Oracle(OracleError::CapacityExceeded { .. }))
            ));
        }
    }
}
