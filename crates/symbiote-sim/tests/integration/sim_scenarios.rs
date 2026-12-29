//! Behavioral scenario tests bound 1:1 to `spec/features/sim.feature`.

#![forbid(unsafe_code)]
#![deny(clippy::wildcard_enum_match_arm)]

#[cfg(all(feature = "file-store", unix))]
#[path = "sim_scenarios/artifact_damage.rs"]
mod artifact_damage;
#[cfg(feature = "file-store")]
#[path = "sim_scenarios/atlas_contracts.rs"]
mod atlas_contracts;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/babl_commands.rs"]
mod babl_commands;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/backtest_loop.rs"]
mod backtest_loop;
#[path = "sim_scenarios/cancel_wait.rs"]
mod cancel_wait;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/cgroup_leaf.rs"]
mod cgroup_leaf;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/cli_stop_contract.rs"]
mod cli_stop_contract;
#[cfg(feature = "file-store")]
#[path = "sim_scenarios/durable_world.rs"]
mod durable_world;
#[cfg(all(feature = "file-store", unix))]
#[path = "sim_scenarios/enospc.rs"]
mod enospc;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/extra_args.rs"]
mod extra_args;
#[cfg(all(feature = "file-store", unix))]
#[path = "sim_scenarios/fs_hostile.rs"]
mod fs_hostile;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/gemini_chaos.rs"]
mod gemini_chaos;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/inactivity.rs"]
mod inactivity;
#[path = "sim_scenarios/kernel_fuzz.rs"]
mod kernel_fuzz;
#[cfg(all(feature = "file-store", unix))]
#[path = "sim_scenarios/log_creation.rs"]
mod log_creation;
#[path = "sim_scenarios/mixed_reports.rs"]
mod mixed_reports;
#[path = "sim_scenarios/noisy_reports.rs"]
mod noisy_reports;
#[path = "sim_scenarios/plan_text.rs"]
mod plan_text;
#[cfg(feature = "file-store")]
#[path = "sim_scenarios/preference_rulings.rs"]
mod preference_rulings;
#[cfg(feature = "file-store")]
#[path = "sim_scenarios/producer_descriptor.rs"]
mod producer_descriptor;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/real_children.rs"]
mod real_children;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/response_stream.rs"]
mod response_stream;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/review_diff.rs"]
mod review_diff;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/review_loop.rs"]
mod review_loop;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/review_pack.rs"]
mod review_pack;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/run_signals.rs"]
mod run_signals;
#[cfg(all(feature = "adapters", unix))]
#[path = "sim_scenarios/runner_contract.rs"]
mod runner_contract;

#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/seed_window.rs"]
mod seed_window;
#[path = "sim_scenarios/shared_log.rs"]
mod shared_log;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/signal_power.rs"]
mod signal_power;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/sweep_output.rs"]
mod sweep_output;
#[cfg(feature = "file-store")]
#[path = "sim_scenarios/tier0_reference_models.rs"]
mod tier0_reference_models;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/transport_contract.rs"]
mod transport_contract;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/unconfirmed_stop.rs"]
mod unconfirmed_stop;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/watch_loop.rs"]
mod watch_loop;
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/watch_power_loss.rs"]
mod watch_power_loss;
#[cfg(feature = "adapters")]
#[path = "sim_scenarios/worker_log.rs"]
mod worker_log;

#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/reused_process_id.rs"]
mod reused_process_id;

#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[path = "sim_scenarios/backtest_kill.rs"]
mod backtest_kill;

use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::{
    Fact, FailureKind, JobId, JobPhase, ROOT_SCOPE_ID, RevisionId, ScopeInstanceId, SessionId,
};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore, TickKind, TickOutcome,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};
#[cfg(all(feature = "adapters", feature = "file-store"))]
use symbiote_sim::run_continuous_sweep;
#[cfg(feature = "file-store")]
use symbiote_sim::run_file_store_chaos;
use symbiote_sim::{
    BranchSelection, CAP_PLAN, CAP_SCHED_B1, CAP_SCHED_B2, CAP_SCHED_B3, CAP_SCHED_B4,
    CAP_SCHED_JOIN, CAP_SCHED_START, CancelRaceMode, CapabilityBehavior, DemoScenario,
    EXPECTED_DEEP_HIERARCHY_CONTEXT, EXPECTED_DEMO_CONTEXT, EXPECTED_GUARDED_CONTEXT,
    EXPECTED_SCHEDULER_CONTEXT, FaultProfile, GuardedOutcome, InvariantOracle, Percent, SimSeed,
    SimWorker, TAG_CONTROL_DENY, TAG_PATH_UNMATCHED, run_concurrent_splice_overflow_chaos,
    run_deep_hierarchy_scenario, run_generated_workflow_chaos, run_guarded_branching_scenario,
    run_hierarchical_splice_demo, run_plan_to_petri_chaos, run_scheduler_stress_scenario,
    run_seed_sweep, verify_replay_confluence,
};
#[cfg(feature = "adapters")]
use symbiote_sim::{
    EXPECTED_ADAPTER_CONTEXT, EXPECTED_CONCURRENT_CONTEXT, EXPECTED_PROCESS_CONTROL_CONTEXT,
    run_artifact_store_chaos, run_cli_adapter_chaos, run_concurrent_cli_adapter_chaos,
    run_concurrent_llm_adapter_chaos, run_llm_adapter_chaos, run_process_control_chaos,
};

fn canonical_context() -> Vec<String> {
    EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
}

/// Bound to `spec/features/sim.feature` (`@SIM-01`).
#[test]
fn sim_01_clean_hierarchical_splice_demo_completes_with_pattern_ref_and_inline_expansions() {
    let report = run_hierarchical_splice_demo(1, FaultProfile::clean());
    assert_eq!(
        report.map(|rep| {
            assert_eq!(rep.seed, SimSeed(1));
            assert_eq!(rep.splices_admitted, 2);
            assert_eq!(rep.crashes_recovered, 0);
            assert_eq!(rep.retries_executed, 0);
            assert_eq!(rep.cancel_races_tested, 0);
            assert_eq!(rep.rejected_events, 0);
            assert_eq!(rep.confluence_trials_passed, 12);
            assert_eq!(rep.final_context_items, canonical_context());
            assert_eq!(rep.scope_rollup.len(), 2);
            assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
            assert_eq!(rep.scope_rollup[0].revision, RevisionId::const_new::<3>());
            assert!(rep.scope_rollup[0].output_state.is_returned());
            assert!(rep.scope_rollup[0].drain_state.is_drained());
            assert_eq!(rep.scope_rollup[0].open_jobs, 0);
            assert_eq!(rep.scope_rollup[1].scope_id, ScopeInstanceId::const_new::<2>());
            assert!(rep.scope_rollup[1].output_state.is_returned());
            assert!(rep.scope_rollup[1].drain_state.is_drained());
            assert_eq!(rep.scope_rollup[1].open_jobs, 0);
        }),
        Ok(())
    );
}

/// Bound to `spec/features/sim.feature` (`@SIM-02`).
#[test]
fn sim_02_completion_reordering_preserves_determinism_and_declared_port_order_context() {
    let profile = FaultProfile { reorder_pct: Percent::HUNDRED, ..FaultProfile::clean() };
    let first = run_hierarchical_splice_demo(42, profile);
    let second = run_hierarchical_splice_demo(42, profile);
    assert_eq!(first, second);

    let sweep = run_seed_sweep(100, 12, profile);
    assert_eq!(
        sweep.map(|reports| {
            for rep in reports {
                assert_eq!(rep.final_context_items, canonical_context());
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.rejected_events, 0);
                assert_eq!(rep.confluence_trials_passed, 12);
            }
        }),
        Ok(())
    );
}

/// Bound to `spec/features/sim.feature` (`@SIM-03`).
#[test]
fn sim_03_in_doubt_reconciliation_guarded_retry_and_late_notification_isolation() {
    let profile = FaultProfile { in_doubt_pct: Percent::HUNDRED, ..FaultProfile::clean() };
    let sweep = run_seed_sweep(10, 10, profile);
    assert_eq!(
        sweep.map(|reports| {
            let total_retries: usize = reports.iter().map(|r| r.retries_executed).sum();
            assert!(total_retries > 0);
            for rep in reports {
                assert_eq!(rep.final_context_items, canonical_context());
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.confluence_trials_passed, 12);
            }
        }),
        Ok(())
    );

    // Inspect the raw EventLog of one InDoubt run to confirm LateNotificationRecorded persisted.
    let workflow = DemoScenario::build_workflow();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = workflow.zip(init).map(|(wf, ctx)| {
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            DemoScenario::build_catalog(),
            DemoScenario::build_worker(SimSeed(11), profile),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert!(
            coord
                .start_session(SessionId::const_new::<1>(), wf, ctx, GuardTag::const_new::<1>())
                .is_ok()
        );
        let mut saw_in_doubt = false;
        let mut saw_late = false;
        let mut saw_reconciled_or_retried = false;
        for _ in 0..512 {
            let outcome = coord.tick();
            assert!(outcome.is_ok());
            assert_eq!(
                InvariantOracle::check_step_invariants(&coord.view(), Capacity::const_new::<4>()),
                Ok(())
            );
            assert_eq!(InvariantOracle::check_store_parity(&coord.view(), coord.store()), Ok(()));
            match outcome {
                Ok(TickOutcome::Completed(_)) => break,
                Ok(TickOutcome::Progressed(acc)) => match acc.payload() {
                    Fact::JobInDoubt { .. } => saw_in_doubt = true,
                    Fact::RetryEvidenceRecorded { job, .. } => {
                        let job_id = *job;
                        assert!(coord.retry_job(job_id, acc.id()).is_ok());
                        coord.worker_mut().notify_job_retried(job_id);
                        saw_reconciled_or_retried = true;
                    }
                    Fact::LateNotificationRecorded { .. } => saw_late = true,
                    Fact::SessionStarted { .. }
                    | Fact::JobCreated { .. }
                    | Fact::CompositeEntered { .. }
                    | Fact::CompositeEntryRejected { .. }
                    | Fact::CompositeExited { .. }
                    | Fact::JobSubmitted { .. }
                    | Fact::JobRunning { .. }
                    | Fact::JobRetried { .. }
                    | Fact::CancelRequested { .. }
                    | Fact::CancelAcknowledged { .. }
                    | Fact::JobSucceeded { .. }
                    | Fact::JobFailed { .. }
                    | Fact::JobCancelled { .. }
                    | Fact::SpliceAdmitted { .. }
                    | Fact::SpliceRejected { .. }
                    | Fact::AdmissionsPaused { .. }
                    | Fact::AdmissionsResumed { .. }
                    | Fact::SteeringGuidanceQueued { .. }
                    | Fact::SessionCompleted { .. }
                    | Fact::SessionCancelled { .. }
                    | Fact::ContextUpdated { .. } => {}
                },
                Ok(TickOutcome::Blocked(_)) => {
                    let _ = coord.worker_mut().step_delivery();
                }
                Ok(
                    TickOutcome::ReportRefused { .. }
                    | TickOutcome::ReportDropped { .. }
                    | TickOutcome::Stuck(_)
                    | TickOutcome::Idle,
                )
                | Err(_) => {}
            }
        }
        assert!(saw_in_doubt);
        assert!(saw_reconciled_or_retried);
        assert!(saw_late);
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/sim.feature` (`@SIM-04`).
#[test]
fn sim_04_cancel_races_enforce_observed_no_success_and_success_winning_races() {
    let wf_ack = sequence(vec![CAP_PLAN]).ok();
    let wf_succ = sequence(vec![CAP_PLAN]).ok();
    let ctx_ack = Context::try_new(vec!["goal".to_owned()]).ok();
    let ctx_succ = Context::try_new(vec!["goal".to_owned()]).ok();

    let checked = wf_ack.zip(wf_succ).zip(ctx_ack.zip(ctx_succ)).map(|((w1, w2), (c1, c2))| {
        // Race 1: CancelAcknowledged precedes stale Succeeded -> ObservedNoSuccess refusal -> JobCancelled.
        let mut ack_coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            SimWorker::new(SimSeed(1), FaultProfile::clean())
                .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert!(
            ack_coord
                .start_session(SessionId::const_new::<1>(), w1, c1, GuardTag::const_new::<1>())
                .is_ok()
        );
        // CreateJob, SubmitJob, Blocked -> step_delivery -> Started.
        assert_eq!(ack_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(ack_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(ack_coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(ack_coord.worker_mut().step_delivery(), 1);
        assert_eq!(ack_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(ack_coord.request_cancel(JobId::const_new::<1>()).is_ok());
        assert_eq!(ack_coord.worker_mut().step_delivery(), 3);

        // CancelAcknowledged -> stale Succeeded refused -> Failed(Cancelled) -> JobCancelled.
        assert_eq!(ack_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            ack_coord.view().job(JobId::const_new::<1>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::CancelObserved)
        );
        assert_eq!(ack_coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(ack_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            ack_coord.view().job(JobId::const_new::<1>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Cancelled)
        );
        assert!(!ack_coord.view().is_root_exited());
        assert_eq!(ack_coord.store().rejected_reasons().len(), 1);

        // Race 2: Succeeded precedes late CancelAcknowledged -> JobSucceeded + ReportRefused.
        let mut succ_coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            SimWorker::new(SimSeed(2), FaultProfile::clean())
                .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert!(
            succ_coord
                .start_session(SessionId::const_new::<1>(), w2, c2, GuardTag::const_new::<1>())
                .is_ok()
        );
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(succ_coord.worker_mut().step_delivery(), 1);
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(succ_coord.request_cancel(JobId::const_new::<1>()).is_ok());
        assert_eq!(succ_coord.worker_mut().step_delivery(), 2);
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(succ_coord.store().rejected_reasons().len(), 1);
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/sim.feature` (`@SIM-05`).
#[test]
fn sim_05_mid_flight_crash_and_coordinator_recover_completes_without_id_collisions() {
    let profile = FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() };
    let report = run_hierarchical_splice_demo(7, profile);
    assert_eq!(
        report.map(|rep| {
            assert!(rep.crashes_recovered >= 4);
            assert_eq!(rep.splices_admitted, 2);
            assert_eq!(rep.rejected_events, 0);
            assert_eq!(rep.final_context_items, canonical_context());
            assert_eq!(rep.confluence_trials_passed, 12);
        }),
        Ok(())
    );
}

/// Bound to `spec/features/sim.feature` (`@SIM-06`).
#[test]
fn sim_06_malformed_pattern_ref_fails_closed_with_validation_rejected_and_isolates_side_branch() {
    let profile = FaultProfile { malformed_splice_pct: Percent::HUNDRED, ..FaultProfile::clean() };
    let report = run_hierarchical_splice_demo(9, profile);
    assert_eq!(
        report.map(|rep| {
            assert_eq!(rep.splices_admitted, 2);
            assert_eq!(rep.final_context_items, canonical_context());
            assert_eq!(rep.confluence_trials_passed, 12);
        }),
        Ok(())
    );

    // Direct check: missing PatternRef produces Fact::JobFailed { reason: ValidationRejected }.
    let wf = sequence(vec![CAP_PLAN]).ok();
    let ctx = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(ctx).map(|(wf, ctx)| {
        let mut worker = SimWorker::new(SimSeed(3), profile);
        let _ = worker.register_capability(CAP_PLAN, CapabilityBehavior::ok("probe").isolated());
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert!(
            coord
                .start_session(SessionId::const_new::<1>(), wf, ctx, GuardTag::const_new::<1>())
                .is_ok()
        );
        for _ in 0..16 {
            match coord.tick() {
                Ok(TickOutcome::Blocked(_)) => {
                    let _ = coord.worker_mut().step_delivery();
                }
                Ok(TickOutcome::Idle | TickOutcome::Completed(_)) => break,
                _ => {}
            }
        }
        let snapshot = coord.store().load_snapshot();
        assert_eq!(
            snapshot.map(|snap| {
                let has_validation_rejected = snap.accepted.iter().any(|acc| {
                    matches!(
                        acc.payload(),
                        Fact::JobFailed { reason: FailureKind::ValidationRejected, .. }
                    )
                });
                assert!(has_validation_rejected);
                assert!(verify_replay_confluence(&snap, 99, 6).is_ok());
            }),
            Ok(())
        );
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/sim.feature` (`@SIM-07`).
#[test]
fn sim_07_sixty_seed_chaos_sweep_exercises_all_fault_classes_and_passes_replay_confluence() {
    let sweep = run_seed_sweep(1000, 60, FaultProfile::chaos());
    assert_eq!(
        sweep.map(|reports| {
            assert_eq!(reports.len(), 60);
            let mut crashes = 0usize;
            let mut retries = 0usize;
            let mut cancels = 0usize;
            let mut rejected = 0usize;

            for rep in &reports {
                assert_eq!(rep.final_context_items, canonical_context());
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.confluence_trials_passed, 12);
                assert_eq!(rep.scope_rollup.len(), 2);
                assert!(rep.scope_rollup.iter().all(|s| {
                    s.output_state.is_returned() && s.drain_state.is_drained() && s.open_jobs == 0
                }));
                crashes += rep.crashes_recovered;
                retries += rep.retries_executed;
                cancels += rep.cancel_races_tested;
                rejected += rep.rejected_events;
            }

            assert!(crashes > 0);
            assert!(retries > 0);
            assert!(cancels > 0);
            assert!(rejected > 0);
        }),
        Ok(())
    );
}

/// Bound to `spec/features/sim.feature` (`@SIM-08`).
#[test]
fn sim_08_deep_three_level_concurrent_composite_isolates_scopes_and_child_splices() {
    let expected: Vec<String> =
        EXPECTED_DEEP_HIERARCHY_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let mut total_crashes = 0usize;
    let mut total_retries = 0usize;
    for seed in 1u64..=16 {
        let report = run_deep_hierarchy_scenario(seed, FaultProfile::chaos());
        assert_eq!(
            report.map(|rep| {
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.scope_rollup.len(), 5);
                assert!(rep.scope_rollup.iter().all(|s| {
                    s.output_state.is_returned() && s.drain_state.is_drained() && s.open_jobs == 0
                }));
                assert_eq!(rep.final_context_items, expected);
                assert_eq!(rep.confluence_trials_passed, 10);
                total_crashes += rep.crashes_recovered;
                total_retries += rep.retries_executed;
            }),
            Ok(())
        );
    }
    assert!(total_crashes > 0);
    assert!(total_retries > 0);
}

/// Bound to `spec/features/sim.feature` (`@SIM-09`).
#[test]
fn sim_09_guarded_branching_isolates_control_ports_and_diagnoses_stuck_cleanly() {
    let expected: Vec<String> = EXPECTED_GUARDED_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    for seed in 0u64..20 {
        let report = run_guarded_branching_scenario(seed, FaultProfile::chaos());
        assert_eq!(
            report.map(|rep| match rep.selection {
                BranchSelection::Alpha | BranchSelection::Beta | BranchSelection::Gamma => {
                    let expected_cap = rep.selection.expected_branch_capability();
                    assert!(matches!(
                        &rep.outcome,
                        GuardedOutcome::Completed { executed_branches, final_context_items }
                            if *final_context_items == expected
                                && expected_cap.is_some_and(|cap| executed_branches == &[cap])
                    ));
                }
                BranchSelection::UnmatchedRouter => {
                    assert!(matches!(
                        &rep.outcome,
                        GuardedOutcome::Stuck { unmatched }
                            if unmatched.len() == 1
                                && *unmatched[0].token.tag() == TAG_PATH_UNMATCHED
                    ));
                }
                BranchSelection::UnmatchedControl => {
                    assert!(matches!(
                        &rep.outcome,
                        GuardedOutcome::Stuck { unmatched }
                            if unmatched.len() == 1
                                && *unmatched[0].token.tag() == TAG_CONTROL_DENY
                    ));
                }
            }),
            Ok(())
        );
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-10`).
#[test]
fn sim_10_multi_policy_scheduler_stress_enforces_capacity_and_preserves_canonical_context() {
    let expected: Vec<String> =
        EXPECTED_SCHEDULER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

    // Clean run proves opposite submission ordering at Capacity 1.
    let clean = run_scheduler_stress_scenario(1, FaultProfile::clean());
    assert_eq!(
        clean.map(|diff| {
            assert_eq!(diff.runs.len(), 6);
            assert_eq!(
                diff.runs[0].submitted_capabilities,
                vec![
                    CAP_SCHED_START,
                    CAP_SCHED_B4,
                    CAP_SCHED_B3,
                    CAP_SCHED_B2,
                    CAP_SCHED_B1,
                    CAP_SCHED_JOIN,
                ]
            );
            assert_eq!(
                diff.runs[1].submitted_capabilities,
                vec![
                    CAP_SCHED_START,
                    CAP_SCHED_B1,
                    CAP_SCHED_B2,
                    CAP_SCHED_B3,
                    CAP_SCHED_B4,
                    CAP_SCHED_JOIN,
                ]
            );
        }),
        Ok(())
    );

    // Chaos sweep across seeds verifies bounds, Blocked saturation, and Context invariance.
    for seed in 1u64..=12 {
        let diff = run_scheduler_stress_scenario(seed, FaultProfile::chaos());
        assert_eq!(
            diff.map(|report| {
                assert_eq!(report.runs.len(), 6);
                for run in &report.runs {
                    assert!(run.max_admitted_observed <= run.capacity.as_usize());
                    assert!(run.blocked_ticks > 0);
                    if run.capacity.as_usize() < 4 {
                        assert!(run.saturated_blocked_ticks > 0);
                    }
                    assert_eq!(run.final_context_items, expected);
                    assert_eq!(run.confluence_trials_passed, 8);
                }
            }),
            Ok(())
        );
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-11`).
#[cfg(feature = "adapters")]
#[test]
fn sim_11_artifact_store_fault_injection_exercises_all_five_statuses_and_size_bounds() {
    for seed in 1u64..=12 {
        let report = run_artifact_store_chaos(seed);
        assert_eq!(
            report.map(|rep| {
                assert_eq!(rep.stored_count, 8);
                assert_eq!(rep.available_hits, 16);
                assert_eq!(rep.transient_faults, 8);
                assert_eq!(rep.missing_faults, 9);
                assert_eq!(rep.invalid_faults, 8);
                assert_eq!(rep.redacted_faults, 8);
                assert_eq!(rep.oversized_rejections, 1);
            }),
            Ok(())
        );
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-12`).
#[cfg(feature = "adapters")]
#[test]
fn sim_12_cli_and_openresponses_adapters_survive_seeded_chaos_and_coordinator_recovery() {
    use symbiote_adapter_cli::CliProviderKind;

    let expected: Vec<String> = EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
        let mut val = 0usize;
        let mut cap = 0usize;
        let mut cancels = 0usize;
        let mut blocked = 0usize;
        for seed in 1u64..=32 {
            let report = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
            assert_eq!(
                report.map(|rep| {
                    assert_eq!(rep.splices_admitted, 1);
                    assert_eq!(rep.final_context_items, expected);
                    assert_eq!(rep.confluence_trials_passed, 8);
                    val += rep.validation_failures;
                    cap += rep.capability_failures;
                    cancels += rep.cancelled_jobs;
                    blocked += rep.blocked_ticks;
                }),
                Ok(())
            );
        }
        assert!(val > 0);
        assert!(cap > 0);
        assert!(cancels > 0);
        assert!(blocked > 0);
    }

    let mut llm_val = 0usize;
    let mut llm_cap = 0usize;
    let mut llm_timeout = 0usize;
    let mut llm_cancel = 0usize;
    let mut llm_blocked = 0usize;
    for seed in 1u64..=32 {
        let report = run_llm_adapter_chaos(seed, FaultProfile::chaos());
        assert_eq!(
            report.map(|rep| {
                assert_eq!(rep.splices_admitted, 1);
                assert_eq!(rep.final_context_items, expected);
                assert_eq!(rep.confluence_trials_passed, 8);
                llm_val += rep.validation_failures;
                llm_cap += rep.capability_failures;
                llm_timeout += rep.timeout_failures;
                llm_cancel += rep.cancelled_jobs;
                llm_blocked += rep.blocked_ticks;
            }),
            Ok(())
        );
    }
    assert!(llm_val > 0);
    assert!(llm_cap > 0);
    assert!(llm_timeout > 0);
    assert!(llm_cancel > 0);
    assert!(llm_blocked > 0);
}

/// Bound to `spec/features/sim.feature` (`@SIM-13`).
#[cfg(all(feature = "adapters", feature = "file-store"))]
#[test]
fn sim_13_continuous_multi_scenario_sweep_verifies_all_worlds_under_chaos() {
    let result = run_continuous_sweep(500, 10, 4, FaultProfile::chaos());
    assert_eq!(
        result.map(|m| {
            assert_eq!(m.seed_count, 10);
            assert_eq!(m.total_sessions, 262);
            assert!(m.total_splices_admitted >= 220);
            assert!(m.total_splices_rejected >= 30);
            assert!(m.total_composite_entry_rejections >= 20);
            assert_eq!(m.total_stuck_diagnosed, 4);
            assert!(m.total_crashes_recovered > 0);
            assert!(m.total_store_faults_recovered > 0);
            assert!(m.total_retries_executed > 0);
            assert!(m.total_cancel_races > 0);
            assert!(m.total_blocked_ticks > 0);
            assert!(m.total_adapter_validation_failures > 0);
            assert!(m.total_adapter_capability_failures > 0);
            assert!(m.total_adapter_timeout_failures > 0);
            assert!(m.total_adapter_cancelled_jobs > 0);
            assert_eq!(m.total_artifact_faults_verified, 500);
            assert!(m.total_reports_refused > 0);
            assert_eq!(m.total_generated_differential_verified, 10);
            assert_eq!(m.total_plans_verified, 10);
            assert_eq!(m.total_file_store_runs_verified, 1);
            assert!(m.total_confluence_trials_passed >= 1300);
        }),
        Ok(())
    );
}

/// High-seed continuous stress sweep across 500 consecutive chaos seeds covering every scenario.
///
/// Run explicitly via:
/// `cargo test -p symbiote-sim stress_500_seeds_all_scenarios -- --ignored --nocapture`
#[cfg(all(feature = "adapters", feature = "file-store"))]
#[test]
#[ignore = "500-seed continuous DST stress sweep; invoke with --ignored"]
fn stress_500_seeds_all_scenarios() {
    let result = run_continuous_sweep(1, 500, 4, FaultProfile::chaos());
    assert_eq!(
        result.map(|m| {
            println!("=== 500-SEED CONTINUOUS DST SWEEP METRICS ===");
            println!("seeds:                      {}", m.seed_count);
            println!("total_sessions:             {}", m.total_sessions);
            println!("total_ticks:                {}", m.total_ticks);
            println!("total_crashes_recovered:    {}", m.total_crashes_recovered);
            println!("total_store_faults_recov:   {}", m.total_store_faults_recovered);
            println!("total_splices_admitted:     {}", m.total_splices_admitted);
            println!("total_splices_rejected:     {}", m.total_splices_rejected);
            println!("composite_entry_rejects:    {}", m.total_composite_entry_rejections);
            println!("total_retries_executed:     {}", m.total_retries_executed);
            println!("total_cancel_races:         {}", m.total_cancel_races);
            println!("total_stuck_diagnosed:      {}", m.total_stuck_diagnosed);
            println!("total_blocked_ticks:        {}", m.total_blocked_ticks);
            println!("adapter_validation_fails:   {}", m.total_adapter_validation_failures);
            println!("adapter_capability_fails:   {}", m.total_adapter_capability_failures);
            println!("adapter_timeout_fails:      {}", m.total_adapter_timeout_failures);
            println!("adapter_cancelled_jobs:     {}", m.total_adapter_cancelled_jobs);
            println!("artifact_faults_verified:   {}", m.total_artifact_faults_verified);
            println!("reports_refused:            {}", m.total_reports_refused);
            println!("generated_diff_verified:    {}", m.total_generated_differential_verified);
            println!("plans_verified:             {}", m.total_plans_verified);
            println!("file_store_runs_verified:   {}", m.total_file_store_runs_verified);
            println!("confluence_trials_passed:   {}", m.total_confluence_trials_passed);
            assert_eq!(m.total_sessions, 13_100);
            assert!(m.total_splices_admitted >= 11_000);
            assert!(m.total_splices_rejected >= 1500);
            assert!(m.total_composite_entry_rejections >= 1000);
            assert_eq!(m.total_stuck_diagnosed, 200);
            assert_eq!(m.total_artifact_faults_verified, 25_000);
            assert!(m.total_reports_refused > 0);
            assert_eq!(m.total_generated_differential_verified, 500);
            assert_eq!(m.total_plans_verified, 500);
            assert_eq!(m.total_file_store_runs_verified, 50);
            assert!(m.total_crashes_recovered > 0);
            assert!(m.total_store_faults_recovered > 0);
            assert!(m.total_retries_executed > 0);
            assert!(m.total_cancel_races > 0);
            assert!(m.total_blocked_ticks > 0);
            assert!(m.total_adapter_validation_failures > 0);
            assert!(m.total_adapter_capability_failures > 0);
            assert!(m.total_adapter_timeout_failures > 0);
            assert!(m.total_adapter_cancelled_jobs > 0);
            assert!(m.total_confluence_trials_passed >= 65_000);
        }),
        Ok(())
    );
}

/// Bound to `spec/features/sim.feature` (`@SIM-14`).
#[test]
fn sim_14_transient_store_faults_preserve_store_parity_and_report_durability() {
    let profile = FaultProfile {
        cancel_race_pct: Percent::const_new::<50>(),
        store_fault_pct: Percent::HUNDRED,
        ..FaultProfile::clean()
    };
    let sweep = run_seed_sweep(200, 12, profile);
    assert_eq!(
        sweep.map(|reports| {
            let mut total_store_faults = 0usize;
            let mut total_rejected = 0usize;
            for rep in reports {
                assert!(rep.store_faults_recovered > 0);
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.final_context_items, canonical_context());
                assert_eq!(rep.confluence_trials_passed, 12);
                total_store_faults += rep.store_faults_recovered;
                total_rejected += rep.rejected_events;
            }
            assert!(total_store_faults > 0);
            assert!(total_rejected > 0);
        }),
        Ok(())
    );
}

/// Bound to `spec/features/sim.feature` (`@SIM-15`).
#[test]
fn sim_15_oversized_and_concurrent_splice_overflow_reject_cleanly_under_chaos() {
    // Track A: oversized inline expansion on isolated Terminal side-branches in DemoScenario.
    let oversized_profile = FaultProfile::clean()
        .with_oversized_splice_pct(Percent::HUNDRED)
        .with_store_fault_pct(Percent::const_new::<25>());
    let demo = run_hierarchical_splice_demo(77, oversized_profile);
    assert_eq!(
        demo.map(|rep| {
            assert_eq!(rep.splices_admitted, 2);
            assert!(rep.splices_rejected >= 1);
            assert!(rep.store_faults_recovered > 0);
            assert_eq!(rep.final_context_items, canonical_context());
            assert_eq!(rep.confluence_trials_passed, 12);
        }),
        Ok(())
    );

    // Track B: two concurrent half-capacity inline splices overflowing MAX_PLACES under full chaos.
    let mut total_crashes = 0usize;
    let mut total_store_faults = 0usize;
    for seed in 1u64..=16 {
        let rep = run_concurrent_splice_overflow_chaos(seed, FaultProfile::chaos());
        assert_eq!(
            rep.map(|r| {
                assert_eq!(r.splices_admitted, 1);
                assert_eq!(r.splices_rejected, 1);
                assert_eq!(r.confluence_trials_passed, 12);
                total_crashes += r.crashes_recovered;
                total_store_faults += r.store_faults_recovered;
            }),
            Ok(())
        );
    }
    assert!(total_crashes > 0);
    assert!(total_store_faults > 0);
}

/// Bound to `spec/features/sim.feature` (`@SIM-16`).
#[test]
fn sim_16_parametric_generated_worlds_preserve_differential_policy_and_confluence() {
    let mut total_admitted = 0usize;
    let mut total_rejected = 0usize;
    let mut total_refused = 0usize;
    let mut total_crashes = 0usize;
    let mut total_store_faults = 0usize;
    let mut total_confluence = 0usize;

    for seed in 1u64..=60 {
        let rep = run_generated_workflow_chaos(seed);
        assert!(rep.is_ok(), "generated world seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            assert!(r.differential_policy_verified);
            assert!(r.confluence_trials_passed >= 16);
            assert_ne!(r.final_context_items, Vec::<String>::new());
            total_admitted += r.splices_admitted;
            total_rejected += r.splices_rejected;
            total_refused += r.reports_refused;
            total_crashes += r.crashes_recovered;
            total_store_faults += r.store_faults_recovered;
            total_confluence += r.confluence_trials_passed;
        }
    }

    assert!(total_admitted > 0);
    assert!(total_rejected > 0);
    assert!(total_refused > 0);
    assert!(total_crashes > 0);
    assert!(total_store_faults > 0);
    assert!(total_confluence >= 960);
}

/// Bound to `spec/features/sim.feature` (`@SIM-17`).
#[test]
fn sim_17_plan_to_petri_chaos_compiles_and_converges_across_filters_and_capacities() {
    let mut saw_fork = false;
    let mut saw_join = false;
    let mut total_transitive_edges = 0usize;
    let mut total_yaml_faults = 0usize;
    let mut total_graph_faults = 0usize;
    let mut total_crashes = 0usize;

    for seed in 1u64..=32 {
        let rep = run_plan_to_petri_chaos(seed);
        assert!(rep.is_ok(), "plan chaos seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            assert!(r.differential_capacity_verified);
            assert!(r.compiled_tasks >= 1);
            assert!(r.confluence_trials_passed >= 14);
            saw_fork |= r.has_plan_fork;
            saw_join |= r.has_plan_join;
            total_transitive_edges += r.transitive_edges;
            total_yaml_faults += r.yaml_faults_rejected;
            total_graph_faults += r.graph_faults_rejected;
            total_crashes += r.crashes_recovered;
        }
    }

    assert!(saw_fork);
    assert!(saw_join);
    assert!(total_transitive_edges > 0);
    assert!(total_yaml_faults >= 384);
    assert_eq!(total_graph_faults, 96);
    assert!(total_crashes > 0);
}

/// Bound to `spec/features/sim.feature` (`@SIM-18`).
#[cfg(feature = "file-store")]
#[test]
fn sim_18_durable_file_store_chaos_matches_memory_and_rejects_corruptions() {
    let expected = canonical_context();
    let mut total_reopens = 0usize;
    let mut total_refused = 0usize;

    for seed in 1u64..=8 {
        let rep = run_file_store_chaos(seed, FaultProfile::chaos());
        assert!(rep.is_ok(), "file store chaos seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            assert!(r.in_memory_parity_verified);
            assert!(r.contexts_snapshot_round_trip_verified);
            assert_eq!(r.splices_admitted, 2);
            assert_eq!(r.corruption_probes_rejected, 33);
            assert_eq!(r.confluence_trials_passed, 8);
            assert_eq!(r.final_context_items, expected);
            total_reopens += r.disk_reopens;
            total_refused += r.reports_refused;
        }
    }

    assert!(total_reopens > 0);
    assert!(total_refused > 0);
}

/// Bound to `spec/features/sim.feature` (`@SIM-19`).
#[cfg(feature = "adapters")]
#[test]
fn sim_19_concurrent_adapters_handle_parallel_execution_router_and_cancel_pending_retries() {
    use symbiote_adapter_cli::CliProviderKind;

    let expected: Vec<String> =
        EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
        let mut peak = 0usize;
        let mut retries = 0usize;
        let mut cancelled = 0usize;
        for seed in 1u64..=12 {
            let rep = run_concurrent_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
            assert!(rep.is_ok(), "concurrent cli seed {seed} failed: {rep:?}");
            if let Ok(r) = rep {
                assert_eq!(r.final_context_items, expected);
                assert!(r.threaded_spawner_verified);
                assert_eq!(r.confluence_trials_passed, 8);
                peak = peak.max(r.peak_in_flight);
                retries += r.cancel_retry_faults_injected;
                cancelled += r.cancelled_jobs;
            }
        }
        assert!(peak >= 2);
        assert!(retries > 0);
        assert!(cancelled > 0);
    }

    let mut llm_peak = 0usize;
    let mut llm_retries = 0usize;
    let mut llm_cancelled = 0usize;
    for seed in 1u64..=12 {
        let rep = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
        assert!(rep.is_ok(), "concurrent llm seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            assert_eq!(r.final_context_items, expected);
            assert!(r.threaded_spawner_verified);
            assert_eq!(r.confluence_trials_passed, 8);
            llm_peak = llm_peak.max(r.peak_in_flight);
            llm_retries += r.cancel_retry_faults_injected;
            llm_cancelled += r.cancelled_jobs;
        }
    }
    assert!(llm_peak >= 2);
    assert!(llm_retries > 0);
    assert!(llm_cancelled > 0);
}

struct SiblingSpliceWorker {
    expand_all: bool,
    shared_seen: usize,
    reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
}

impl symbiote_runtime::WorkerPort<String> for SiblingSpliceWorker {
    fn producer_provenance(
        &self,
        _job: &symbiote_runtime::DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn dispatch(
        &mut self,
        job: symbiote_runtime::DispatchedJob<String>,
    ) -> Result<(), symbiote_runtime::WorkerError> {
        let cap = *job.input.capability();
        let tag = symbiote_petri::GuardTag::const_new::<1>();
        self.reports.push_back(symbiote_runtime::WorkerReport::Started { job: job.job_id });
        let (delta, expansion) = match cap.as_u16() {
            1 => ("fork".to_owned(), None),
            2 => ("branch-a".to_owned(), None),
            3 => ("branch-b".to_owned(), None),
            4 => {
                self.shared_seen += 1;
                let idx = self.shared_seen;
                let exp = if self.expand_all || idx == 1 {
                    let exp_cap = if idx == 1 {
                        symbiote_kernel::CapabilityId::const_new::<101>()
                    } else {
                        symbiote_kernel::CapabilityId::const_new::<102>()
                    };
                    symbiote_atlas::sequence(vec![exp_cap])
                        .ok()
                        .map(symbiote_runtime::ExpansionProposal::Inline)
                } else {
                    None
                };
                (format!("shared-{idx}"), exp)
            }
            101 => ("exp-1".to_owned(), None),
            102 => ("exp-2".to_owned(), None),
            other => (format!("other-{other}"), None),
        };
        self.reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
            job: job.job_id,
            outcome: tag,
            context_delta: vec![delta],
            expansion,
        });
        Ok(())
    }

    fn send_cancel(
        &mut self,
        _job: symbiote_kernel::JobId,
        _signal: symbiote_runtime::CancelSignal,
    ) {
    }

    fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
        self.poll_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: symbiote_kernel::JobId) {}

    fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        None
    }

    fn job_ownership(&self, _job: symbiote_kernel::JobId) -> symbiote_runtime::WorkerJobOwnership {
        symbiote_runtime::WorkerJobOwnership::Unknown
    }

    fn next_job_deadline(
        &self,
        _target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        None
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        None
    }

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        None
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        symbiote_runtime::WorkerRetentionState::Clean
    }

    fn verify_session_binding(
        &self,
        expected: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        symbiote_runtime::verify_worker_session_binding(
            self.session_binding(),
            self.retention_state(),
            expected,
        )
    }

    fn bind_session(
        &mut self,
        _binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        Ok(())
    }

    fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
        None
    }

    fn verify_session_binding_with_context(
        &self,
        expected: symbiote_runtime::SessionBinding,
        _expected_initial_context: &symbiote_runtime::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.verify_session_binding(expected)
    }

    fn bind_session_with_context(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
        _initial_context: &symbiote_runtime::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.bind_session(binding)
    }

    fn restore_job_report_cursor(
        &mut self,
        _job: symbiote_kernel::JobId,
        _cursor: symbiote_runtime::JobReportCursor,
    ) {
    }

    fn deliver_steering_guidance(
        &mut self,
        _job: symbiote_kernel::JobId,
        _guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
    }
}

fn two_token_shared_transition_wf()
-> Option<symbiote_petri::WorkflowNet<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>> {
    use symbiote_kernel::CapabilityId;
    use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4, p5],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<1>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p4],
                CapabilityId::const_new::<2>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p4],
                CapabilityId::const_new::<3>(),
            )
            .ok()?,
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None)],
                vec![p5],
                CapabilityId::const_new::<4>(),
            )
            .ok()?,
        ],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p5, vec![]).ok()
}

#[test]
fn same_transition_sibling_splices_stay_isolated_in_all_and_first_only_modes() {
    use std::collections::VecDeque;

    use symbiote_atlas::InMemoryPatternCatalog;
    use symbiote_context::{Context, ContextStore};
    use symbiote_kernel::SessionId;
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore, TickOutcome,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};
    use symbiote_sim::{check_step_invariants, verify_replay_confluence};

    for (expand_all, expected_sets) in [
        (
            true,
            vec![
                vec!["seed", "fork", "branch-a", "shared-1", "exp-1"],
                vec!["seed", "fork", "branch-b", "shared-2", "exp-2"],
            ],
        ),
        (
            false,
            vec![
                vec!["seed", "fork", "branch-a", "shared-1", "exp-1"],
                vec!["seed", "fork", "branch-b", "shared-2"],
            ],
        ),
    ] {
        let checked = (|| -> Option<()> {
            let cap = Capacity::const_new::<4>();
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                SiblingSpliceWorker { expand_all, shared_seen: 0, reports: VecDeque::new() },
                DeterministicEnv::new(),
                SchedulerPolicy::new(cap, CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        two_token_shared_transition_wf()?,
                        Context::try_new(vec!["seed".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            let mut completed = None;
            for _ in 0..128 {
                let outcome = coord.tick().ok()?;
                assert!(check_step_invariants(&coord.view(), cap).is_ok());
                if let TickOutcome::Completed(tokens) = outcome {
                    completed = Some(tokens);
                    break;
                }
            }
            let tokens = completed?;
            let mut actual: Vec<Vec<String>> = tokens
                .iter()
                .filter_map(|tok| coord.contexts().get(*tok.data()).map(|c| c.items().to_vec()))
                .collect();
            actual.sort();
            let mut expected: Vec<Vec<String>> =
                expected_sets.iter().map(|v| v.iter().map(|s| (*s).to_owned()).collect()).collect();
            expected.sort();
            assert_eq!(actual, expected);

            let snapshot = coord.store().load_snapshot().ok()?;
            assert!(verify_replay_confluence(&snapshot, 19, 8).is_ok());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

#[cfg(feature = "adapters")]
fn sim_20_verify_non_empty_stdin_delivery_and_broken_pipe() {
    use std::sync::Arc;

    use symbiote_adapter_cli::{
        CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessExit, ProcessRunner,
        ProgramName, StdProcessRunner, StdinDeliveryState,
    };
    use symbiote_sim::{SimChildScript, SimClock, SimProcessControlPort, SimStdinPlan};

    let stdin_res = CommandStdin::try_new("non-empty sim-20 prompt payload".to_owned());
    assert!(stdin_res.is_ok());
    let Ok(stdin) = stdin_res else {
        return;
    };
    let spec = CommandSpec {
        program: ProgramName::CODEX,
        args: CommandArgs::empty(),
        stdin,
        working_dir: None,
    };
    let mut control = SimProcessControlPort::new();
    control.push_child(SimChildScript::completed(
        ProcessExit::SUCCESS,
        b"delivered-ok".to_vec(),
        Vec::new(),
    ));
    let mut early =
        SimChildScript::completed(ProcessExit::SUCCESS, b"broken-pipe-ok".to_vec(), Vec::new());
    early.stdin_plan = SimStdinPlan::BrokenPipe;
    control.push_child(early);

    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(SimClock::new()),
        control,
        CliTimeoutSecs::const_new::<2>(),
    );
    let delivered = runner.run(&spec);
    assert!(delivered.is_ok(), "delivered stdin run failed: {delivered:?}");
    if let Ok(out) = delivered {
        assert_eq!(out.stdout, "delivered-ok");
        assert_eq!(out.stdin_delivery, StdinDeliveryState::Delivered);
    }
    let broken = runner.run(&spec);
    assert!(broken.is_ok(), "broken-pipe stdin run failed: {broken:?}");
    if let Ok(out) = broken {
        assert_eq!(out.stdout, "broken-pipe-ok");
        assert_eq!(out.stdin_delivery, StdinDeliveryState::ChildExitedEarly);
    }
    let recorded = runner.control().recorded_specs();
    assert_eq!(recorded.len(), 2);
    assert!(!recorded[0].stdin.is_empty());
    assert!(!recorded[1].stdin.is_empty());
}

#[cfg(feature = "adapters")]
fn sim_20_verify_capacity_retention_until_confirmed_stop() {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use symbiote_adapter_cli::{
        CliProviderConfig, CliTimeoutSecs, ConcurrentCliWorkerPort, GroupKillOutcome,
        GroupProbeStatus, ProcessExit, StdProcessRunner,
    };
    use symbiote_context::EffectiveInput;
    use symbiote_kernel::CapabilityId;
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{
        DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    };
    use symbiote_sim::{SimChildScript, SimClock, SimProcessControlPort};

    let clock = Arc::new(SimClock::new());
    let mut control = SimProcessControlPort::new();
    let mut stuck = SimChildScript::running();
    stuck.group_kill_outcomes = VecDeque::from([
        Err("transient EPERM 1".to_owned()),
        Err("transient EPERM 2".to_owned()),
        Ok(GroupKillOutcome::Signaled),
    ]);
    stuck.group_probe_outcomes = VecDeque::from([
        Ok(GroupProbeStatus::LiveMembersRemain),
        Ok(GroupProbeStatus::NoLiveMembers),
    ]);
    control.push_child(stuck);
    let ok_codex = serde_json::json!({
        "type": "item.completed",
        "item": {
            "type": "agent_message",
            "text": serde_json::json!({ "outcome": 1, "context_delta": ["after-release"] }).to_string()
        }
    })
    .to_string()
    .into_bytes();
    control.push_child(SimChildScript::completed(ProcessExit::SUCCESS, ok_codex, Vec::new()));

    let runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock),
        control.clone(),
        CliTimeoutSecs::const_new::<5>(),
    );
    let mut worker = ConcurrentCliWorkerPort::with_clock(
        CliProviderConfig::codex(),
        runner,
        Arc::clone(&clock),
        Vec::new(),
    );

    let job_1 = JobId::const_new::<1>();
    let job_2 = JobId::const_new::<2>();
    let make_job = |job_id: JobId, tag: &'static str| {
        let bounded = symbiote_context::BoundedStaticStr::try_new(tag);
        assert!(bounded.is_some());
        let ctx = bounded.map_or_else(Context::empty, Context::from_static_str);
        DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), ctx),
            deadline_epoch_ms: None,
        }
    };

    assert_eq!(worker.dispatch(make_job(job_1, "stuck-job")), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: job_1 }));
    let cancel_res = symbiote_runtime::EventId::try_new(1, 1);
    assert!(cancel_res.is_ok());
    let Ok(cancel_event) = cancel_res else {
        return;
    };
    worker.send_cancel(job_1, symbiote_runtime::CancelSignal::Requested(cancel_event));

    // Unconfirmed stop MUST retain worker capacity and ownership before confirmation arrives.
    assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
    assert_eq!(worker.job_ownership(job_1), WorkerJobOwnership::Owned);
    assert_eq!(worker.poll_report(), None);
    assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
    assert_eq!(worker.job_ownership(job_1), WorkerJobOwnership::Owned);
    assert_eq!(control.spawn_count(), 1);

    // Once kill and group-probe confirm termination, CancelAcknowledged and its
    // terminal Cancelled failure report are emitted before capacity releases.
    assert_eq!(
        worker.poll_report(),
        Some(WorkerReport::CancelAcknowledged { job: job_1, cancel_event })
    );
    assert_eq!(worker.job_ownership(job_1), WorkerJobOwnership::Owned);
    assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
    assert_eq!(
        worker.poll_report(),
        Some(WorkerReport::Failed { job: job_1, reason: FailureKind::Cancelled })
    );
    assert_eq!(worker.job_ownership(job_1), WorkerJobOwnership::Unknown);
    assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);

    // Released capacity admits the follow-up job and completes with non-empty stdin prompt.
    assert_eq!(worker.dispatch(make_job(job_2, "follow-up")), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: job_2 }));
    assert_eq!(
        worker.poll_report(),
        Some(WorkerReport::Succeeded {
            job: job_2,
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec!["after-release".to_owned()],
            expansion: None,
        })
    );
    assert_eq!(control.spawn_count(), 2);
    assert!(control.recorded_specs().iter().all(|s| !s.stdin.is_empty()));
}

/// Bound to `spec/features/sim.feature` (`@SIM-20`).
#[cfg(feature = "adapters")]
#[test]
fn sim_20_process_control_fault_injection_preserves_coordinator_safety_and_confluence() {
    let expected: Vec<String> =
        EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    for seed in 1u64..=8 {
        let rep = run_process_control_chaos(seed, FaultProfile::chaos());
        assert!(rep.is_ok(), "process-control chaos seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            assert_eq!(r.final_context_items, expected);
            assert_eq!(r.spawn_count, 8);
            assert!(r.group_kill_calls >= 10);
            assert!(r.direct_kill_calls >= 5);
            assert!(r.zombie_probe_calls >= 2);
            assert!(r.group_probe_calls >= 50);
            assert!(r.reaped_absent_probe_calls >= 2);
            assert_eq!(r.cancelled_jobs, 2);
            assert_eq!(r.failed_jobs, 2);
            assert!(r.abort_exhaustion_verified);
            assert!(r.init_cleanup_verified);
            assert_eq!(r.confluence_trials_passed, 8);
        }
    }
    sim_20_verify_non_empty_stdin_delivery_and_broken_pipe();
    sim_20_verify_capacity_retention_until_confirmed_stop();
}

/// Bound to `spec/features/sim.feature` (`@SIM-21`).
#[cfg(feature = "adapters")]
#[test]
fn sim_21_setsid_containment_chaos_verifies_full_and_process_group_only_boundaries() {
    use symbiote_adapter_cli::{
        CgroupProcsState, ContainmentTier, SessionEscapeStatus, TerminationProofBasis,
    };
    use symbiote_sim::run_setsid_containment_chaos;

    let expected: Vec<String> =
        EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    for seed in 1u64..=8 {
        let full = run_setsid_containment_chaos(
            seed,
            ContainmentTier::FullContainment,
            FaultProfile::chaos(),
        );
        assert!(full.is_ok(), "full-containment setsid chaos seed {seed} failed: {full:?}");
        if let Ok(r) = full {
            assert_eq!(r.final_context_items, expected);
            assert_eq!(r.spawn_count, 8);
            assert_eq!(r.full_containment_kills, 4);
            assert_eq!(r.surviving_escaped_descendants, 0);
            assert_eq!(r.cancelled_jobs, 2);
            assert_eq!(r.failed_jobs, 2);
            assert_eq!(r.escapee_witness_basis, TerminationProofBasis::CgroupV2Empty);
            assert_eq!(r.escapee_witness_tier, ContainmentTier::FullContainment);
            assert_eq!(r.escapee_witness_status, SessionEscapeStatus::Contained);
            assert_eq!(r.same_group_witness_status, SessionEscapeStatus::Contained);
            assert_eq!(r.completed_output_tier, ContainmentTier::FullContainment);
            assert_eq!(r.cgroup_kill_writes, 1);
            assert_eq!(r.cgroup_procs_after_kill, Some(CgroupProcsState::Empty));
            assert_eq!(r.cgroup_live_pids_after_kill, 0);
            assert_eq!(r.cgroup_leaf_count_after_cleanup, 0);
            assert_eq!(r.confluence_trials_passed, 8);
        }

        let pg = run_setsid_containment_chaos(
            seed,
            ContainmentTier::ProcessGroupOnly,
            FaultProfile::chaos(),
        );
        assert!(pg.is_ok(), "process-group-only setsid chaos seed {seed} failed: {pg:?}");
        if let Ok(r) = pg {
            assert_eq!(r.final_context_items, expected);
            assert_eq!(r.spawn_count, 8);
            assert_eq!(r.full_containment_kills, 0);
            assert_eq!(r.surviving_escaped_descendants, 4);
            assert_eq!(r.cancelled_jobs, 2);
            assert_eq!(r.failed_jobs, 2);
            assert_eq!(r.escapee_witness_basis, TerminationProofBasis::LeaderAndGroupReaped);
            assert_eq!(r.escapee_witness_tier, ContainmentTier::ProcessGroupOnly);
            assert_eq!(r.escapee_witness_status, SessionEscapeStatus::EscapeDetected);
            assert_eq!(
                r.same_group_witness_status,
                SessionEscapeStatus::UnverifiedProcessGroupOnly
            );
            assert_eq!(r.completed_output_tier, ContainmentTier::ProcessGroupOnly);
            assert_eq!(r.cgroup_kill_writes, 0);
            assert_eq!(r.cgroup_procs_after_kill, None);
            assert_eq!(r.cgroup_live_pids_after_kill, 0);
            assert_eq!(r.cgroup_leaf_count_after_cleanup, 0);
            assert_eq!(r.confluence_trials_passed, 8);
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-22`) and
/// `spec/features/adapter-cli.feature` (`@ACLI-16`, `@ACLI-17`, `@ACLI-18`).
#[cfg(feature = "adapters")]
#[test]
fn sim_22_child_env_isolation_chaos_verifies_policy_and_real_child_env() {
    use std::collections::BTreeMap;

    use symbiote_sim::{run_env_policy_chaos, verify_child_env_with_runner};

    let mut total_policies = 0usize;
    let mut total_decisions = 0usize;
    let mut total_handoffs = 0usize;
    for seed in 1u64..=8 {
        let rep = run_env_policy_chaos(seed);
        assert!(rep.is_ok(), "env-policy chaos seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            assert_eq!(r.seed, SimSeed(seed));
            assert_eq!(r.policies_verified + r.over_bound_refusals, 8);
            assert_eq!(r.sibling_isolation_checks, 2);
            total_policies += r.policies_verified;
            total_decisions += r.decisions_checked;
            total_handoffs += r.worker_handoffs_verified;
        }
    }
    assert!(total_policies > 0);
    assert!(total_decisions > 0);
    assert!(total_handoffs > 0);

    #[cfg(unix)]
    {
        use symbiote_adapter_cli::StdProcessRunner;

        let parent_env: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.to_string_lossy().into_owned())))
            .collect();
        let mut runner = StdProcessRunner::new();
        for seed in 1u64..=4 {
            let real_rep = verify_child_env_with_runner(seed, &mut runner, &parent_env);
            assert!(real_rep.is_ok(), "real child env seed {seed} failed: {real_rep:?}");
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-23`).
#[test]
fn sim_23_three_seed_separation_isolates_workflow_schedule_and_fault_dimensions() {
    use symbiote_sim::{
        SeedDimension, SimulationSeedTriple, generate_world_with_seeds,
        run_generated_workflow_chaos_with_seeds, run_hierarchical_splice_demo_with_seeds,
    };

    let base = SimulationSeedTriple::new(17, 29, 43);
    let alt_fault = base.with_dimension(SeedDimension::Fault, 999);
    let alt_schedule = base.with_dimension(SeedDimension::Schedule, 777);

    let world_base = generate_world_with_seeds(base);
    let world_alt_fault = generate_world_with_seeds(alt_fault);
    let world_alt_schedule = generate_world_with_seeds(alt_schedule);
    assert!(world_base.is_some());
    assert!(world_alt_fault.is_some());
    assert!(world_alt_schedule.is_some());
    if let (Some(wb), Some(wf), Some(ws)) = (world_base, world_alt_fault, world_alt_schedule) {
        // Varying only fault_seed keeps topology and scheduling policy identical.
        assert_eq!(wb.workflow, wf.workflow);
        assert_eq!(wb.capacity, wf.capacity);
        assert_eq!(wb.ranker, wf.ranker);
        assert_eq!(wb.variable_latency, wf.variable_latency);
        assert_eq!(wf.seed_triple, alt_fault);

        // Varying only schedule_seed keeps topology and fault profile identical.
        assert_eq!(wb.workflow, ws.workflow);
        assert_eq!(wb.profile, ws.profile);
        assert_eq!(wb.hostile_report_pct, ws.hostile_report_pct);
        assert_eq!(ws.seed_triple, alt_schedule);
    }

    // Run generated chaos and hierarchical demo with explicit 3-seed triples.
    let gen_a = run_generated_workflow_chaos_with_seeds(base);
    let gen_b = run_generated_workflow_chaos_with_seeds(alt_fault);
    assert!(gen_a.is_ok(), "base 3-seed generated chaos failed: {gen_a:?}");
    assert!(gen_b.is_ok(), "alt-fault 3-seed generated chaos failed: {gen_b:?}");
    if let (Ok(ra), Ok(rb)) = (gen_a, gen_b) {
        assert_eq!(ra.seed_triple, base);
        assert_eq!(rb.seed_triple, alt_fault);
        assert_eq!(ra.final_context_items, rb.final_context_items);
    }

    let demo = run_hierarchical_splice_demo_with_seeds(base, FaultProfile::chaos());
    assert!(demo.is_ok(), "3-seed demo failed: {demo:?}");
    if let Ok(rep) = demo {
        assert_eq!(rep.seed_triple, base);
        assert_eq!(rep.final_context_items, canonical_context());
    }

    // Independent per-dimension shrinking converges monotonically to exact minimal triple.
    let shrunk = SimulationSeedTriple::new(4096, 2048, 1024).shrink_failing(|t| {
        *t.workflow_seed() >= 13 && *t.schedule_seed() >= 7 && *t.fault_seed() >= 5
    });
    assert_eq!(shrunk, SimulationSeedTriple::new(13, 7, 5));

    #[cfg(all(feature = "adapters", feature = "file-store"))]
    {
        use symbiote_sim::run_continuous_sweep_with_seeds;

        let sweep = run_continuous_sweep_with_seeds(base, 1, 2, FaultProfile::chaos());
        assert!(sweep.is_ok(), "3-seed continuous sweep failed: {sweep:?}");
        if let Ok(metrics) = sweep {
            assert_eq!(metrics.start_seed_triple, base);
            assert_eq!(metrics.seed_count, 1);
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-24`).
#[test]
fn sim_24_strict_default_oracles_enforce_lineage_ownership_isolation_secret_workdir_and_fault_floors()
 {
    use symbiote_sim::{
        FaultFiredCounts, FaultFiredFloor, OracleError, check_min_faults_fired,
        check_no_secret_echo, check_working_dir_contract,
    };

    // Valid chaos simulations enforce cancel-lineage, splice-isolation, no-stranded-jobs,
    // and worker-ownership oracles by default.
    for seed in 1u64..=6 {
        let demo = run_hierarchical_splice_demo(seed, FaultProfile::chaos());
        assert!(demo.is_ok(), "strict-oracle demo seed {seed} failed: {demo:?}");
        let generated = run_generated_workflow_chaos(seed);
        assert!(generated.is_ok(), "strict-oracle generated seed {seed} failed: {generated:?}");
    }

    // Secret-echo negative control & clean pass.
    assert_eq!(check_no_secret_echo(&["normal output"], &["top-secret-token"]), Ok(()));
    assert_eq!(
        check_no_secret_echo(&["err: leaked top-secret-token"], &["top-secret-token"]),
        Err(OracleError::SecretEchoDetected { output_index: 0 })
    );

    // Working-directory contract check.
    assert_eq!(check_working_dir_contract(Some("/workspace/wt"), Some("/workspace/wt")), Ok(()));
    assert!(matches!(
        check_working_dir_contract(Some("/workspace/wt"), Some("/other")),
        Err(OracleError::WorkingDirMismatch { .. })
    ));

    // Minimum fault-fired floor enforcement for 10+ seed chaos sweeps.
    let floor = FaultFiredFloor::for_chaos_sweep(FaultProfile::chaos(), 10);
    assert!(matches!(
        check_min_faults_fired(FaultFiredCounts::default(), floor),
        Err(OracleError::InsufficientFaultsFired { fault_class: "crashes", .. })
    ));
}

/// Bound to `spec/features/sim.feature` (`@SIM-25`).
#[test]
fn sim_25_tier0_direct_models_and_kernel_targeted_refusal_fuzz_match_independent_oracles() {
    use symbiote_sim::{
        run_kernel_targeted_fuzz, run_tier0_context_model, run_tier0_event_log_model,
        run_tier0_petri_model, run_tier0_scheduler_model,
    };

    for seed in 1u64..=12 {
        let petri = run_tier0_petri_model(seed);
        assert!(petri.is_ok(), "tier0 petri seed {seed} failed: {petri:?}");
        let log = run_tier0_event_log_model(seed);
        assert!(log.is_ok(), "tier0 event-log seed {seed} failed: {log:?}");
        let ctx = run_tier0_context_model(seed);
        assert!(ctx.is_ok(), "tier0 context seed {seed} failed: {ctx:?}");
        let sched = run_tier0_scheduler_model(seed);
        assert!(sched.is_ok(), "tier0 scheduler seed {seed} failed: {sched:?}");
        let kernel = run_kernel_targeted_fuzz(seed);
        assert!(kernel.is_ok(), "kernel targeted seed {seed} failed: {kernel:?}");
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-26`).
#[test]
fn sim_26_plan_grammar_exact_dag_context_and_atlas_routing_tracks_pass() {
    use symbiote_sim::{
        run_atlas_combinator_and_routing_track, run_plan_dag_context_oracle_track,
        run_plan_grammar_and_hostile_yaml_track,
    };

    for seed in 1u64..=12 {
        let grammar = run_plan_grammar_and_hostile_yaml_track(seed);
        assert!(grammar.is_ok(), "plan grammar seed {seed} failed: {grammar:?}");
        let dag = run_plan_dag_context_oracle_track(seed);
        assert!(dag.is_ok(), "plan dag oracle seed {seed} failed: {dag:?}");
        let atlas = run_atlas_combinator_and_routing_track(seed);
        assert!(atlas.is_ok(), "atlas routing seed {seed} failed: {atlas:?}");
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-27`).
#[cfg(feature = "file-store")]
#[test]
fn sim_27_durable_artifact_parity_torn_tail_and_hostile_fs_tracks_pass() {
    use symbiote_sim::run_durable_artifact_and_hostile_fs_track;

    for seed in 1u64..=3 {
        let report = run_durable_artifact_and_hostile_fs_track(seed);
        assert!(report.is_ok(), "durable artifact hostile-fs seed {seed} failed: {report:?}");
    }

    #[cfg(unix)]
    {
        use symbiote_sim::run_power_loss_chaos_track;

        for seed in 1u64..=4 {
            let power = run_power_loss_chaos_track(seed);
            assert!(power.is_ok(), "power-loss seed {seed} failed: {power:?}");
            if let Ok(rep) = power {
                assert_eq!(rep.crash_images_recovered, 3);
                assert_eq!(rep.enospc_probes_verified, 3);
                assert!(rep.confluence_trials_passed >= 4);
            }
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-28`).
#[test]
fn sim_28_clock_deadline_ordered_reports_provider_json_and_misuse_tracks_pass() {
    use symbiote_sim::{
        run_coordinator_misuse_and_runtime_faults_track, run_ordered_reports_and_cancel_token_track,
    };

    for seed in 1u64..=8 {
        let ordered = run_ordered_reports_and_cancel_token_track(seed);
        assert!(ordered.is_ok(), "ordered cancel-token seed {seed} failed: {ordered:?}");
        if let Ok(r) = ordered {
            assert!(r.orderers_replaced >= 1);
            assert!(r.resent_reports_verified >= 1);
        }
        let misuse = run_coordinator_misuse_and_runtime_faults_track(seed);
        assert!(misuse.is_ok(), "coordinator misuse seed {seed} failed: {misuse:?}");
        #[cfg(feature = "adapters")]
        {
            let clock = symbiote_sim::run_clock_deadline_and_stop_contract_track(seed);
            assert!(clock.is_ok(), "clock deadline seed {seed} failed: {clock:?}");
            let lifecycle = symbiote_sim::run_port_lifecycle_and_orphan_drain_track(seed);
            assert!(lifecycle.is_ok(), "port lifecycle seed {seed} failed: {lifecycle:?}");
            let provider = symbiote_sim::run_provider_json_edge_track(seed);
            assert!(provider.is_ok(), "provider json seed {seed} failed: {provider:?}");
        }
    }
}

#[test]
fn durable_steering_crash_recovery_and_causal_replay_confluence() {
    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextStore};
    use symbiote_kernel::{
        CapabilityId, CoordinatorSteeringState, JobId, SessionId, SteeringGuidance,
    };
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore, TickKind,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};
    use symbiote_sim::{CapabilityBehavior, FaultProfile, InvariantOracle, SimSeed, SimWorker};

    let make_worker = |seed: u64| {
        let mut w = SimWorker::new(SimSeed(seed), FaultProfile::clean());
        w.register_capability(CapabilityId::const_new::<1>(), CapabilityBehavior::ok("j1"));
        w.register_capability(CapabilityId::const_new::<2>(), CapabilityBehavior::ok("j2"));
        w.register_capability(CapabilityId::const_new::<3>(), CapabilityBehavior::ok("j3"));
        w
    };

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![
            CapabilityId::const_new::<1>(),
            CapabilityId::const_new::<2>(),
            CapabilityId::const_new::<3>(),
        ])
        .ok()?;
        let cap = Capacity::const_new::<2>();
        let g1 = SteeringGuidance::try_new("prioritize safety".to_owned()).ok()?;
        let g2 = SteeringGuidance::try_new("keep diff narrow".to_owned()).ok()?;
        let g3 = SteeringGuidance::try_new("post-j2 guidance".to_owned()).ok()?;

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            make_worker(700),
            DeterministicEnv::new(),
            SchedulerPolicy::new(cap, CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<701>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Create j1
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Submit j1
        let _ = coord.worker_mut().step_delivery();
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Running j1

        // Pause admissions, queue g1 & g2, drain j1 to Succeeded, materialize j2 while Paused.
        drop(coord.pause_admissions().ok()?);
        drop(coord.inject_guidance(g1.clone()).ok()?);
        drop(coord.inject_guidance(g2.clone()).ok()?);
        let _ = coord.worker_mut().step_delivery();
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Succeeded j1
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Create j2
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked)); // Withheld while Paused

        // Crash & recover mid-pause: Paused state and [g1, g2] survive and satisfy oracle checks.
        let mut recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            make_worker(701),
            DeterministicEnv::new(),
            SchedulerPolicy::new(cap, CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.steering_state(), CoordinatorSteeringState::Paused);
        assert_eq!(recovered.pending_guidance(), &[g1.clone(), g2.clone()]);
        assert_eq!(
            InvariantOracle::check_step_invariants_with_contexts(
                &recovered.view(),
                recovered.contexts(),
                cap,
            ),
            Ok(())
        );
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));

        // Resume, submit j2 (consumes [g1, g2]), complete j2, submit j3 (empty guidance), pause and queue g3.
        drop(recovered.resume_admissions().ok()?);
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Submit j2
        assert_eq!(recovered.pending_guidance(), []);
        assert_eq!(recovered.view().job_consumed_guidance(JobId::const_new::<2>()), &[g1, g2]);
        let _ = recovered.worker_mut().step_delivery();
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Running j2
        let _ = recovered.worker_mut().step_delivery();
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Succeeded j2
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Create j3
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Submit j3 (empty guidance)
        drop(recovered.pause_admissions().ok()?);
        drop(recovered.inject_guidance(g3.clone()).ok()?);

        let snap = recovered.store().load_snapshot().ok()?;
        let report = InvariantOracle::verify_replay_confluence_with_contexts(
            &snap,
            recovered.contexts(),
            702,
            64,
        )
        .ok()?;
        assert_eq!(report.trials_passed, 64);
        assert_eq!(report.fingerprint.steering_state, CoordinatorSteeringState::Paused);
        assert_eq!(report.fingerprint.pending_guidance, vec![g3]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(all(feature = "adapters", unix))]
fn write_executable_script(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::write(path, body)?;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)
}

#[cfg(all(feature = "adapters", unix))]
fn verify_real_fake_cli_scripts(
    dir: &std::path::Path,
    runner: &mut symbiote_adapter_cli::StdProcessRunner,
) {
    use symbiote_adapter_cli::{
        CommandArgs, CommandSpec, CommandStdin, ExitCode, ProcessExit, ProcessRunner, ProgramName,
        StdinDeliveryState,
    };
    use symbiote_sim::SimRng;

    let ok_script = dir.join("fake-codex-ok.sh");
    let fail_script = dir.join("fake-codex-fail.sh");
    let sig_script = dir.join("fake-codex-sig9.sh");
    let epipe_script = dir.join("fake-codex-epipe.sh");
    assert!(
        write_executable_script(
            &ok_script,
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"ok\\\"]}\"}}'\n",
        )
        .is_ok()
    );
    assert!(write_executable_script(&fail_script, "#!/bin/sh\nexit 7\n").is_ok());
    assert!(write_executable_script(&sig_script, "#!/bin/sh\nkill -9 $$\n").is_ok());
    assert!(
        write_executable_script(
            &epipe_script,
            "#!/bin/sh\nprintf '%s\\n' '{\"outcome\":1,\"context_delta\":[\"fast\"]}'\nexit 0\n",
        )
        .is_ok()
    );

    let mut rng = SimRng::from_u64(404);
    for seed_idx in 0..4u32 {
        let large_stdin = CommandStdin::try_new("x".repeat(131_072 + rng.next_usize_below(64)));
        assert!(large_stdin.is_ok());
        let Ok(large_stdin) = large_stdin else {
            break;
        };

        if let Ok(prog) = ProgramName::try_new(ok_script.to_string_lossy().into_owned()) {
            let spec = CommandSpec {
                program: prog,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let out = runner.run(&spec);
            assert!(out.is_ok(), "seed {seed_idx} ok script failed: {out:?}");
            if let Ok(o) = out {
                assert_eq!(o.exit, ProcessExit::SUCCESS);
                assert!(o.stdout.contains("item.completed"));
            }
        }
        if let Ok(prog) = ProgramName::try_new(fail_script.to_string_lossy().into_owned()) {
            let spec = CommandSpec {
                program: prog,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let out = runner.run(&spec);
            assert!(matches!(out, Ok(ref o) if o.exit.exit_code().map(ExitCode::as_u8) == Some(7)));
        }
        if let Ok(prog) = ProgramName::try_new(sig_script.to_string_lossy().into_owned()) {
            let spec = CommandSpec {
                program: prog,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let out = runner.run(&spec);
            assert!(matches!(out, Ok(ref o) if o.exit == ProcessExit::Signaled));
        }
        if let Ok(prog) = ProgramName::try_new(epipe_script.to_string_lossy().into_owned()) {
            let spec = CommandSpec {
                program: prog,
                args: CommandArgs::empty(),
                stdin: large_stdin,
                working_dir: None,
            };
            let out = runner.run(&spec);
            assert!(out.is_ok(), "epipe skipped-stdin failed: {out:?}");
            if let Ok(o) = out {
                assert_eq!(o.exit, ProcessExit::SUCCESS);
                assert!(matches!(
                    o.stdin_delivery,
                    StdinDeliveryState::ChildExitedEarly | StdinDeliveryState::Delivered
                ));
            }
        }
    }
}

#[cfg(all(feature = "adapters", unix))]
fn verify_real_grandchild_cancel_and_descendant_pipe(
    dir: &std::path::Path,
    runner: &mut symbiote_adapter_cli::StdProcessRunner,
) {
    use core::time::Duration;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use symbiote_adapter_cli::{
        CommandArgs, CommandSpec, CommandStdin, ProcessExit, ProcessRunner, ProgramName,
    };
    use symbiote_runtime::{ClockPort as _, SystemClock};
    use symbiote_sim::{ProcessGroupProbeStatus, probe_process_group_alive};

    let clock = SystemClock::new();
    let marker = dir.join("grandchild.pgid");
    let hang_script = dir.join("fake-hang-grandchild.sh");
    let hang_body =
        format!("#!/bin/sh\nsleep 30 &\nprintf '%s\\n' \"$$\" > \"{}\"\nwait\n", marker.display());
    assert!(write_executable_script(&hang_script, &hang_body).is_ok());
    if let Ok(prog) = ProgramName::try_new(hang_script.to_string_lossy().into_owned()) {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let marker_bg = marker.clone();
        let watcher = std::thread::spawn(move || {
            let bg_clock = SystemClock::new();
            let mut observed_pgid = None;
            for _ in 0..200 {
                if let Ok(text) = std::fs::read_to_string(&marker_bg)
                    && let Ok(parsed) = text.trim().parse::<u32>()
                {
                    observed_pgid = Some(parsed);
                    break;
                }
                bg_clock.sleep(Duration::from_millis(10));
            }
            let alive = observed_pgid
                .map(|pgid| probe_process_group_alive("/bin/sh", pgid).map(|s| (pgid, s)));
            cancel_bg.store(true, Ordering::Release);
            alive
        });
        let spec = CommandSpec {
            program: prog,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let res = runner.run_cancellable(&spec, &cancel);
        let probe_outcome = watcher.join();
        assert!(matches!(res, Ok(None)), "cancelled child must return Ok(None): {res:?}");
        assert!(
            matches!(probe_outcome, Ok(Some(Ok((_, ProcessGroupProbeStatus::Alive))))),
            "watcher must confirm live process group before cancel: {probe_outcome:?}"
        );
        if let Ok(Some(Ok((pgid, _)))) = probe_outcome {
            let mut dead = false;
            for _ in 0..100 {
                if probe_process_group_alive("/bin/sh", pgid) == Ok(ProcessGroupProbeStatus::Dead) {
                    dead = true;
                    break;
                }
                clock.sleep(Duration::from_millis(10));
            }
            assert!(dead, "cancelled process group {pgid} must be dead after stop confirmation");
        }
    }

    let pipe_script = dir.join("fake-descendant-pipe.sh");
    assert!(
        write_executable_script(
            &pipe_script,
            "#!/bin/sh\n(sleep 5) &\nprintf '%s\\n' '{\"outcome\":1,\"context_delta\":[\"pipe-ok\"]}'\nexit 0\n",
        )
        .is_ok()
    );
    if let Ok(prog) = ProgramName::try_new(pipe_script.to_string_lossy().into_owned()) {
        let spec = CommandSpec {
            program: prog,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let out = runner.run(&spec);
        assert!(out.is_ok(), "descendant holding stdout pipe failed: {out:?}");
        if let Ok(o) = out {
            assert_eq!(o.exit, ProcessExit::SUCCESS);
            assert!(o.stdout.contains("pipe-ok"));
        }
    }
}

#[cfg(all(feature = "adapters", unix))]
fn verify_real_fake_curl_scripts(dir: &std::path::Path) {
    use symbiote_adapter_cli::{ProgramName, StdProcessRunner};
    use symbiote_adapter_llm::{
        CurlHttpTransport, EndpointUrl, HttpBody, HttpHeaders, HttpRequest, HttpTransport,
        TimeoutSecs, TransportError,
    };

    let curl_ok = dir.join("fake-curl-ok.sh");
    let curl_to = dir.join("fake-curl-timeout.sh");
    let curl_conn = dir.join("fake-curl-conn.sh");
    let curl_bad = dir.join("fake-curl-bad-trailer.sh");
    assert!(
        write_executable_script(
            &curl_ok,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"ok\":true}\\n200'\n",
        )
        .is_ok()
    );
    assert!(write_executable_script(&curl_to, "#!/bin/sh\nexit 28\n").is_ok());
    assert!(write_executable_script(&curl_conn, "#!/bin/sh\nexit 7\n").is_ok());
    assert!(write_executable_script(&curl_bad, "#!/bin/sh\nprintf 'no-status-line'\n").is_ok());

    let url = EndpointUrl::try_new("https://example.invalid/v1/responses".to_owned()).ok();
    let body = HttpBody::try_new("{}".to_owned()).ok();
    if let (Some(url), Some(body)) = (url, body) {
        let req = HttpRequest {
            url,
            headers: HttpHeaders::empty(),
            body,
            timeout_secs: TimeoutSecs::const_new::<3>(),
        };
        if let Ok(p) = ProgramName::try_new(curl_ok.to_string_lossy().into_owned()) {
            let mut t = CurlHttpTransport::with_program(p, StdProcessRunner::new());
            let r = t.post_json(&req);
            assert!(matches!(r, Ok(ref resp) if resp.status_code.as_u16() == 200));
        }
        if let Ok(p) = ProgramName::try_new(curl_to.to_string_lossy().into_owned()) {
            let mut t = CurlHttpTransport::with_program(p, StdProcessRunner::new());
            assert!(matches!(t.post_json(&req), Err(TransportError::TimedOut(_))));
        }
        if let Ok(p) = ProgramName::try_new(curl_conn.to_string_lossy().into_owned()) {
            let mut t = CurlHttpTransport::with_program(p, StdProcessRunner::new());
            assert!(matches!(t.post_json(&req), Err(TransportError::IoFailed(_))));
        }
        if let Ok(p) = ProgramName::try_new(curl_bad.to_string_lossy().into_owned()) {
            let mut t = CurlHttpTransport::with_program(p, StdProcessRunner::new());
            assert!(matches!(t.post_json(&req), Err(TransportError::InvalidResponse(_))));
        }
    }
}

#[cfg(all(feature = "adapters", unix))]
#[test]
fn real_process_seeded_fake_provider_stop_confirmation_and_isolated_leak_checks() {
    use symbiote_adapter_cli::{CliTimeoutSecs, StdProcessRunner};
    use symbiote_sim::{check_scoped_paths_not_created, collect_absent_relative_paths};

    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("symbiote-real-proc-dst-{pid}"));
    drop(std::fs::remove_dir_all(&dir));
    assert!(std::fs::create_dir_all(&dir).is_ok());

    let mut runner = StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<5>());
    verify_real_fake_cli_scripts(&dir, &mut runner);
    verify_real_grandchild_cancel_and_descendant_pipe(&dir, &mut runner);
    verify_real_fake_curl_scripts(&dir);

    let scoped = collect_absent_relative_paths(&[format!("symbiote-real-proc-never-{pid}.tmp")]);
    assert_eq!(check_scoped_paths_not_created(&scoped), Ok(()));
    drop(std::fs::remove_dir_all(&dir));
}

/// Deep multi-seed opt-in sweep covering power-loss, port-lifecycle, and ordered-report tracks.
///
/// Invoke via `cargo xtask dst --profile full` or `-- --ignored`.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
#[test]
#[ignore = "deep opt-in DST sweep for cargo xtask dst; invoke with --ignored"]
fn stress_power_loss_and_port_lifecycle_deep_sweep() {
    use symbiote_sim::{
        run_ordered_reports_and_cancel_token_track, run_port_lifecycle_and_orphan_drain_track,
        run_power_loss_chaos_track,
    };

    for seed in 1u64..=32 {
        assert!(run_power_loss_chaos_track(seed).is_ok(), "power-loss deep seed {seed} failed");
        assert!(
            run_port_lifecycle_and_orphan_drain_track(seed).is_ok(),
            "port-lifecycle deep seed {seed} failed"
        );
        assert!(
            run_ordered_reports_and_cancel_token_track(seed).is_ok(),
            "ordered-reports deep seed {seed} failed"
        );
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-29`).
#[test]
fn sim_29_multi_session_colored_petri_net_chaos_preserves_isolation_and_confluence() {
    use symbiote_kernel::SessionStatus;
    use symbiote_sim::{
        EXPECTED_SESSION_ONE_CONTEXT, EXPECTED_SESSION_TWO_CONTEXT, FaultProfile,
        MultiSessionChaosScenario, SimSeed,
    };

    let scenario = MultiSessionChaosScenario::new().with_confluence_trials(4);
    for seed in [1u64, 7, 42] {
        let res = scenario.run(SimSeed(seed), FaultProfile::chaos());
        assert!(res.is_ok(), "multi-session chaos seed {seed} failed: {res:?}");
        if let Ok([cap1, cap4]) = res {
            assert_eq!(cap1.session_1_status, SessionStatus::Completed);
            assert_eq!(cap4.session_1_status, SessionStatus::Completed);
            assert_eq!(cap1.session_2_status, SessionStatus::Completed);
            assert_eq!(cap4.session_2_status, SessionStatus::Completed);
            assert_eq!(cap1.session_3_status, SessionStatus::Cancelled);
            assert_eq!(cap4.session_3_status, SessionStatus::Cancelled);
            assert_eq!(
                cap1.session_1_head_items,
                EXPECTED_SESSION_ONE_CONTEXT.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()
            );
            assert_eq!(
                cap1.session_2_head_items,
                EXPECTED_SESSION_TWO_CONTEXT.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()
            );
            assert_eq!(cap1.session_1_head_items, cap4.session_1_head_items);
            assert_eq!(cap1.session_2_head_items, cap4.session_2_head_items);
            assert_eq!(cap1.session_2_guidance_consumed, 1);
            assert_eq!(cap4.session_2_guidance_consumed, 1);
            assert!(cap1.session_3_cancelled_jobs >= 1);
            assert!(cap4.session_3_cancelled_jobs >= 1);
            assert_eq!(cap1.confluence_trials_passed, 4);
            assert_eq!(cap4.confluence_trials_passed, 4);
        }
    }
}

/// Bound to `spec/features/runtime.feature` (`@RT-39`).
#[test]
fn rt_39_plan_gate_loop_runtime_chaos_recovery_and_causal_replay() {
    use symbiote_plan::MaxTaskTries;
    use symbiote_sim::{
        FaultProfile, Percent, PlanGateLoopMode, PlanGateLoopOutcome, run_plan_gate_loop_chaos,
        run_plan_gate_loop_sweep,
    };

    let fault_profile = FaultProfile {
        crash_recover_pct: Percent::const_new::<30>(),
        store_fault_pct: Percent::const_new::<20>(),
        reorder_pct: Percent::const_new::<50>(),
        ..FaultProfile::clean()
    };

    let sweep = run_plan_gate_loop_sweep(1, 12, fault_profile);
    assert!(sweep.is_ok(), "gate-loop DST sweep failed: {sweep:?}");
    if let Ok(reports) = sweep {
        assert_eq!(reports.len(), 12);
        assert!(reports.iter().any(|r| r.outcome == PlanGateLoopOutcome::Completed));
        assert!(reports.iter().any(|r| r.outcome == PlanGateLoopOutcome::HaltedStuck));
        assert!(reports.iter().any(|r| r.gate_failures_fed_back > 0));
        assert!(reports.iter().any(|r| r.crashes_recovered > 0));
        assert!(reports.iter().any(|r| r.store_faults_recovered > 0));
        for rep in &reports {
            assert_eq!(rep.confluence_trials_passed, 6);
        }
    }

    let tries = MaxTaskTries::const_new::<3>();
    let a = run_plan_gate_loop_chaos(42, PlanGateLoopMode::RetryThenPass, tries, fault_profile);
    let b = run_plan_gate_loop_chaos(42, PlanGateLoopMode::RetryThenPass, tries, fault_profile);
    assert_eq!(a, b);
}

/// Simulator coverage exercising `EventLogSoftLimitObserver` and `symbiote-babl`
/// `Observed` operational telemetry recording (`@BABL-12`).
#[test]
fn sim_babl_telemetry_observer_and_observed_only_boundary() {
    let report = symbiote_sim::run_babl_telemetry_observation_scenario(7);
    assert!(report.soft_limit_events >= 1);
    assert!(report.operational_events >= 2);
    assert_eq!(report.auto_accept_refusals, 2);
    assert!(report.direct_transition_refused);
    assert!(report.durable_replay_matched);
}

/// Bound to `spec/features/babl.feature` (`@BABL-23`, `@BABL-24`, `@BABL-25`).
#[test]
fn sim_babl_signal_store_torn_tail_write_fault_poison_and_single_writer_locking() {
    for seed in [1u64, 7, 42] {
        let rep = symbiote_sim::run_babl_signal_store_fault_scenario(seed);
        assert_eq!(rep.write_failures_recovered, 2);
        assert_eq!(rep.lock_refusals_enforced, 1);
        assert!(rep.torn_tail_recovered);
        assert!(rep.rollback_poison_enforced);
        assert!(rep.file_store_parity_passed);
    }
}

/// Verify that `check_step_invariants` accepts a replayed doubt whose
/// `RetryEvidenceRecorded` count exceeds `MAX_RETRY_EVIDENCE_PER_JOB` and
/// saturates `ExecutionView::retry_evidence_count`.
#[test]
fn accepts_a_replayed_doubt_with_more_evidence_than_the_limit() {
    use symbiote_atlas::sequence;
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, EventLog, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, Fact, JobId, MAX_RETRY_EVIDENCE_PER_JOB,
        ROOT_SCOPE_ID, RetryEvidenceCount, RetrySafetyEvidence, RetryWitnessId, SessionId,
    };
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_scheduler::Capacity;
    use symbiote_sim::{OracleError, check_step_invariants};

    let result = (|| -> Option<Result<(), OracleError>> {
        let job = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>());
        let mut state = ExecutionState::new();
        let mut commands = vec![
            (
                1u64,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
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
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                },
            ),
            (3, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None }),
            (4, Command::MarkInDoubt { job }),
        ];
        commands.extend(
            (5u64..)
                .take(MAX_RETRY_EVIDENCE_PER_JOB)
                .map(|seq| (seq, Command::RecordRetryEvidence { job, evidence })),
        );
        for (seq, cmd) in commands {
            let id = EventId::try_new(1, seq).ok()?;
            drop(state.apply(Proposal::new(id, cmd)).ok()?);
        }

        let mut log = EventLog::<Fact>::new();
        for event in state.view().event_log().accepted() {
            drop(
                log.admit(Proposal::new(event.id(), event.payload().clone()), |_, _| {
                    Ok::<(), ()>(())
                })
                .ok()?,
            );
        }
        let last = state.view().event_log().accepted().last()?.id();
        let doubt = EventId::try_new(1, 4).ok()?;
        let next = EventId::try_new(1, *last.seq() + 1).ok()?;
        drop(
            log.admit(
                Proposal::new(
                    next,
                    Fact::RetryEvidenceRecorded { job, evidence, causes: vec![doubt, last] },
                ),
                |_, _| Ok::<(), ()>(()),
            )
            .ok()?,
        );

        let replayed = ExecutionState::replay(log.accepted()).ok()?;
        let view = replayed.view();
        assert_eq!(view.current_retry_evidence(job).len(), MAX_RETRY_EVIDENCE_PER_JOB + 1);
        assert_eq!(
            view.retry_evidence_count(job).map(RetryEvidenceCount::as_usize),
            Some(MAX_RETRY_EVIDENCE_PER_JOB)
        );
        Some(check_step_invariants(&view, Capacity::const_new::<2>()))
    })();
    assert!(result.is_some(), "replayed doubt fixture setup failed");
    assert_eq!(
        result,
        Some(Ok(())),
        "replayed doubt exceeding the live evidence limit should pass oracle invariants"
    );
}

fn build_saturated_session_late_notification_state()
-> Option<(symbiote_kernel::ExecutionState, JobId, symbiote_event_log::EventId, u64)> {
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, MAX_LATE_NOTIFICATIONS_PER_JOB,
        MAX_LATE_NOTIFICATIONS_PER_SESSION, RetrySafetyEvidence, RetryWitnessId,
    };
    use symbiote_petri::TransitionId;

    let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>());
    let mut state = ExecutionState::new();
    let mut seq = 1u64;
    let mut apply = |cmd: Command| -> Option<EventId> {
        let id = EventId::try_new(1, seq).ok()?;
        seq += 1;
        drop(state.apply(Proposal::new(id, cmd)).ok()?);
        Some(id)
    };
    let _ = apply(Command::StartSession {
        session: SessionId::const_new::<1>(),
        workflow: sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
        initial_context_id: symbiote_context::ContextId::const_new::<1>(),
        entry_outcome: GuardTag::const_new::<1>(),
        run_salt: None,
    })?;
    let _ = apply(Command::CreateJob {
        scope: ROOT_SCOPE_ID,
        job: JobId::const_new::<1>(),
        transition: TransitionId::const_new::<1>(),
        selected_indices: vec![0],
    })?;
    let full_jobs = MAX_LATE_NOTIFICATIONS_PER_SESSION / MAX_LATE_NOTIFICATIONS_PER_JOB;
    let mut retired_jobs = Vec::with_capacity(full_jobs);
    for idx in 1..=full_jobs {
        let superseded = JobId::try_from_u64(u64::try_from(idx).ok()?)?;
        let replacement = JobId::try_from_u64(u64::try_from(idx + 1).ok()?)?;
        let _ = apply(Command::SubmitJob {
            job: superseded,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        })?;
        let _ = apply(Command::MarkInDoubt { job: superseded })?;
        let ev_id = apply(Command::RecordRetryEvidence { job: superseded, evidence })?;
        let _ = apply(Command::RetryJob { superseded, replacement, evidence_event: ev_id })?;
        retired_jobs.push(superseded);
    }
    let extra_job = JobId::try_from_u64(u64::try_from(full_jobs + 1).ok()?)?;
    let extra_fail_id =
        apply(Command::ReportFailure { job: extra_job, reason: FailureKind::CapabilityError })?;
    for job in retired_jobs {
        for n in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
            let _ =
                apply(Command::RecordLateNotification { job, detail: format!("late-{job}-{n}") })?;
        }
    }
    Some((state, extra_job, extra_fail_id, seq))
}

/// Verify that `check_step_invariants` accepts a replayed session whose
/// `LateNotificationRecorded` count exceeds `MAX_LATE_NOTIFICATIONS_PER_SESSION`
/// while staying within `MAX_LATE_NOTIFICATIONS_PER_JOB` per job and saturating
/// `ExecutionView::session_late_notification_count`.
#[test]
fn accepts_a_replayed_session_with_more_late_notifications_than_the_limit() {
    use symbiote_event_log::{EventId, EventLog, Proposal};
    use symbiote_kernel::{ExecutionState, SessionLateNotificationCount};
    use symbiote_sim::{OracleError, check_step_invariants};

    let result = (|| -> Option<Result<(), OracleError>> {
        let (state, extra_job, extra_fail_id, seq) =
            build_saturated_session_late_notification_state()?;
        let mut log = EventLog::<Fact>::new();
        for event in state.view().event_log().accepted() {
            drop(
                log.admit(Proposal::new(event.id(), event.payload().clone()), |_, _| {
                    Ok::<(), ()>(())
                })
                .ok()?,
            );
        }
        drop(
            log.admit(
                Proposal::new(
                    EventId::try_new(1, seq).ok()?,
                    Fact::LateNotificationRecorded {
                        job: extra_job,
                        detail: "late-overflow".to_owned(),
                        causes: vec![extra_fail_id],
                    },
                ),
                |_, _| Ok::<(), ()>(()),
            )
            .ok()?,
        );

        let replayed = ExecutionState::replay(log.accepted()).ok()?;
        let view = replayed.view();
        assert_eq!(view.session_late_notification_count(), SessionLateNotificationCount::MAX);
        assert_eq!(view.late_notifications(extra_job).len(), 1);
        Some(check_step_invariants(&view, Capacity::const_new::<2>()))
    })();
    assert!(result.is_some(), "replayed session late-notification fixture setup failed");
    assert_eq!(
        result,
        Some(Ok(())),
        "replayed session exceeding live late-notification limit should pass oracle invariants"
    );
}
